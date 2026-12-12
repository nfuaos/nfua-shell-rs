//! 1:1 native X11 MIT-SHM main window for `nfua-import-rs` (Import photos and videos),
//! styled with **C6 — Titanium Neon** (Code C plush shapes).

use crate::devices::{self, Device, ProbeState};
use crate::gioio;
use crate::icons::{self, SlotIcons};
use crate::importer::{self, ImportProgress, ImportResult};
use crate::keytext::{self, TextKeymap};
use crate::options_dlg;
use crate::plan::{self, Group, Plan, GAPS};
use crate::safety;
use crate::scan::{self, ScanError};
use crate::settings::{self, Settings, APP, CFG_APP, DISPLAY_NAME, VERSION};
use crate::state::State;
use crate::thumbs::{ThumbLoader, THUMB_LOGICAL};
use crate::widgets::{self, CheckState, Palette, Rect, TextInput};

use nfua_common_rs::cli;
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::context_menu::{self, MenuItem};
use nfua_common_rs::dialogs::{self, AboutInfo, ConfirmOpts};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::{IconLoader, IconPixmap};
use nfua_common_rs::ipc::{self, InstanceLock, LineServer};
use nfua_common_rs::modern_ui::{
    draw_card, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN,
    XK_RIGHT, XK_SPACE, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{ThemeCache, ThemeMode, ThemeTarget};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};

use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::os::unix::io::RawFd;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, EventMask, KeyButMask, PropMode,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

/// Theme re-check period when inotify is unavailable.
const THEME_FALLBACK_CHECK: Duration = Duration::from_millis(1000);
const RETRY_INTERVAL: Duration = Duration::from_millis(3000);
const DEBOUNCE_MONITOR: Duration = Duration::from_millis(400);
const DEBOUNCE_REGROUP: Duration = Duration::from_millis(350);

const XK_BACKSPACE: u32 = 0xff08;
const XK_DELETE: u32 = 0xffff;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_F1: u32 = 0xffbe;
const XK_F5: u32 = 0xffc2;

static SIGNAL_PIPE_WR: AtomicI32 = AtomicI32::new(-1);
/// Read end of the signal self-pipe, so modal loops can sleep on it instead of polling.
static SIGNAL_PIPE_RD: AtomicI32 = AtomicI32::new(-1);
/// Set by SIGTERM / SIGINT / SIGHUP so nested modal loops (More options) close too:
/// only the main loop reads the signal pipe.
static TERM_REQUESTED: AtomicBool = AtomicBool::new(false);

/// True once a termination signal arrived; modal loops must give up and return.
pub(crate) fn term_requested() -> bool {
    TERM_REQUESTED.load(Ordering::Relaxed)
}

/// Read end of the signal self-pipe (`-1` if it could not be created). Modal loops add it to
/// their `poll(2)` set (without draining it) so a termination signal wakes them at once.
pub(crate) fn signal_pipe_rd() -> RawFd {
    SIGNAL_PIPE_RD.load(Ordering::Relaxed)
}

/// How long the main loop may sleep in `poll(2)`: until the earliest pending deadline, or
/// forever (`-1`) when nothing is due, so an idle window costs zero wakeups. Rounded up so
/// a deadline is never woken for 1 ms early and then spun on.
fn poll_timeout_ms(now: Instant, deadlines: &[Option<Instant>]) -> i32 {
    match deadlines.iter().flatten().min() {
        None => -1,
        Some(&t) => {
            let left = t.saturating_duration_since(now);
            let ms = left.as_micros().div_ceil(1000);
            i32::try_from(ms).unwrap_or(i32::MAX)
        }
    }
}

extern "C" fn handle_term_signal(_sig: libc::c_int) {
    TERM_REQUESTED.store(true, Ordering::Relaxed);
    let fd = SIGNAL_PIPE_WR.load(Ordering::Relaxed);
    if fd >= 0 {
        let b = [1u8];
        unsafe {
            libc::write(fd, b.as_ptr().cast(), 1);
        }
    }
}

fn create_nonblock_pipe() -> Option<(RawFd, RawFd)> {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
        return None;
    }
    Some((fds[0], fds[1]))
}

fn drain_fd(fd: RawFd) -> bool {
    let mut buf = [0u8; 256];
    let mut got = false;
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            got = true;
        } else {
            break;
        }
    }
    got
}

/// Like [`drain_fd`], but also reports end-of-file (the writer closed the pipe).
fn drain_fd_eof(fd: RawFd) -> (bool, bool) {
    let mut buf = [0u8; 256];
    let mut got = false;
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            got = true;
        } else {
            return (got, n == 0);
        }
    }
}

fn wake_fd(fd: RawFd) {
    if fd >= 0 {
        let b = [1u8];
        unsafe {
            libc::write(fd, b.as_ptr().cast(), 1);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Devices,
    Scan,
    Locked,
    Review,
    Progress,
    Done,
}

impl Page {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Devices => "devices",
            Self::Scan => "scan",
            Self::Locked => "locked",
            Self::Review => "review",
            Self::Progress => "progress",
            Self::Done => "done",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Busy {
    None,
    Scan,
    Import,
}

impl Busy {
    fn as_str(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Scan => "scan",
            Self::Import => "import",
        }
    }
}

enum WorkerMsg {
    Devices(Result<Vec<Device>, String>),
    ResolvedSpec(String, Option<Device>),
    ScanProgress(u64, usize, String),
    ScanDone(u64, Box<ScanOutcome>),
    ImportProgress(ImportProgress),
    ImportDone(Result<ImportResult, String>),
}

enum ScanOutcome {
    Ready(Device, Box<Plan>),
    Locked(Device),
    Error(String),
    Cancelled,
}

#[derive(Default)]
struct GroupUi {
    name_input: TextInput,
    scroll_x: i32,
}

#[derive(Default)]
struct GroupHit {
    tick_rect: Rect,
    name_rect: Rect,
    strip_rect: Rect,
    /// Furthest the strip may scroll right (0 when every tile fits).
    max_scroll_x: i32,
    tiles: Vec<(usize, Rect, Rect)>, // (bundle_idx, tile_rect, cb_rect)
}

/// How far a strip of `n` tiles (`tile_w` wide, `gap` apart) can scroll inside `view_w`.
fn strip_max_scroll(n: usize, tile_w: i32, gap: i32, view_w: i32) -> i32 {
    if n == 0 {
        return 0;
    }
    let n = i32::try_from(n).unwrap_or(i32::MAX / 2);
    let content = n.saturating_mul(tile_w).saturating_add((n - 1).saturating_mul(gap));
    (content - view_w).max(0)
}

/// What a left click on the Review page lands on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReviewClick {
    SelectNew,
    SelectAll,
    SelectNone,
    Slider,
    ScrollThumb,
    ScrollTrack,
    Options,
    Import,
    Back,
    GroupTick(usize),
    GroupName(usize),
    Tile(usize, usize),
    Nothing,
}

/// Hit-test a Review-page click against the last painted frame.
///
/// The scrollbar only claims clicks inside its own track, so the footer buttons
/// and the group cards stay clickable when the list is long enough to scroll.
fn review_click_target(h: &FrameHits, mx: i32, my: i32) -> ReviewClick {
    if h.link_new.contains(mx, my) {
        return ReviewClick::SelectNew;
    }
    if h.link_all.contains(mx, my) {
        return ReviewClick::SelectAll;
    }
    if h.link_none.contains(mx, my) {
        return ReviewClick::SelectNone;
    }
    if h.slider_rect.contains(mx, my) {
        return ReviewClick::Slider;
    }
    if let Some(th) = h.groups_sb_thumb {
        if th.contains(mx, my) {
            return ReviewClick::ScrollThumb;
        }
        if h.groups_sb_track.contains(mx, my) {
            return ReviewClick::ScrollTrack;
        }
    }
    if h.btn_options.contains(mx, my) {
        return ReviewClick::Options;
    }
    if h.btn_import.contains(mx, my) {
        return ReviewClick::Import;
    }
    if h.btn_rev_back.contains(mx, my) {
        return ReviewClick::Back;
    }
    for (gi, gh) in h.group_hits.iter().enumerate() {
        if gh.tick_rect.contains(mx, my) {
            return ReviewClick::GroupTick(gi);
        }
        if gh.name_rect.contains(mx, my) {
            return ReviewClick::GroupName(gi);
        }
        if let Some(&(bi, _, _)) = gh.tiles.iter().find(|(_, tr, _)| tr.contains(mx, my)) {
            return ReviewClick::Tile(gi, bi);
        }
    }
    ReviewClick::Nothing
}

/// New horizontal offset of a strip after one wheel step (`dir > 0` = left / up).
fn strip_scroll_step(cur: i32, dir: i32, step: i32, max_sx: i32) -> i32 {
    let next = if dir > 0 { cur - step } else { cur + step };
    next.clamp(0, max_sx.max(0))
}

#[derive(Default)]
struct FrameHits {
    // Devices page
    dev_rows: Vec<(usize, Rect)>,
    btn_refresh: Rect,
    btn_open: Rect,
    // Scan page
    btn_scan_cancel: Rect,
    // Locked page
    btn_retry: Rect,
    btn_locked_back: Rect,
    // Review page
    link_new: Rect,
    link_all: Rect,
    link_none: Rect,
    slider_track: Rect,
    slider_rect: Rect,
    groups_view: Rect,
    groups_sb_track: Rect,
    groups_sb_thumb: Option<Rect>,
    groups_content_h: i32,
    group_hits: Vec<GroupHit>,
    btn_options: Rect,
    btn_import: Rect,
    btn_rev_back: Rect,
    // Progress page
    btn_imp_cancel: Rect,
    // Done page
    btn_open_folder: Rect,
    btn_import_more: Rect,
    btn_close: Rect,
}

pub struct AppState {
    pub settings: Settings,
    pub theme_cache: ThemeCache,
    pub pal: Palette,
    pub scale: f32,
    pub page: Page,
    busy: Busy,
    pub devs: Vec<Device>,
    pub dev_last_imports: HashMap<String, Option<f64>>,
    pub dev_selected: usize,
    pub dev_scroll: i32,
    pub dev_err: String,
    pub dev: Option<Device>,
    pub plan: Option<Plan>,
    group_uis: Vec<GroupUi>,
    pub focused_group_input: Option<usize>,
    pub thumbs_map: HashMap<String, IconPixmap>,
    pub thumb_count: usize,
    pub review_scroll: i32,
    pub gap_exact: Option<f64>,
    pub gap_step: usize,
    pub dragging_slider: bool,
    pub dragging_sb: Option<(i32, i32)>,
    pub scan_head: String,
    pub scan_text: String,
    pub scan_gen: u64,
    pub scan_cancel: Arc<AtomicBool>,
    pub prog_head: String,
    pub prog_text: String,
    pub prog_file: String,
    pub prog_frac: f32,
    pub prog_stopping: bool,
    pub import_cancel: Arc<AtomicBool>,
    pub last_result: Option<ImportResult>,
    pub message: String,
    pub gate_text: Option<String>,
    pub painted: bool,
    pub leaving: bool,
    pub auto_open_single: bool,
    pub hover_pos: (i32, i32),
    pub last_click: Option<(Instant, i32, i32)>,
    pub retry_at: Option<Instant>,
    pub poll_at: Option<Instant>,
    pub monitor_debounce_at: Option<Instant>,
    pub regroup_at: Option<Instant>,
    pub start_time: Instant,
    hits: FrameHits,
}

impl AppState {
    pub fn new(scale: f32) -> Self {
        let s = settings::load();
        let tc = ThemeCache::new();
        let light = effective_light(&s, &tc);
        let pal = Palette::for_mode(light, &tc.snapshot().accent);
        let gap_step = plan::gap_step_for(s.gap_hours);
        Self {
            gap_exact: Some(s.gap_hours),
            gap_step,
            settings: s,
            theme_cache: tc,
            pal,
            scale,
            page: Page::Devices,
            busy: Busy::None,
            devs: Vec::new(),
            dev_last_imports: HashMap::new(),
            dev_selected: 0,
            dev_scroll: 0,
            dev_err: String::new(),
            dev: None,
            plan: None,
            group_uis: Vec::new(),
            focused_group_input: None,
            thumbs_map: HashMap::new(),
            thumb_count: 0,
            review_scroll: 0,
            dragging_slider: false,
            dragging_sb: None,
            scan_head: String::new(),
            scan_text: i18n::tr("Looking for photos and videos...").into(),
            scan_gen: 0,
            scan_cancel: Arc::new(AtomicBool::new(false)),
            prog_head: i18n::tr("Importing...").into(),
            prog_text: String::new(),
            prog_file: String::new(),
            prog_frac: 0.0,
            prog_stopping: false,
            import_cancel: Arc::new(AtomicBool::new(false)),
            last_result: None,
            message: String::new(),
            gate_text: safety::gate().map(|g| i18n::tr_dyn(&g).into_owned()),
            painted: false,
            leaving: false,
            auto_open_single: false,
            hover_pos: (-1, -1),
            last_click: None,
            retry_at: None,
            poll_at: None,
            monitor_debounce_at: None,
            regroup_at: None,
            start_time: Instant::now(),
            hits: FrameHits::default(),
        }
    }

    pub fn gap_hours(&self) -> f64 {
        self.gap_exact.unwrap_or(GAPS[self.gap_step])
    }

    pub fn set_gap_exact(&mut self, hours: f64) {
        let h = hours.clamp(0.0, 720.0);
        self.gap_step = plan::gap_step_for(h);
        self.gap_exact = Some(h);
    }

    pub fn set_gap_by_step(&mut self, step: usize) {
        let clamped = step.min(GAPS.len() - 1);
        self.gap_step = clamped;
        self.gap_exact = None;
    }

    pub fn refresh_theme(&mut self, slot_icons: &mut SlotIcons) -> bool {
        self.theme_cache.refresh();
        let light = effective_light(&self.settings, &self.theme_cache);
        let new_pal = Palette::for_mode(light, &self.theme_cache.snapshot().accent);
        if new_pal.light != self.pal.light || new_pal.accent != self.pal.accent {
            self.pal = new_pal;
            slot_icons.clear();
            return true;
        }
        false
    }

    pub fn status_map(&self) -> Map<String, Value> {
        let mut st = Map::new();
        st.insert("visible".into(), json!(true));
        st.insert("page".into(), json!(self.page.as_str()));
        st.insert("busy".into(), json!(self.busy.as_str()));
        st.insert(
            "device".into(),
            json!(self.dev.as_ref().map(|d| d.id.as_str()).unwrap_or("")),
        );
        st.insert(
            "gate".into(),
            json!(safety::gate().unwrap_or_default()),
        );
        st.insert("message".into(), json!(self.message));
        st.insert("painted".into(), json!(self.painted));
        st.insert(
            "items".into(),
            json!(self.plan.as_ref().map(plan::total_items).unwrap_or(0)),
        );
        st.insert(
            "selected".into(),
            json!(self.plan.as_ref().map(plan::selected_count).unwrap_or(0)),
        );
        st.insert(
            "groups".into(),
            json!(self.plan.as_ref().map(|p| p.groups.len()).unwrap_or(0)),
        );
        st.insert("devices".into(), json!(self.devs.len()));
        if let Some(ref res) = self.last_result {
            st.insert(
                "result".into(),
                json!({
                    "imported": res.imported,
                    "duplicates": res.duplicates,
                    "failed": res.failed,
                    "deleted": res.deleted,
                    "kept_on_device": res.kept_on_device,
                    "cancelled": res.cancelled,
                }),
            );
        }
        let light = effective_light(&self.settings, &self.theme_cache);
        st.insert("theme".into(), json!(if light { "light" } else { "dark" }));
        st.insert("theme_which".into(), json!("apps"));
        st.insert("theme_setting".into(), json!(self.settings.theme));
        st
    }
}

pub fn effective_light(s: &Settings, tc: &ThemeCache) -> bool {
    match s.theme.as_str() {
        "light" => true,
        "dark" => false,
        _ => tc.snapshot().mode(ThemeTarget::Apps) == ThemeMode::Light,
    }
}

pub fn stopped_status_map() -> Map<String, Value> {
    let s = settings::load();
    let tc = ThemeCache::new();
    let light = effective_light(&s, &tc);
    let mut m = Map::new();
    m.insert("visible".into(), json!(false));
    m.insert("theme".into(), json!(if light { "light" } else { "dark" }));
    m.insert("theme_which".into(), json!("apps"));
    m.insert("theme_setting".into(), json!(s.theme));
    m
}

struct GioMonitor {
    child: Option<Child>,
    read_fd: Option<RawFd>,
    started: Instant,
}

impl GioMonitor {
    fn new() -> Self {
        Self {
            child: None,
            read_fd: None,
            started: Instant::now(),
        }
    }

    fn start(&mut self) -> bool {
        if let Some(ref mut ch) = self.child {
            if matches!(ch.try_wait(), Ok(None)) {
                return true;
            }
        }
        self.stop();
        let Ok(cmd) = gioio::command() else {
            return false;
        };
        let Ok(child) = Command::new(cmd)
            .args(["mount", "-o"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            return false;
        };
        if let Some(ref stdout) = child.stdout {
            let fd = stdout.as_raw_fd();
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFL);
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
            self.read_fd = Some(fd);
        }
        self.child = Some(child);
        self.started = Instant::now();
        true
    }

    fn poll_events(&mut self) -> (bool, bool) {
        let mut saw_output = false;
        if let Some(fd) = self.read_fd {
            let (got, eof) = drain_fd_eof(fd);
            saw_output = got;
            if eof {
                // Writer gone: stop polling the pipe (POLLHUP would wake poll(2) forever).
                self.read_fd = None;
            }
        }
        let mut exited_early = false;
        if let Some(ref mut ch) = self.child {
            if let Ok(Some(_)) = ch.try_wait() {
                if self.started.elapsed() < Duration::from_secs(5) {
                    exited_early = true;
                }
                self.child = None;
                self.read_fd = None;
            }
        }
        (saw_output, exited_early)
    }

    fn stop(&mut self) {
        if let Some(mut ch) = self.child.take() {
            let _ = ch.kill();
            let _ = ch.wait();
        }
        self.read_fd = None;
    }
}

impl Drop for GioMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

fn spawn_refresh_devices(tx: Sender<WorkerMsg>, wake_wr: RawFd) {
    thread::spawn(move || {
        let res = devices::discover().map_err(|e| e.message);
        let _ = tx.send(WorkerMsg::Devices(res));
        wake_fd(wake_wr);
    });
}

fn spawn_resolve_spec(spec: String, tx: Sender<WorkerMsg>, wake_wr: RawFd) {
    thread::spawn(move || {
        let found = devices::resolve(&spec, None);
        let _ = tx.send(WorkerMsg::ResolvedSpec(spec, found));
        wake_fd(wake_wr);
    });
}

fn spawn_scan(
    mut dev: Device,
    sett: Settings,
    gen: u64,
    cancel: Arc<AtomicBool>,
    tx: Sender<WorkerMsg>,
    wake_wr: RawFd,
) {
    thread::spawn(move || {
        let outcome = match devices::probe(&mut dev) {
            ProbeState::Locked => ScanOutcome::Locked(dev),
            ProbeState::Error(msg) => ScanOutcome::Error(msg),
            ProbeState::Ready => {
                let tx_p = tx.clone();
                let cancel_p = Arc::clone(&cancel);
                let mut last_tick = Instant::now() - Duration::from_secs(1);
                let prog = move |n: usize, where_str: &str| -> bool {
                    if cancel_p.load(Ordering::Relaxed) {
                        return false;
                    }
                    if last_tick.elapsed() >= Duration::from_millis(60) {
                        last_tick = Instant::now();
                        let _ = tx_p.send(WorkerMsg::ScanProgress(gen, n, where_str.to_string()));
                        wake_fd(wake_wr);
                    }
                    true
                };
                match scan::scan(&dev, Some(prog)) {
                    Ok(files) => {
                        let st = State::load();
                        let p = plan::build(dev.clone(), &files, &sett, &st, false);
                        ScanOutcome::Ready(dev, Box::new(p))
                    }
                    Err(ScanError::Cancelled) => ScanOutcome::Cancelled,
                    Err(ScanError::Gio(e)) => {
                        if e.is_locked() && dev.kind == "iphone" {
                            dev.locked = true;
                            ScanOutcome::Locked(dev)
                        } else {
                            ScanOutcome::Error(e.message)
                        }
                    }
                }
            }
        };
        let _ = tx.send(WorkerMsg::ScanDone(gen, Box::new(outcome)));
        wake_fd(wake_wr);
    });
}

fn spawn_import(
    dev: Device,
    p: Plan,
    s: Settings,
    cancel: Arc<AtomicBool>,
    tx: Sender<WorkerMsg>,
    wake_wr: RawFd,
) {
    thread::spawn(move || {
        let tx_p = tx.clone();
        let res = importer::run(
            &dev,
            &p,
            &s,
            Some(move |prog: ImportProgress| {
                let _ = tx_p.send(WorkerMsg::ImportProgress(prog));
                wake_fd(wake_wr);
            }),
            Some(cancel),
            None,
            None,
        );
        if let Ok(ref r) = res {
            if s.notify {
                let title = if r.done {
                    i18n::tr("Import finished")
                } else {
                    i18n::tr("Import stopped")
                };
                importer::notify_send(title, &importer::result_text_ui(r), false);
            }
        }
        let _ = tx.send(WorkerMsg::ImportDone(res));
        wake_fd(wake_wr);
    });
}

fn start_open_device(
    state: &mut AppState,
    dev: Device,
    thumbs: &ThumbLoader,
    tx: &Sender<WorkerMsg>,
    wake_wr: RawFd,
) {
    if state.busy == Busy::Import {
        return;
    }
    state.dev = Some(dev.clone());
    state.plan = None;
    state.group_uis.clear();
    state.focused_group_input = None;
    state.thumbs_map.clear();
    thumbs.clear();
    state.retry_at = None;
    state.poll_at = None;
    state.scan_cancel.store(true, Ordering::Relaxed);
    state.scan_cancel = Arc::new(AtomicBool::new(false));
    state.scan_gen = state.scan_gen.wrapping_add(1);
    state.busy = Busy::Scan;
    state.scan_head = plan::tr_tpl("Looking on {0}", "Пошук на {0}").replace("{0}", &dev.name);
    state.scan_text = i18n::tr("Connecting...").into();
    state.page = Page::Scan;
    state.settings = settings::load();
    let mut sett = state.settings.clone();
    sett.gap_hours = state.gap_hours();
    spawn_scan(
        dev,
        sett,
        state.scan_gen,
        Arc::clone(&state.scan_cancel),
        tx.clone(),
        wake_wr,
    );
}

fn enter_review(state: &mut AppState, thumbs: &ThumbLoader) {
    thumbs.clear();
    state.thumbs_map.clear();
    state.thumb_count = 0;
    state.review_scroll = 0;
    state.focused_group_input = None;
    state.group_uis.clear();

    let thumb_px = widgets::px(THUMB_LOGICAL, state.scale).max(48) as u32;
    if let Some(ref p) = state.plan {
        for g in &p.groups {
            state.group_uis.push(GroupUi {
                name_input: TextInput::new(&g.name, i18n::tr("Enter a name")),
                scroll_x: 0,
            });
            for b in &g.bundles {
                if b.kind == "photo" {
                    thumbs.want(b.key.clone(), b.main.clone(), thumb_px);
                }
            }
        }
    }
    state.page = Page::Review;
    state.message = "review".into();
}

fn regroup_now(state: &mut AppState, thumbs: &ThumbLoader) {
    let g = state.gap_hours();
    let Some(ref mut p) = state.plan else {
        return;
    };
    let all_bundles: Vec<_> = p
        .groups
        .drain(..)
        .flat_map(|grp| grp.bundles.into_iter())
        .collect();
    p.groups = plan::make_groups(all_bundles, g);
    state.settings.gap_hours = g;
    if safety::gate().is_none() {
        let mut ch = Map::new();
        if (g - g.trunc()).abs() < 1e-9 {
            ch.insert("gap_hours".into(), json!(g as i64));
        } else {
            ch.insert("gap_hours".into(), json!(g));
        }
        let _ = settings::save(&ch);
    }
    enter_review(state, thumbs);
}

fn select_bundles(state: &mut AppState, mode: &str) {
    let Some(ref mut p) = state.plan else {
        return;
    };
    for grp in &mut p.groups {
        for b in &mut grp.bundles {
            b.selected = match mode {
                "all" => true,
                "none" => false,
                "new" => b.is_new,
                _ => b.selected,
            };
        }
    }
}

fn group_check_state(g: &Group) -> CheckState {
    let sel = g.bundles.iter().filter(|b| b.selected).count();
    if sel == 0 {
        CheckState::Unchecked
    } else if sel == g.bundles.len() {
        CheckState::Checked
    } else {
        CheckState::Partial
    }
}

fn bundle_caption(b: &crate::media::Bundle) -> String {
    let mut extra = Vec::new();
    if b.live {
        extra.push(i18n::tr("Live").to_string());
    } else if b.files.len() > 1 {
        extra.push(format!("+{}", b.files.len() - 1));
    }
    if !b.is_new {
        extra.push(plan::tr_tpl("old", "раніше").to_string());
    }
    if extra.is_empty() {
        b.main.name.clone()
    } else {
        format!("{} · {}", extra.join(" · "), b.main.name)
    }
}

fn tr_err_ui(msg: &str) -> String {
    if i18n::current_locale() == "en" {
        return msg.to_string();
    }
    let tr = i18n::tr_dyn(msg);
    if tr != msg {
        return tr.into_owned();
    }
    match msg {
        "The phone is not connected any more." => {
            return plan::tr_tpl(
                "The phone is not connected any more.",
                "Цей телефон більше не підключено.",
            )
            .to_string();
        }
        "The camera is not connected any more." => {
            return plan::tr_tpl(
                "The camera is not connected any more.",
                "Цю камеру більше не підключено.",
            )
            .to_string();
        }
        "The memory card is not connected any more." => {
            return plan::tr_tpl(
                "The memory card is not connected any more.",
                "Цю карту пам\u{2019}яті більше не підключено.",
            )
            .to_string();
        }
        "The folder is not connected any more." => {
            return plan::tr_tpl(
                "The folder is not connected any more.",
                "Ця тека більше не підключена.",
            )
            .to_string();
        }
        "The device is not connected any more." => {
            return plan::tr_tpl(
                "The device is not connected any more.",
                "Цей пристрій більше не підключено.",
            )
            .to_string();
        }
        _ => {}
    }
    if let Some(rest) = msg.strip_prefix("not deleted: ") {
        return plan::tr_tpl("not deleted: {0}", "не видалено: {0}")
            .replace("{0}", &tr_err_ui(rest));
    }
    if let Some(rest) = msg.strip_prefix("could not remember this import: ") {
        return plan::tr_tpl(
            "could not remember this import: {0}",
            "не вдалося запам\u{2019}ятати цей імпорт: {0}",
        )
        .replace("{0}", rest);
    }
    msg.to_string()
}

fn measure_gate_banner(
    text: &mut TextEngine,
    gate: &str,
    w: i32,
    scale: f32,
    pal: &Palette,
) -> i32 {
    let s = |v: i32| widgets::px(v, scale);
    let (_asc12, _desc12, lh12) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let pad_x = s(14);
    let pad_y = s(8);
    let bar_w = s(pal.tok.accent_bar_w).max(3);
    let lines = widgets::wrap_lines(
        text,
        gate,
        12.0,
        scale,
        FontRole::UiRegular,
        (w - pad_x * 2 - bar_w).max(s(120)),
    );
    pad_y * 2 + (lines.len() as i32) * lh12
}

fn draw_gate_banner(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    gate: &str,
    w: i32,
    scale: f32,
    pal: &Palette,
) {
    let s = |v: i32| widgets::px(v, scale);
    let b1 = widgets::px1(scale);
    let (asc12, _desc12, lh12) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let pad_x = s(14);
    let pad_y = s(8);
    let bar_w = s(pal.tok.accent_bar_w).max(3);
    let lines = widgets::wrap_lines(
        text,
        gate,
        12.0,
        scale,
        FontRole::UiRegular,
        (w - pad_x * 2 - bar_w).max(s(120)),
    );
    let bh = pad_y * 2 + (lines.len() as i32) * lh12;
    surf.fill_rect(0, 0, w, bh, pal.banner);
    surf.fill_rect(0, 0, bar_w, bh, pal.tok.warning);
    surf.fill_rect(0, bh - b1, w, b1, pal.banner_border);
    let mut by = pad_y;
    for line in &lines {
        surf.draw_text(
            text,
            pad_x + bar_w,
            by + asc12,
            w - pad_x,
            line,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.banner_text,
        );
        by += lh12;
    }
}

fn draw_footer_surface(surf: &mut ShmSurface, w: i32, foot_y: i32, foot_h: i32, b1: i32, pal: &Palette) {
    surf.fill_rect(0, foot_y, w, foot_h, pal.sidebar);
    surf.fill_rect(0, foot_y, w, b1, pal.border);
}

fn render_window(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    slot_icons: &mut SlotIcons,
    state: &mut AppState,
) {
    let scale = state.scale;
    let s = |v: i32| widgets::px(v, scale);
    let b1 = widgets::px1(scale);
    let b2 = s(2).max(2);
    let pal = state.pal;
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let hover = state.hover_pos;

    surf.clear(pal.window);
    state.hits = FrameHits::default();

    let (asc12, desc12, lh12) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let (asc10, desc10, _lh10) = text.line_metrics(10.0, scale, FontRole::UiBold);
    let (asc13, _desc13, lh13) = text.line_metrics(13.5, scale, FontRole::UiBold);
    let (asc14, _desc14, lh14) = text.line_metrics(14.0, scale, FontRole::UiBold);
    let (asc20, _desc20, lh20) = text.line_metrics(20.0, scale, FontRole::UiBold);

    let top_y = state
        .gate_text
        .as_deref()
        .map(|g| measure_gate_banner(text, g, w, scale, &pal))
        .unwrap_or(0);

    let pad = s(18);
    let inner_w = (w - pad * 2).max(s(200));

    match state.page {
        Page::Devices => {
            let head_y = top_y + pad;
            let sub_y = head_y + lh20 + s(8);
            let sub_lines = widgets::wrap_lines(
                text,
                i18n::tr("Choose the phone, camera or memory card to import from."),
                12.0,
                scale,
                FontRole::UiRegular,
                inner_w,
            );
            let list_top = sub_y + (sub_lines.len() as i32) * lh12 + s(12);

            let btn_h = s(32);
            let foot_h = s(56);
            let foot_y = h - foot_h;
            let list_h = (foot_y - s(12) - list_top).max(s(90));
            let list_r = Rect::new(pad, list_top, inner_w, list_h);

            if state.devs.is_empty() {
                let hint_text = i18n::tr("No phone, camera or memory card with photos is connected. Connect one with its cable. On a phone choose \"File transfer\" in its USB notification, or unlock it and tap Trust when it asks about this computer.");
                let cpad = s(18);
                let well_sz = s(48);
                let text_x = list_r.x + cpad + well_sz + s(16);
                let text_w = (list_r.x + list_r.w - cpad - text_x).max(s(140));
                let hint_lines = widgets::wrap_lines(text, hint_text, 12.0, scale, FontRole::UiRegular, text_w);
                let card_h = (cpad * 2 + lh14 + s(6) + (hint_lines.len() as i32) * lh12)
                    .max(cpad * 2 + well_sz)
                    .min(list_r.h);
                draw_card(surf, list_r.x, list_r.y, list_r.w, card_h, scale, &pal.tok);

                let well_r = Rect::new(list_r.x + cpad, list_r.y + cpad, well_sz, well_sz);
                let wr = ModernTokens::radius_px(pal.tok.r_tile, well_r.w, well_r.h, scale);
                fill_rounded_rect(surf, well_r.x, well_r.y, well_r.w, well_r.h, wr, pal.card2);
                stroke_rounded_rect(surf, well_r.x, well_r.y, well_r.w, well_r.h, wr, b1, pal.border);
                let ico_sz = s(28) as u32;
                if let Some(pix) = slot_icons.get("import.phone", ico_sz, pal.accent) {
                    surf.blit_icon(
                        well_r.x + (well_r.w - ico_sz as i32) / 2,
                        well_r.y + (well_r.h - ico_sz as i32) / 2,
                        &pix,
                    );
                }

                let mut ty = list_r.y + cpad;
                surf.draw_text(
                    text,
                    text_x,
                    ty + asc14,
                    list_r.x + list_r.w - cpad,
                    i18n::tr("No devices connected"),
                    14.0,
                    scale,
                    FontRole::UiBold,
                    pal.heading,
                );
                ty += lh14 + s(6);
                for line in &hint_lines {
                    if ty + lh12 > list_r.y + card_h - s(6) {
                        break;
                    }
                    surf.draw_text(
                        text,
                        text_x,
                        ty + asc12,
                        list_r.x + list_r.w - cpad,
                        line,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text_dim,
                    );
                    ty += lh12;
                }
            } else {
                let row_h = s(64);
                let row_gap = s(10);
                let row_stride = row_h + row_gap;
                let total_h = (state.devs.len() as i32) * row_h
                    + ((state.devs.len() as i32 - 1).max(0)) * row_gap;
                let max_dev_scroll = (total_h - list_r.h).max(0);
                state.dev_scroll = state.dev_scroll.clamp(0, max_dev_scroll);

                let well_sz = s(42);
                let icon_sz = s(26) as u32;
                let list_bot = list_r.y + list_r.h;

                for (i, d) in state.devs.iter().enumerate() {
                    let ry = list_r.y + (i as i32) * row_stride - state.dev_scroll;
                    if ry + row_h <= list_r.y || ry >= list_bot {
                        continue;
                    }
                    let rr = Rect::new(list_r.x, ry, list_r.w, row_h);
                    let clip_y0 = rr.y.max(list_r.y);
                    let clip_y1 = (rr.y + rr.h).min(list_bot);
                    let hit_rr = Rect::new(rr.x, clip_y0, rr.w, (clip_y1 - clip_y0).max(0));
                    let is_sel = i == state.dev_selected;
                    let is_hov = hit_rr.contains(hover.0, hover.1);
                    let r_card = ModernTokens::radius_px(pal.tok.r_card, rr.w, rr.h, scale);

                    if is_sel {
                        fill_rounded_rect(surf, rr.x, rr.y, rr.w, rr.h, r_card, pal.accent_soft);
                        stroke_rounded_rect(surf, rr.x, rr.y, rr.w, rr.h, r_card, b2, pal.accent);
                        let bar_w = s(pal.tok.accent_bar_w).max(3);
                        let bar_y = rr.y + s(12);
                        let bar_h = (rr.h - s(24)).max(s(12));
                        fill_rounded_rect(
                            surf,
                            rr.x + s(5),
                            bar_y,
                            bar_w,
                            bar_h,
                            bar_w / 2,
                            pal.accent,
                        );
                    } else if is_hov {
                        fill_rounded_rect(surf, rr.x, rr.y, rr.w, rr.h, r_card, pal.hover);
                        stroke_rounded_rect(surf, rr.x, rr.y, rr.w, rr.h, r_card, b1, pal.border_strong);
                    } else {
                        draw_card(surf, rr.x, rr.y, rr.w, rr.h, scale, &pal.tok);
                    }

                    // Icon well (10 lpx rounded)
                    let well_r = Rect::new(rr.x + s(16), rr.y + (rr.h - well_sz) / 2, well_sz, well_sz);
                    let wr = ModernTokens::radius_px(pal.tok.r_tile, well_r.w, well_r.h, scale);
                    let well_bg = if is_sel {
                        mix_rgb(pal.accent, pal.card, 0.78)
                    } else {
                        pal.card2
                    };
                    let well_bdr = if is_sel { pal.accent } else { pal.border };
                    fill_rounded_rect(surf, well_r.x, well_r.y, well_r.w, well_r.h, wr, well_bg);
                    stroke_rounded_rect(surf, well_r.x, well_r.y, well_r.w, well_r.h, wr, b1, well_bdr);

                    let slot = format!("import.{}", d.kind);
                    let icon_col = if is_sel { pal.accent } else { pal.text_dim };
                    if let Some(pix) = slot_icons.get(&slot, icon_sz, icon_col) {
                        blit_icon_clipped(
                            surf,
                            well_r.x + (well_r.w - icon_sz as i32) / 2,
                            well_r.y + (well_r.h - icon_sz as i32) / 2,
                            &pix,
                            list_r,
                        );
                    }

                    // Right-side device kind pill badge
                    let kind_lbl = i18n::tr(devices::kind_text(&d.kind));
                    let badge_h = s(22);
                    let badge_tw = text.measure_width(kind_lbl, 11.5, scale, FontRole::UiRegular);
                    let badge_w = badge_tw + s(16);
                    let badge_r = Rect::new(
                        rr.x + rr.w - s(16) - badge_w,
                        rr.y + (rr.h - badge_h) / 2,
                        badge_w,
                        badge_h,
                    );
                    if badge_r.y >= list_r.y && badge_r.y + badge_r.h <= list_bot {
                        let br = ModernTokens::radius_px(pal.tok.r_pill, badge_r.w, badge_r.h, scale);
                        let b_bg = if is_sel {
                            mix_rgb(pal.accent, pal.card, 0.80)
                        } else {
                            pal.card2
                        };
                        let b_bdr = if is_sel { pal.accent } else { pal.border };
                        let b_fg = if is_sel {
                            if pal.light { pal.accent } else { pal.text }
                        } else {
                            pal.text_dim
                        };
                        fill_rounded_rect(surf, badge_r.x, badge_r.y, badge_r.w, badge_r.h, br, b_bg);
                        stroke_rounded_rect(surf, badge_r.x, badge_r.y, badge_r.w, badge_r.h, br, b1, b_bdr);
                        let (ba, bd, _) = text.line_metrics(11.5, scale, FontRole::UiRegular);
                        let bty = badge_r.y + (badge_r.h - (ba + bd)) / 2 + ba;
                        surf.draw_text(
                            text,
                            badge_r.x + (badge_r.w - badge_tw) / 2,
                            bty,
                            badge_r.x + badge_r.w - s(4),
                            kind_lbl,
                            11.5,
                            scale,
                            FontRole::UiRegular,
                            b_fg,
                        );
                    }

                    let tx = well_r.x + well_r.w + s(12);
                    let text_max_x = (badge_r.x - s(12)).max(tx + s(80));
                    let stack_h = lh13 + s(3) + lh12;
                    let line1_top = rr.y + (rr.h - stack_h) / 2;
                    let line2_top = line1_top + lh13 + s(3);

                    if line1_top >= list_r.y && line1_top + lh13 <= list_bot {
                        surf.draw_text(
                            text,
                            tx,
                            line1_top + asc13,
                            text_max_x,
                            &d.name,
                            13.5,
                            scale,
                            FontRole::UiBold,
                            pal.text,
                        );
                    }
                    if line2_top >= list_r.y && line2_top + lh12 <= list_bot {
                        let sub = match state.dev_last_imports.get(&d.id).copied().flatten() {
                            Some(ts) => {
                                let dt = plan::fmt_datetime_ui(ts);
                                plan::tr_tpl("Last import {0}", "Останній імпорт {0}")
                                    .replace("{0}", &dt)
                            }
                            None => i18n::tr("Not imported from yet").to_string(),
                        };
                        surf.draw_text(
                            text,
                            tx,
                            line2_top + asc12,
                            text_max_x,
                            &sub,
                            12.0,
                            scale,
                            FontRole::UiRegular,
                            pal.text_dim,
                        );
                    }
                    state.hits.dev_rows.push((i, hit_rr));
                }
            }

            // Mask top header cleanly above scrolled cards
            surf.fill_rect(0, top_y, w, (list_top - top_y).max(0), pal.window);
            surf.draw_text(
                text,
                pad,
                head_y + asc20,
                w - pad,
                i18n::tr(DISPLAY_NAME),
                20.0,
                scale,
                FontRole::UiBold,
                pal.heading,
            );
            let mut sy = sub_y;
            for line in &sub_lines {
                surf.draw_text(
                    text,
                    pad,
                    sy + asc12,
                    w - pad,
                    line,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                sy += lh12;
            }

            // Footer bar + full-pill buttons
            surf.fill_rect(0, list_r.y + list_r.h, w, (foot_y - (list_r.y + list_r.h)).max(0), pal.window);
            draw_footer_surface(surf, w, foot_y, foot_h, b1, &pal);

            let btn_y = foot_y + (foot_h - btn_h) / 2;
            let open_lbl = i18n::tr("Import from this device");
            let ref_lbl = i18n::tr("Refresh");
            let open_w =
                (text.measure_width(open_lbl, 12.0, scale, FontRole::UiBold) + s(28)).max(s(172));
            let ref_w =
                (text.measure_width(ref_lbl, 12.0, scale, FontRole::UiRegular) + s(28)).max(s(94));
            let gap = s(8);
            state.hits.btn_open = Rect::new(w - pad - open_w, btn_y, open_w, btn_h);
            state.hits.btn_refresh = Rect::new(state.hits.btn_open.x - gap - ref_w, btn_y, ref_w, btn_h);

            if !state.dev_err.is_empty() {
                let err_w = (state.hits.btn_refresh.x - pad - s(12)).max(s(80));
                let err_ui = tr_err_ui(&state.dev_err);
                let elided = text.elide_right(&err_ui, err_w, 12.0, scale, FontRole::UiRegular);
                let ty = btn_y + (btn_h - (asc12 + desc12)) / 2 + asc12;
                surf.draw_text(
                    text,
                    pad,
                    ty,
                    state.hits.btn_refresh.x - s(10),
                    &elided,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.warn,
                );
            }

            widgets::draw_button(
                surf,
                text,
                state.hits.btn_refresh,
                ref_lbl,
                scale,
                &pal,
                false,
                true,
                state.hits.btn_refresh.contains(hover.0, hover.1),
            );
            widgets::draw_button(
                surf,
                text,
                state.hits.btn_open,
                open_lbl,
                scale,
                &pal,
                true,
                !state.devs.is_empty(),
                state.hits.btn_open.contains(hover.0, hover.1),
            );
        }

        Page::Scan => {
            let y = top_y + pad;
            let cpad = s(22);
            let well_sz = s(52);
            let card_h = cpad * 2 + lh20 + s(10) + lh12 + s(16) + s(12);
            draw_card(surf, pad, y, inner_w, card_h, scale, &pal.tok);

            let well_r = Rect::new(pad + cpad, y + cpad, well_sz, well_sz);
            let wr = ModernTokens::radius_px(pal.tok.r_tile, well_r.w, well_r.h, scale);
            fill_rounded_rect(surf, well_r.x, well_r.y, well_r.w, well_r.h, wr, pal.accent_soft);
            stroke_rounded_rect(surf, well_r.x, well_r.y, well_r.w, well_r.h, wr, b1, pal.accent);
            let dev_slot = state
                .dev
                .as_ref()
                .map(|d| format!("import.{}", d.kind))
                .unwrap_or_else(|| "import.camera".to_string());
            let ico_sz = s(30) as u32;
            if let Some(pix) = slot_icons.get(&dev_slot, ico_sz, pal.accent) {
                surf.blit_icon(
                    well_r.x + (well_r.w - ico_sz as i32) / 2,
                    well_r.y + (well_r.h - ico_sz as i32) / 2,
                    &pix,
                );
            }

            let cx = well_r.x + well_r.w + s(16);
            let c_right = pad + inner_w - cpad;
            let mut cy = y + cpad;
            surf.draw_text(
                text,
                cx,
                cy + asc20,
                c_right,
                &state.scan_head,
                20.0,
                scale,
                FontRole::UiBold,
                pal.heading,
            );
            cy += lh20 + s(8);
            surf.draw_text(
                text,
                cx,
                cy + asc12,
                c_right,
                &state.scan_text,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            cy += lh12 + s(16);
            let bar_r = Rect::new(pad + cpad, cy, (inner_w - cpad * 2).max(s(120)), s(12));
            let phase = (state.start_time.elapsed().as_secs_f32() * 0.65).fract();
            widgets::draw_progress_bar(surf, bar_r, None, phase, &pal, scale);

            let foot_h = s(56);
            let foot_y = h - foot_h;
            draw_footer_surface(surf, w, foot_y, foot_h, b1, &pal);
            let cancel_lbl = i18n::tr("Cancel");
            let bw =
                (text.measure_width(cancel_lbl, 12.0, scale, FontRole::UiRegular) + s(28)).max(s(94));
            let bh = s(32);
            state.hits.btn_scan_cancel = Rect::new(w - pad - bw, foot_y + (foot_h - bh) / 2, bw, bh);
            widgets::draw_button(
                surf,
                text,
                state.hits.btn_scan_cancel,
                cancel_lbl,
                scale,
                &pal,
                false,
                true,
                state.hits.btn_scan_cancel.contains(hover.0, hover.1),
            );
        }

        Page::Locked => {
            let y = top_y + pad;
            let cpad = s(22);
            let well_sz = s(56);
            let cx = pad + cpad + well_sz + s(16);
            let c_right = pad + inner_w - cpad;
            let cw = (c_right - cx).max(s(140));
            let body_lines = widgets::wrap_lines(
                text,
                i18n::tr(devices::LOCKED_MORE),
                12.0,
                scale,
                FontRole::UiRegular,
                cw,
            );
            let pill_h = s(26);
            let card_h = (cpad * 2 + lh20 + s(10) + (body_lines.len() as i32) * lh12 + s(14) + pill_h)
                .max(cpad * 2 + well_sz);
            draw_card(surf, pad, y, inner_w, card_h, scale, &pal.tok);

            let well_r = Rect::new(pad + cpad, y + cpad, well_sz, well_sz);
            let wr = ModernTokens::radius_px(pal.tok.r_card, well_r.w, well_r.h, scale);
            let warn_well_bg = mix_rgb(pal.tok.warning, pal.card, 0.84);
            let warn_well_bdr = mix_rgb(pal.tok.warning, pal.border, 0.45);
            fill_rounded_rect(surf, well_r.x, well_r.y, well_r.w, well_r.h, wr, warn_well_bg);
            stroke_rounded_rect(surf, well_r.x, well_r.y, well_r.w, well_r.h, wr, b1, warn_well_bdr);
            let icon_sz = s(32) as u32;
            if let Some(pix) = slot_icons.get("import.locked", icon_sz, pal.tok.warning) {
                surf.blit_icon(
                    well_r.x + (well_r.w - icon_sz as i32) / 2,
                    well_r.y + (well_r.h - icon_sz as i32) / 2,
                    &pix,
                );
            }

            let mut cy = y + cpad;
            surf.draw_text(
                text,
                cx,
                cy + asc20,
                c_right,
                i18n::tr(devices::LOCKED_TEXT),
                20.0,
                scale,
                FontRole::UiBold,
                pal.heading,
            );
            cy += lh20 + s(10);
            for line in &body_lines {
                surf.draw_text(text, cx, cy + asc12, c_right, line, 12.0, scale, FontRole::UiRegular, pal.text);
                cy += lh12;
            }
            cy += s(14);
            let dev_name = state
                .dev
                .as_ref()
                .map(|d| d.name.as_str())
                .unwrap_or_else(|| i18n::tr("Phone"));
            let lock_state = plan::tr_tpl(
                "{0} · trying again every few seconds",
                "{0} · повторна спроба кожні кілька секунд",
            )
            .replace("{0}", dev_name);
            let ls_w = text.measure_width(&lock_state, 12.0, scale, FontRole::UiRegular);
            let pill_w = (ls_w + s(20)).min(cw);
            let pill_r = Rect::new(cx, cy, pill_w, pill_h);
            let pr = ModernTokens::radius_px(pal.tok.r_pill, pill_r.w, pill_r.h, scale);
            fill_rounded_rect(surf, pill_r.x, pill_r.y, pill_r.w, pill_r.h, pr, pal.card2);
            stroke_rounded_rect(surf, pill_r.x, pill_r.y, pill_r.w, pill_r.h, pr, b1, pal.border);
            let pty = pill_r.y + (pill_r.h - (asc12 + desc12)) / 2 + asc12;
            surf.draw_text(
                text,
                pill_r.x + s(10),
                pty,
                pill_r.x + pill_r.w - s(8),
                &lock_state,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );

            let foot_h = s(56);
            let foot_y = h - foot_h;
            draw_footer_surface(surf, w, foot_y, foot_h, b1, &pal);
            let retry_lbl = i18n::tr("Try again");
            let back_lbl = i18n::tr("Back");
            let retry_w = text.measure_width(retry_lbl, 12.0, scale, FontRole::UiBold) + s(28);
            let back_w = text.measure_width(back_lbl, 12.0, scale, FontRole::UiRegular) + s(28);
            let bw = retry_w.max(back_w).max(s(98));
            let bh = s(32);
            let gap = s(8);
            let by = foot_y + (foot_h - bh) / 2;
            state.hits.btn_locked_back = Rect::new(w - pad - bw, by, bw, bh);
            state.hits.btn_retry = Rect::new(state.hits.btn_locked_back.x - gap - bw, by, bw, bh);
            widgets::draw_button(
                surf,
                text,
                state.hits.btn_retry,
                retry_lbl,
                scale,
                &pal,
                true,
                true,
                state.hits.btn_retry.contains(hover.0, hover.1),
            );
            widgets::draw_button(
                surf,
                text,
                state.hits.btn_locked_back,
                back_lbl,
                scale,
                &pal,
                false,
                true,
                state.hits.btn_locked_back.contains(hover.0, hover.1),
            );
        }

        Page::Review => {
            let gap_h = state.gap_hours();
            if let Some(ref p) = state.plan {
                let total = plan::total_items(p);
                let new_cnt = plan::total_new(p);
                let sel_cnt = plan::selected_count(p);
                let sel_sz = plan::selected_size(p);
                let all_new_exact = new_cnt > 0
                    && p.groups
                        .iter()
                        .flat_map(|g| g.bundles.iter())
                        .all(|b| b.selected == b.is_new);
                let active_new = all_new_exact;
                let active_all = total > 0 && sel_cnt == total && !all_new_exact;
                let active_none = sel_cnt == 0;

                // Keep exact vertical rhythm for heading -> subheading -> controls row
                let head_y = top_y + pad;
                let sub_y = head_y + lh20 + s(8);
                let ctrl_y = sub_y + lh12 + s(10);
                let ctrl_h = s(24);
                let groups_top = ctrl_y + ctrl_h + s(10);

                // Footer bar geometry
                let del_visible = state.settings.delete_after;
                let foot_pad_y = s(12);
                let bottom_text_h = lh12 + if del_visible { lh12 + s(3) } else { 0 };
                let btn_h = s(32);
                let foot_h = foot_pad_y * 2 + bottom_text_h.max(btn_h);
                let foot_y = h - foot_h;

                // Scrollable groups viewport
                let groups_h = (foot_y - s(10) - groups_top).max(s(80));
                let card_h = s(222);
                let card_gap = s(12);
                let content_h = if p.groups.is_empty() {
                    0
                } else {
                    (p.groups.len() as i32) * card_h
                        + ((p.groups.len() as i32 - 1).max(0)) * card_gap
                };
                state.hits.groups_content_h = content_h;
                let need_sb = content_h > groups_h;
                let sb_w = if need_sb { s(12) } else { 0 };
                let cards_w = inner_w - sb_w - if need_sb { s(8) } else { 0 };
                state.hits.groups_view = Rect::new(pad, groups_top, cards_w, groups_h);
                state.hits.groups_sb_track = Rect::new(pad + inner_w - sb_w, groups_top, sb_w, groups_h);

                let max_scroll = (content_h - groups_h).max(0);
                state.review_scroll = state.review_scroll.clamp(0, max_scroll);
                let clip_bottom = groups_top + groups_h;

                // 1. Draw scrollable group cards first (masked cleanly by header & footer after)
                for (gi, g) in p.groups.iter().enumerate() {
                    let cy = groups_top + (gi as i32) * (card_h + card_gap) - state.review_scroll;
                    if cy + card_h <= groups_top || cy >= clip_bottom {
                        state.hits.group_hits.push(GroupHit::default());
                        continue;
                    }
                    let card_r = Rect::new(pad, cy, cards_w, card_h);
                    draw_card(surf, card_r.x, card_r.y, card_r.w, card_r.h, scale, &pal.tok);

                    let mut ghit = GroupHit::default();
                    let gx = card_r.x + s(14);
                    let gx_right = card_r.x + card_r.w - s(14);
                    let mut gy = card_r.y + s(12);

                    // Row 1: rounded checkbox + date heading + right counts
                    let cb_sz = s(16);
                    let cb_r = Rect::new(gx, gy + (lh14 - cb_sz) / 2, cb_sz, cb_sz);
                    if cb_r.y >= groups_top && cb_r.y + cb_r.h <= clip_bottom {
                        widgets::draw_checkbox(
                            surf,
                            cb_r,
                            group_check_state(g),
                            cb_r.contains(hover.0, hover.1),
                            &pal,
                            scale,
                        );
                        ghit.tick_rect = cb_r;
                    }

                    let photos_cnt = g.bundles.iter().filter(|b| b.kind == "photo").count();
                    let videos_cnt = g.bundles.len() - photos_cnt;
                    let mut kparts = Vec::new();
                    if photos_cnt > 0 {
                        kparts.push(if photos_cnt == 1 {
                            plan::tr_tpl("1 photo", "1 фото").to_string()
                        } else {
                            plan::tr_tpl("{0} photos", "{0} фото")
                                .replace("{0}", &plan::fmt_num_u64(photos_cnt as u64))
                        });
                    }
                    if videos_cnt > 0 {
                        kparts.push(if videos_cnt == 1 {
                            plan::tr_tpl("1 video", "1 відео").to_string()
                        } else {
                            plan::tr_tpl("{0} videos", "{0} відео")
                                .replace("{0}", &plan::fmt_num_u64(videos_cnt as u64))
                        });
                    }
                    let g_new = g.bundles.iter().filter(|b| b.is_new).count();
                    let g_sel = g.bundles.iter().filter(|b| b.selected).count();
                    let g_sz: u64 = g.bundles.iter().map(|b| b.size).sum();
                    let counts_str = plan::tr_tpl(
                        "{0} · {1} new · {2} selected · {3}",
                        "{0} · нових: {1} · вибрано: {2} · {3}",
                    )
                    .replace("{0}", &kparts.join(", "))
                    .replace("{1}", &plan::fmt_num_u64(g_new as u64))
                    .replace("{2}", &plan::fmt_num_u64(g_sel as u64))
                    .replace("{3}", &plan::fmt_size_ui(g_sz));
                    let counts_w = text.measure_width(&counts_str, 12.0, scale, FontRole::UiRegular);
                    let counts_x = (gx_right - counts_w).max(gx + cb_sz + s(60));

                    if gy >= groups_top && gy + lh14 <= clip_bottom {
                        let ghead = plan::group_heading_ui(g);
                        surf.draw_text(
                            text,
                            gx + cb_sz + s(10),
                            gy + asc14,
                            counts_x - s(10),
                            &ghead,
                            14.0,
                            scale,
                            FontRole::UiBold,
                            pal.heading,
                        );
                        surf.draw_text(
                            text,
                            counts_x,
                            gy + asc14,
                            gx_right,
                            &counts_str,
                            12.0,
                            scale,
                            FontRole::UiRegular,
                            pal.text_dim,
                        );
                    }
                    gy += lh14 + s(8);

                    // Row 2: 10 lpx rounded group name input + destination folder path
                    let field_h = s(28);
                    let field_w = s(156).max((cards_w / 3).min(s(220)));
                    let name_r = Rect::new(gx, gy, field_w, field_h);
                    if name_r.y >= groups_top && name_r.y + name_r.h <= clip_bottom {
                        if let Some(gui) = state.group_uis.get(gi) {
                            gui.name_input.draw(
                                surf,
                                text,
                                name_r,
                                state.focused_group_input == Some(gi),
                                &pal,
                                scale,
                                0,
                            );
                        }
                        ghit.name_rect = name_r;

                        let tg = plan::targets(g, &state.settings, &p.dest);
                        let mut dests = Vec::new();
                        if g.bundles.iter().any(|b| b.kind == "photo") {
                            dests.push(settings::short_home(&tg.photo));
                        }
                        if g.bundles.iter().any(|b| b.kind == "video") {
                            dests.push(settings::short_home(&tg.video));
                        }
                        let ftext = format!("→ {}", dests.join("   "));
                        let fty = name_r.y + (field_h - (asc12 + desc12)) / 2 + asc12;
                        surf.draw_text(
                            text,
                            name_r.x + name_r.w + s(10),
                            fty,
                            gx_right,
                            &ftext,
                            12.0,
                            scale,
                            FontRole::UiRegular,
                            pal.text_dim,
                        );
                    }
                    gy += field_h + s(10);

                    // Row 3: Horizontal strip of 12 lpx rounded thumbnail cards
                    let strip_h = s(THUMB_LOGICAL + 36);
                    let strip_r = Rect::new(gx, gy, gx_right - gx, strip_h);
                    ghit.strip_rect = strip_r;
                    let tile_w = s(THUMB_LOGICAL + 16);
                    let tile_gap = s(10);
                    let tile_stride = tile_w + tile_gap;
                    let max_sx = strip_max_scroll(g.bundles.len(), tile_w, tile_gap, strip_r.w);
                    ghit.max_scroll_x = max_sx;
                    let scroll_x = match state.group_uis.get_mut(gi) {
                        Some(u) => {
                            // Keep the strip inside its content after a resize or regroup.
                            u.scroll_x = u.scroll_x.clamp(0, max_sx);
                            u.scroll_x
                        }
                        None => 0,
                    };
                    let thumb_sz = s(THUMB_LOGICAL);
                    let tcb_sz = s(16);
                    let strip_clip = Rect::new(
                        strip_r.x,
                        groups_top,
                        strip_r.w,
                        (clip_bottom - groups_top).max(0),
                    );

                    for (bi, b) in g.bundles.iter().enumerate() {
                        let tx = strip_r.x + (bi as i32) * tile_stride - scroll_x;
                        if tx + tile_w <= strip_r.x || tx >= strip_r.x + strip_r.w {
                            continue;
                        }
                        let tile_r = Rect::new(tx, strip_r.y, tile_w, strip_h);
                        let hit_x0 = tile_r.x.max(strip_r.x);
                        let hit_x1 = (tile_r.x + tile_r.w).min(strip_r.x + strip_r.w);
                        let hit_y0 = tile_r.y.max(groups_top);
                        let hit_y1 = (tile_r.y + tile_r.h).min(clip_bottom);
                        let hit_tile = Rect::new(
                            hit_x0,
                            hit_y0,
                            (hit_x1 - hit_x0).max(0),
                            (hit_y1 - hit_y0).max(0),
                        );
                        let tile_hov = hit_tile.w > 0 && hit_tile.h > 0 && hit_tile.contains(hover.0, hover.1);

                        // 12 lpx thumbnail card frame (clamped horizontally to strip_r)
                        let draw_x0 = tile_r.x.max(strip_r.x);
                        let draw_x1 = (tile_r.x + tile_r.w).min(strip_r.x + strip_r.w);
                        let draw_w = draw_x1 - draw_x0;
                        if draw_w > 2 {
                            let r_tile = ModernTokens::radius_px(pal.tok.r_card, draw_w, tile_r.h, scale);
                            let t_bg = if b.selected {
                                pal.accent_soft
                            } else if tile_hov {
                                pal.hover
                            } else {
                                pal.card2
                            };
                            let (t_bw, t_bdr) = if b.selected {
                                (b2, pal.accent)
                            } else if tile_hov {
                                (b1, pal.border_strong)
                            } else {
                                (b1, pal.border)
                            };
                            fill_rounded_rect(surf, draw_x0, tile_r.y, draw_w, tile_r.h, r_tile, t_bg);
                            stroke_rounded_rect(surf, draw_x0, tile_r.y, draw_w, tile_r.h, r_tile, t_bw, t_bdr);
                        }

                        let img_x = tx + s(8);
                        let img_y = strip_r.y + s(6);
                        let tcb_r = Rect::new(img_x + s(4), img_y + s(4), tcb_sz, tcb_sz);

                        // Subtle rounded image backdrop well inside thumbnail card
                        let iw_x0 = img_x.max(strip_r.x);
                        let iw_x1 = (img_x + thumb_sz).min(strip_r.x + strip_r.w);
                        if iw_x1 > iw_x0 + 2 && img_y < clip_bottom && img_y + thumb_sz > groups_top {
                            let iw_w = iw_x1 - iw_x0;
                            let ir = ModernTokens::radius_px(8, iw_w, thumb_sz, scale);
                            let well_bg = if pal.light { pal.window } else { pal.sidebar };
                            fill_rounded_rect(surf, iw_x0, img_y, iw_w, thumb_sz, ir, well_bg);
                        }

                        // Clipped thumbnail / media icon
                        if img_y < clip_bottom && img_y + thumb_sz > groups_top {
                            let pix_opt = if let Some(real) = state.thumbs_map.get(&b.key) {
                                Some(real.clone())
                            } else {
                                let slot = if b.kind == "video" {
                                    "import.video"
                                } else {
                                    "import.photo"
                                };
                                slot_icons.get(slot, s(48).min(thumb_sz) as u32, pal.text_dim)
                            };
                            if let Some(pix) = pix_opt {
                                let px_x = img_x + (thumb_sz - pix.w as i32) / 2;
                                let px_y = img_y + (thumb_sz - pix.h as i32) / 2;
                                blit_icon_clipped(surf, px_x, px_y, &pix, strip_clip);
                            }
                        }

                        // Top-left selection checkbox badge over thumbnail
                        if tcb_r.x >= strip_r.x
                            && tcb_r.x + tcb_r.w <= strip_r.x + strip_r.w
                            && tcb_r.y >= groups_top
                            && tcb_r.y + tcb_r.h <= clip_bottom
                        {
                            let halo = s(2);
                            let hr = ModernTokens::radius_px(5, tcb_r.w + halo * 2, tcb_r.h + halo * 2, scale);
                            fill_rounded_rect(
                                surf,
                                tcb_r.x - halo,
                                tcb_r.y - halo,
                                tcb_r.w + halo * 2,
                                tcb_r.h + halo * 2,
                                hr,
                                pal.sidebar,
                            );
                            widgets::draw_checkbox(
                                surf,
                                tcb_r,
                                if b.selected {
                                    CheckState::Checked
                                } else {
                                    CheckState::Unchecked
                                },
                                tile_hov,
                                &pal,
                                scale,
                            );
                        }

                        // Top-right crisp media badge (VIDEO / LIVE / OLD)
                        type BadgeSpec<'a> = (&'a str, (u8, u8, u8), (u8, u8, u8));
                        let badge_spec: Option<BadgeSpec<'_>> = if b.kind == "video" {
                            Some((plan::tr_tpl("VIDEO", "ВІДЕО"), pal.sidebar, pal.text))
                        } else if b.live {
                            Some((plan::tr_tpl("LIVE", "НАЖИВО"), pal.accent, pal.accent_ink))
                        } else if !b.is_new {
                            Some((plan::tr_tpl("OLD", "РАНІШЕ"), pal.sidebar, pal.text_dim))
                        } else {
                            None
                        };
                        if let Some((blbl, bbg, bfg)) = badge_spec {
                            let btw = text.measure_width(blbl, 10.0, scale, FontRole::UiBold);
                            let bw = btw + s(10);
                            let bh = s(16);
                            let bx = img_x + thumb_sz - bw - s(4);
                            let by = img_y + s(4);
                            if bx >= strip_r.x
                                && bx + bw <= strip_r.x + strip_r.w
                                && by >= groups_top
                                && by + bh <= clip_bottom
                            {
                                let br = ModernTokens::radius_px(pal.tok.r_pill, bw, bh, scale);
                                fill_rounded_rect(surf, bx, by, bw, bh, br, bbg);
                                stroke_rounded_rect(surf, bx, by, bw, bh, br, b1, pal.border);
                                let bty = by + (bh - (asc10 + desc10)) / 2 + asc10;
                                surf.draw_text(
                                    text,
                                    bx + (bw - btw) / 2,
                                    bty,
                                    bx + bw - s(2),
                                    blbl,
                                    10.0,
                                    scale,
                                    FontRole::UiBold,
                                    bfg,
                                );
                            }
                        }

                        // Caption below thumbnail
                        let cap_y = img_y + thumb_sz + s(5);
                        if cap_y >= groups_top && cap_y + lh12 <= clip_bottom && draw_w > s(24) {
                            let raw_cap = bundle_caption(b);
                            let elided = widgets::elide_middle(
                                text,
                                &raw_cap,
                                (tile_w - s(12)).max(s(40)),
                                11.5,
                                scale,
                                FontRole::UiRegular,
                            );
                            let cw = text.measure_width(&elided, 11.5, scale, FontRole::UiRegular);
                            let cx = tx + ((tile_w - cw) / 2).max(s(6));
                            let (ca, _, _) = text.line_metrics(11.5, scale, FontRole::UiRegular);
                            surf.draw_text(
                                text,
                                cx.max(strip_r.x + s(2)),
                                cap_y + ca,
                                (tx + tile_w - s(4)).min(strip_r.x + strip_r.w - s(2)),
                                &elided,
                                11.5,
                                scale,
                                FontRole::UiRegular,
                                if b.selected { pal.text } else { pal.text_dim },
                            );
                        }

                        if hit_tile.w > 0 && hit_tile.h > 0 {
                            ghit.tiles.push((bi, hit_tile, tcb_r));
                        }
                    }

                    state.hits.group_hits.push(ghit);
                }

                // Vertical pill scrollbar
                if need_sb {
                    state.hits.groups_sb_thumb = widgets::draw_v_scrollbar(
                        surf,
                        state.hits.groups_sb_track,
                        content_h,
                        groups_h,
                        state.review_scroll,
                        state.hits.groups_sb_track.contains(hover.0, hover.1) || state.dragging_sb.is_some(),
                        &pal,
                        scale,
                    );
                }

                // 2. Mask top header region & draw Heading + Subheading + Full-Pill Filter & Slider bar
                surf.fill_rect(0, top_y, w, (groups_top - top_y).max(0), pal.window);

                let dev_name = &p.device.name;
                let is_uk = i18n::current_locale() == "uk";
                let head = if total == 0 {
                    plan::tr_tpl("No photos or videos on {0}", "Немає фото й відео на {0}")
                        .replace("{0}", dev_name)
                } else if new_cnt > 0 {
                    if is_uk {
                        format!(
                            "Знайдено {} на {dev_name}",
                            plan::plural_uk(new_cnt, "новий елемент", "нові елементи", "нових елементів")
                        )
                    } else if new_cnt == 1 {
                        plan::tr_tpl("1 new item found on {0}", "Знайдено 1 новий елемент на {0}")
                            .replace("{0}", dev_name)
                    } else {
                        plan::tr_tpl(
                            "{0} new items found on {1}",
                            "Знайдено {0} нових елементів на {1}",
                        )
                        .replace("{0}", &plan::fmt_num_u64(new_cnt as u64))
                        .replace("{1}", dev_name)
                    }
                } else {
                    plan::tr_tpl("Nothing new on {0}", "Немає нічого нового на {0}")
                        .replace("{0}", dev_name)
                };
                surf.draw_text(
                    text,
                    pad,
                    head_y + asc20,
                    w - pad,
                    &head,
                    20.0,
                    scale,
                    FontRole::UiBold,
                    pal.heading,
                );

                let sub = if is_uk {
                    let items_uk = plan::plural_uk(total, "елемент", "елементи", "елементів");
                    match p.last_import {
                        Some(ts) => format!(
                            "{items_uk} на пристрої · останній імпорт {}",
                            plan::fmt_datetime_ui(ts)
                        ),
                        None => format!("{items_uk} на пристрої · ще не імпортовано"),
                    }
                } else {
                    match p.last_import {
                        Some(ts) => {
                            let dt = plan::fmt_datetime_ui(ts);
                            if total == 1 {
                                plan::tr_tpl(
                                    "1 item on the device · last import {0}",
                                    "1 елемент на пристрої · останній імпорт {0}",
                                )
                                .replace("{0}", &dt)
                            } else {
                                plan::tr_tpl(
                                    "{0} items on the device · last import {1}",
                                    "{0} елементів на пристрої · останній імпорт {1}",
                                )
                                .replace("{0}", &plan::fmt_num_u64(total as u64))
                                .replace("{1}", &dt)
                            }
                        }
                        None => {
                            if total == 1 {
                                plan::tr_tpl(
                                    "1 item on the device · not imported from before",
                                    "1 елемент на пристрої · ще не імпортовано",
                                )
                                .to_string()
                            } else {
                                plan::tr_tpl(
                                    "{0} items on the device · not imported from before",
                                    "{0} елементів на пристрої · ще не імпортовано",
                                )
                                .replace("{0}", &plan::fmt_num_u64(total as u64))
                            }
                        }
                    }
                };
                surf.draw_text(
                    text,
                    pad,
                    sub_y + asc12,
                    w - pad,
                    &sub,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );

                // Controls row: Select: [All new] [All] [None]   ...   Adjust groups: [slider] gap_text
                let ctrl_ty = ctrl_y + (ctrl_h - (asc12 + desc12)) / 2 + asc12;
                let mut lx = pad;
                let sel_w = surf.draw_text(
                    text,
                    lx,
                    ctrl_ty,
                    w - pad,
                    i18n::tr("Select:"),
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                lx += sel_w + s(5);

                let pill_pad = s(10);
                let pill_gap = s(4);

                let new_lbl = i18n::tr("All new");
                let new_w = text.measure_width(new_lbl, 12.0, scale, FontRole::UiBold) + pill_pad;
                state.hits.link_new = Rect::new(lx, ctrl_y, new_w, ctrl_h);
                widgets::draw_filter_pill(
                    surf,
                    text,
                    state.hits.link_new,
                    new_lbl,
                    scale,
                    &pal,
                    active_new,
                    state.hits.link_new.contains(hover.0, hover.1),
                );
                lx += new_w + pill_gap;

                let all_lbl = i18n::tr("All");
                let all_w = text.measure_width(all_lbl, 12.0, scale, FontRole::UiBold) + pill_pad;
                state.hits.link_all = Rect::new(lx, ctrl_y, all_w, ctrl_h);
                widgets::draw_filter_pill(
                    surf,
                    text,
                    state.hits.link_all,
                    all_lbl,
                    scale,
                    &pal,
                    active_all,
                    state.hits.link_all.contains(hover.0, hover.1),
                );
                lx += all_w + pill_gap;

                let none_lbl = i18n::tr("None");
                let none_w = text.measure_width(none_lbl, 12.0, scale, FontRole::UiBold) + pill_pad;
                state.hits.link_none = Rect::new(lx, ctrl_y, none_w, ctrl_h);
                widgets::draw_filter_pill(
                    surf,
                    text,
                    state.hits.link_none,
                    none_lbl,
                    scale,
                    &pal,
                    active_none,
                    state.hits.link_none.contains(hover.0, hover.1),
                );
                lx += none_w;

                let gt = plan::gap_text_ui(gap_h);
                let gt_w = text.measure_width(&gt, 12.0, scale, FontRole::UiRegular);
                // Reserve the widest step label so the slider track never moves under the
                // cursor while dragging ("4 hours" -> "7 days" changes the label width).
                let gt_slot = GAPS
                    .iter()
                    .map(|&g| text.measure_width(&plan::gap_text_ui(g), 12.0, scale, FontRole::UiRegular))
                    .fold(gt_w, i32::max);
                let slider_w = s(180);
                let adj_lbl = i18n::tr("Adjust groups:");
                let adj_w = text.measure_width(adj_lbl, 12.0, scale, FontRole::UiRegular);
                let gt_x = w - pad - gt_w;
                let slider_x = w - pad - gt_slot - s(10) - slider_w;
                let adj_x = slider_x - s(10) - adj_w;

                if adj_x > lx + s(12) {
                    surf.draw_text(
                        text,
                        adj_x,
                        ctrl_ty,
                        slider_x - s(4),
                        adj_lbl,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text_dim,
                    );
                    let groove_h = s(6).max(4);
                    let groove_y = ctrl_y + (ctrl_h - groove_h) / 2;
                    let thumb_sz = s(16).max(12);
                    let frac = (state.gap_step as f32) / ((GAPS.len() - 1) as f32);
                    let fill_w = ((slider_w - thumb_sz) as f32 * frac).round() as i32;
                    state.hits.slider_track = Rect::new(slider_x, groove_y, slider_w, groove_h);
                    state.hits.slider_rect = Rect::new(slider_x, ctrl_y, slider_w, ctrl_h);

                    let gr = groove_h / 2;
                    fill_rounded_rect(surf, slider_x, groove_y, slider_w, groove_h, gr, pal.slider_track);
                    let active_w = (fill_w + thumb_sz / 2).clamp(0, slider_w);
                    if active_w > 0 {
                        fill_rounded_rect(surf, slider_x, groove_y, active_w, groove_h, gr, pal.accent);
                    }
                    let tx = slider_x + fill_w;
                    let ty = ctrl_y + (ctrl_h - thumb_sz) / 2;
                    let tr = thumb_sz / 2;
                    let sl_hov = state.hits.slider_rect.contains(hover.0, hover.1) || state.dragging_slider;
                    fill_rounded_rect(surf, tx, ty, thumb_sz, thumb_sz, tr, pal.slider_thumb);
                    stroke_rounded_rect(
                        surf,
                        tx,
                        ty,
                        thumb_sz,
                        thumb_sz,
                        tr,
                        b2,
                        if sl_hov { pal.accent_hover } else { pal.slider_thumb_border },
                    );

                    surf.draw_text(
                        text,
                        gt_x,
                        ctrl_ty,
                        w - pad,
                        &gt,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text_dim,
                    );
                }

                // 3. Mask bottom region & paint elevated sidebar footer bar + full-pill buttons
                surf.fill_rect(0, clip_bottom, w, (foot_y - clip_bottom).max(0), pal.window);
                draw_footer_surface(surf, w, foot_y, foot_h, b1, &pal);

                let opt_lbl = i18n::tr("More options...");
                let back_lbl = i18n::tr("Back");
                let imp_label = if sel_cnt > 0 {
                    format!("{} {}", i18n::tr("Import"), plan::fmt_num_u64(sel_cnt as u64))
                } else {
                    i18n::tr("Import").to_string()
                };
                let back_w =
                    (text.measure_width(back_lbl, 12.0, scale, FontRole::UiRegular) + s(28)).max(s(86));
                let imp_w =
                    (text.measure_width(&imp_label, 12.0, scale, FontRole::UiBold) + s(28)).max(s(106));
                let opt_w =
                    (text.measure_width(opt_lbl, 12.0, scale, FontRole::UiRegular) + s(28)).max(s(126));
                let gap = s(8);
                let btn_y = foot_y + (foot_h - btn_h) / 2;
                state.hits.btn_rev_back = Rect::new(w - pad - back_w, btn_y, back_w, btn_h);
                state.hits.btn_import = Rect::new(state.hits.btn_rev_back.x - gap - imp_w, btn_y, imp_w, btn_h);
                state.hits.btn_options = Rect::new(state.hits.btn_import.x - gap - opt_w, btn_y, opt_w, btn_h);

                let summary = plan::tr_tpl(
                    "{0} selected ({1}) · photos to {2}, videos to {3} · folders named \"{4}\"",
                    "Вибрано {0} ({1}) · фото до {2}, відео до {3} · теки «{4}»",
                )
                .replace("{0}", &plan::fmt_num_u64(sel_cnt as u64))
                .replace("{1}", &plan::fmt_size_ui(sel_sz))
                .replace("{2}", &settings::short_home(&p.dest.photo))
                .replace("{3}", &settings::short_home(&p.dest.video))
                .replace("{4}", &state.settings.pattern);
                let max_sum_w = (state.hits.btn_options.x - pad - s(14)).max(s(100));
                let sum_elided = text.elide_right(&summary, max_sum_w, 12.0, scale, FontRole::UiRegular);
                let sum_y = if del_visible {
                    foot_y + (foot_h - bottom_text_h) / 2 + asc12
                } else {
                    btn_y + (btn_h - (asc12 + desc12)) / 2 + asc12
                };
                surf.draw_text(
                    text,
                    pad,
                    sum_y,
                    state.hits.btn_options.x - s(10),
                    &sum_elided,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                if del_visible {
                    surf.draw_text(
                        text,
                        pad,
                        sum_y + lh12 + s(3),
                        state.hits.btn_options.x - s(10),
                        i18n::tr("Items will be deleted from the device after their copy is checked."),
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.warn,
                    );
                }

                widgets::draw_button(
                    surf,
                    text,
                    state.hits.btn_options,
                    opt_lbl,
                    scale,
                    &pal,
                    false,
                    true,
                    state.hits.btn_options.contains(hover.0, hover.1),
                );
                widgets::draw_button(
                    surf,
                    text,
                    state.hits.btn_import,
                    &imp_label,
                    scale,
                    &pal,
                    true,
                    sel_cnt > 0,
                    state.hits.btn_import.contains(hover.0, hover.1),
                );
                widgets::draw_button(
                    surf,
                    text,
                    state.hits.btn_rev_back,
                    back_lbl,
                    scale,
                    &pal,
                    false,
                    true,
                    state.hits.btn_rev_back.contains(hover.0, hover.1),
                );
            }
        }

        Page::Progress => {
            let y = top_y + pad;
            let cpad = s(22);
            let card_h = cpad * 2 + lh20 + s(10) + lh12 + s(14) + s(14) + s(12) + lh12;
            draw_card(surf, pad, y, inner_w, card_h, scale, &pal.tok);

            let cx = pad + cpad;
            let c_right = pad + inner_w - cpad;
            let mut cy = y + cpad;
            surf.draw_text(
                text,
                cx,
                cy + asc20,
                c_right,
                &state.prog_head,
                20.0,
                scale,
                FontRole::UiBold,
                pal.heading,
            );
            cy += lh20 + s(10);

            let pct = format!("{}%", (state.prog_frac * 100.0).round().clamp(0.0, 100.0) as i32);
            let pct_w = text.measure_width(&pct, 13.5, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                cx,
                cy + asc12,
                c_right - pct_w - s(12),
                &state.prog_text,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            surf.draw_text(
                text,
                c_right - pct_w,
                cy + asc13,
                c_right,
                &pct,
                13.5,
                scale,
                FontRole::UiBold,
                pal.accent,
            );
            cy += lh12 + s(14);

            let bar_r = Rect::new(cx, cy, (c_right - cx).max(s(120)), s(14));
            widgets::draw_progress_bar(surf, bar_r, Some(state.prog_frac), 0.0, &pal, scale);
            cy += s(14) + s(12);

            surf.draw_text(
                text,
                cx,
                cy + asc12,
                c_right,
                &state.prog_file,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );

            let foot_h = s(56);
            let foot_y = h - foot_h;
            draw_footer_surface(surf, w, foot_y, foot_h, b1, &pal);
            let cancel_lbl = i18n::tr("Cancel");
            let bw =
                (text.measure_width(cancel_lbl, 12.0, scale, FontRole::UiRegular) + s(28)).max(s(94));
            let bh = s(32);
            state.hits.btn_imp_cancel = Rect::new(w - pad - bw, foot_y + (foot_h - bh) / 2, bw, bh);
            widgets::draw_button(
                surf,
                text,
                state.hits.btn_imp_cancel,
                cancel_lbl,
                scale,
                &pal,
                false,
                !state.prog_stopping,
                state.hits.btn_imp_cancel.contains(hover.0, hover.1),
            );
        }

        Page::Done => {
            let y = top_y + pad;
            let cpad = s(22);
            let well_sz = s(56);
            let cx = pad + cpad + well_sz + s(16);
            let c_right = pad + inner_w - cpad;
            let cw = (c_right - cx).max(s(140));
            let is_uk = i18n::current_locale() == "uk";

            let (head, body, errs_str, has_folders, status_col) = if let Some(ref res) = state.last_result {
                let (htxt, scol) = if res.cancelled {
                    (i18n::tr("Import stopped"), pal.tok.warning)
                } else if res.failed > 0 {
                    (i18n::tr("Import finished with problems"), pal.warn)
                } else if res.imported == 0 && res.duplicates > 0 {
                    (i18n::tr("Everything was already on this PC"), pal.accent)
                } else {
                    (i18n::tr("Import finished"), pal.good)
                };
                let mut btxt = format!("{}.", importer::capitalize_first(&importer::result_text_ui(res)));
                if !res.folders.is_empty() {
                    let more = res.folders.len() - 1;
                    let first_folder = settings::short_home(&res.folders[0]);
                    if more == 0 {
                        btxt.push('\n');
                        btxt.push_str(
                            &plan::tr_tpl("Saved in {0}", "Збережено в {0}")
                                .replace("{0}", &first_folder),
                        );
                    } else if is_uk {
                        btxt.push_str(&format!(
                            "\nЗбережено в {first_folder} та ще в {}",
                            plan::plural_uk(more, "іншій теці", "інших теках", "інших теках")
                        ));
                    } else if more == 1 {
                        btxt.push('\n');
                        btxt.push_str(
                            &plan::tr_tpl(
                                "Saved in {0} and 1 other folder",
                                "Збережено в {0} та ще в 1 іншій теці",
                            )
                            .replace("{0}", &first_folder),
                        );
                    } else {
                        btxt.push('\n');
                        btxt.push_str(
                            &plan::tr_tpl(
                                "Saved in {0} and {1} other folders",
                                "Збережено в {0} та ще в {1} інших теках",
                            )
                            .replace("{0}", &first_folder)
                            .replace("{1}", &plan::fmt_num_u64(more as u64)),
                        );
                    }
                }
                let errs = res
                    .errors
                    .iter()
                    .map(|e| {
                        let why = tr_err_ui(&e.why);
                        if e.item.is_empty() {
                            why
                        } else {
                            format!("{}: {}", e.item, why)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                (htxt, btxt, errs, !res.folders.is_empty(), scol)
            } else {
                (i18n::tr("Import finished"), String::new(), String::new(), false, pal.good)
            };

            let body_lines = widgets::wrap_lines(text, &body, 12.0, scale, FontRole::UiRegular, cw);
            let card_h = (cpad * 2 + lh20 + s(10) + (body_lines.len() as i32) * lh12)
                .max(cpad * 2 + well_sz);
            draw_card(surf, pad, y, inner_w, card_h, scale, &pal.tok);

            let well_r = Rect::new(pad + cpad, y + cpad, well_sz, well_sz);
            let wr = ModernTokens::radius_px(pal.tok.r_card, well_r.w, well_r.h, scale);
            fill_rounded_rect(
                surf,
                well_r.x,
                well_r.y,
                well_r.w,
                well_r.h,
                wr,
                mix_rgb(status_col, pal.card, 0.84),
            );
            stroke_rounded_rect(
                surf,
                well_r.x,
                well_r.y,
                well_r.w,
                well_r.h,
                wr,
                b1,
                mix_rgb(status_col, pal.border, 0.45),
            );
            let icon_sz = s(32) as u32;
            if let Some(pix) = slot_icons.get("import.done", icon_sz, status_col) {
                surf.blit_icon(
                    well_r.x + (well_r.w - icon_sz as i32) / 2,
                    well_r.y + (well_r.h - icon_sz as i32) / 2,
                    &pix,
                );
            }

            let mut cy = y + cpad;
            surf.draw_text(
                text,
                cx,
                cy + asc20,
                c_right,
                head,
                20.0,
                scale,
                FontRole::UiBold,
                pal.heading,
            );
            cy += lh20 + s(10);
            for line in &body_lines {
                surf.draw_text(text, cx, cy + asc12, c_right, line, 12.0, scale, FontRole::UiRegular, pal.text);
                cy += lh12;
            }

            let foot_h = s(56);
            let foot_y = h - foot_h;

            if !errs_str.is_empty() {
                let ey = y + card_h + s(12);
                let eh = (foot_y - s(14) - ey).max(s(72));
                let er = Rect::new(pad, ey, inner_w, eh);
                let er_r = ModernTokens::radius_px(pal.tok.r_card, er.w, er.h, scale);
                fill_rounded_rect(surf, er.x, er.y, er.w, er.h, er_r, pal.card2);
                stroke_rounded_rect(
                    surf,
                    er.x,
                    er.y,
                    er.w,
                    er.h,
                    er_r,
                    b1,
                    mix_rgb(pal.tok.danger, pal.border, 0.45),
                );
                let mut ly = er.y + s(12);
                surf.draw_text(
                    text,
                    er.x + s(14),
                    ly + asc13,
                    er.x + er.w - s(14),
                    i18n::tr("Problems"),
                    13.5,
                    scale,
                    FontRole::UiBold,
                    pal.warn,
                );
                ly += lh13 + s(6);
                for line in widgets::wrap_lines(text, &errs_str, 12.0, scale, FontRole::UiRegular, er.w - s(28)) {
                    if ly + lh12 > er.y + er.h - s(8) {
                        break;
                    }
                    surf.draw_text(
                        text,
                        er.x + s(14),
                        ly + asc12,
                        er.x + er.w - s(14),
                        &line,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text,
                    );
                    ly += lh12;
                }
            }

            draw_footer_surface(surf, w, foot_y, foot_h, b1, &pal);
            let bh = s(32);
            let btn_y = foot_y + (foot_h - bh) / 2;
            let open_lbl = i18n::tr("Open folder");
            let more_lbl = i18n::tr("Import more");
            let close_lbl = i18n::tr("Close");
            let close_w = (text.measure_width(
                close_lbl,
                12.0,
                scale,
                if !has_folders { FontRole::UiBold } else { FontRole::UiRegular },
            ) + s(28))
            .max(s(92));
            let more_w =
                (text.measure_width(more_lbl, 12.0, scale, FontRole::UiRegular) + s(28)).max(s(112));
            let open_w = (text.measure_width(
                open_lbl,
                12.0,
                scale,
                if has_folders { FontRole::UiBold } else { FontRole::UiRegular },
            ) + s(28))
            .max(s(112));
            let gap = s(8);
            state.hits.btn_close = Rect::new(w - pad - close_w, btn_y, close_w, bh);
            state.hits.btn_import_more = Rect::new(state.hits.btn_close.x - gap - more_w, btn_y, more_w, bh);
            state.hits.btn_open_folder = Rect::new(state.hits.btn_import_more.x - gap - open_w, btn_y, open_w, bh);

            widgets::draw_button(
                surf,
                text,
                state.hits.btn_open_folder,
                open_lbl,
                scale,
                &pal,
                has_folders,
                has_folders,
                state.hits.btn_open_folder.contains(hover.0, hover.1),
            );
            widgets::draw_button(
                surf,
                text,
                state.hits.btn_import_more,
                more_lbl,
                scale,
                &pal,
                false,
                true,
                state.hits.btn_import_more.contains(hover.0, hover.1),
            );
            widgets::draw_button(
                surf,
                text,
                state.hits.btn_close,
                close_lbl,
                scale,
                &pal,
                !has_folders,
                true,
                state.hits.btn_close.contains(hover.0, hover.1),
            );
        }
    }

    // Draw gate banner on top so scrolled content can never bleed into it
    if let Some(gate) = state.gate_text.as_deref() {
        draw_gate_banner(surf, text, gate, w, scale, &pal);
    }
}

fn blit_icon_clipped(surf: &mut ShmSurface, dx: i32, dy: i32, icon: &IconPixmap, clip: Rect) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let x0 = clip.x.max(0);
    let y0 = clip.y.max(0);
    let x1 = (clip.x + clip.w).min(bw);
    let y1 = (clip.y + clip.h).min(bh);
    let stride = surf.width() as usize;
    let dst = surf.pixels_mut();

    for sy in 0..icon.h as i32 {
        let py = dy + sy;
        if py < y0 || py >= y1 {
            continue;
        }
        let srow = (sy as usize) * (icon.w as usize) * 4;
        let drow = (py as usize) * stride * 4;
        for sx in 0..icon.w as i32 {
            let px = dx + sx;
            if px < x0 || px >= x1 {
                continue;
            }
            let si = srow + (sx as usize) * 4;
            let a = icon.rgba[si + 3] as u32;
            if a == 0 {
                continue;
            }
            let di = drow + (px as usize) * 4;
            let r = icon.rgba[si] as u32;
            let g = icon.rgba[si + 1] as u32;
            let b = icon.rgba[si + 2] as u32;
            if a == 255 {
                dst[di] = b as u8;
                dst[di + 1] = g as u8;
                dst[di + 2] = r as u8;
                dst[di + 3] = 255;
            } else {
                let inv = 255 - a;
                dst[di] = ((b * a + dst[di] as u32 * inv + 127) / 255) as u8;
                dst[di + 1] = ((g * a + dst[di + 1] as u32 * inv + 127) / 255) as u8;
                dst[di + 2] = ((r * a + dst[di + 2] as u32 * inv + 127) / 255) as u8;
                dst[di + 3] = 255;
            }
        }
    }
}

fn update_cursor(
    conn: &RustConnection,
    win: u32,
    cursors: &mut CursorManager,
    state: &AppState,
    mx: i32,
    my: i32,
) {
    let kind = match state.page {
        Page::Devices => {
            if state.hits.btn_refresh.contains(mx, my)
                || (state.hits.btn_open.contains(mx, my) && !state.devs.is_empty())
                || state.hits.dev_rows.iter().any(|(_, r)| r.contains(mx, my))
            {
                CursorKind::Pointer
            } else {
                CursorKind::Arrow
            }
        }
        Page::Scan => {
            if state.hits.btn_scan_cancel.contains(mx, my) {
                CursorKind::Pointer
            } else {
                CursorKind::Arrow
            }
        }
        Page::Locked => {
            if state.hits.btn_retry.contains(mx, my) || state.hits.btn_locked_back.contains(mx, my) {
                CursorKind::Pointer
            } else {
                CursorKind::Arrow
            }
        }
        Page::Review => {
            if state.hits.group_hits.iter().any(|g| g.name_rect.contains(mx, my)) {
                CursorKind::Text
            } else if state.hits.link_new.contains(mx, my)
                || state.hits.link_all.contains(mx, my)
                || state.hits.link_none.contains(mx, my)
                || state.hits.slider_rect.contains(mx, my)
                || state.hits.btn_options.contains(mx, my)
                || state.hits.btn_import.contains(mx, my)
                || state.hits.btn_rev_back.contains(mx, my)
                || state.hits.group_hits.iter().any(|g| {
                    g.tick_rect.contains(mx, my)
                        || g.tiles.iter().any(|(_, tr, _)| tr.contains(mx, my))
                })
            {
                CursorKind::Pointer
            } else {
                CursorKind::Arrow
            }
        }
        Page::Progress => {
            if state.hits.btn_imp_cancel.contains(mx, my) && !state.prog_stopping {
                CursorKind::Pointer
            } else {
                CursorKind::Arrow
            }
        }
        Page::Done => {
            if state.hits.btn_open_folder.contains(mx, my)
                || state.hits.btn_import_more.contains(mx, my)
                || state.hits.btn_close.contains(mx, my)
            {
                CursorKind::Pointer
            } else {
                CursorKind::Arrow
            }
        }
    };
    cursors.set(conn, win, kind);
}

fn show_about(
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    on_expose: &mut dyn FnMut(),
) {
    let back_close = format!("{} / {}", i18n::tr("Back"), i18n::tr("Close"));
    dialogs::show_about_dialog(
        conn,
        screen_num,
        win,
        text,
        scale,
        light,
        &AboutInfo {
            app_name: i18n::tr(DISPLAY_NAME),
            version: VERSION,
            summary: i18n::tr("Copies new photos and videos from a phone, camera or memory card into Pictures and Videos, grouped by date, without duplicates."),
            bullets: &[
                i18n::tr("MTP phones, AFC mobile devices, PTP cameras, memory cards and folders"),
                i18n::tr("Stem-based bundles: Live Photo pairs, RAW + JPEG, and edit sidecars"),
                i18n::tr("SHA-256 deduplication and read-back verification before optional delete"),
                i18n::tr("200% HiDPI crisp rendering with live Dark & Light theme switching"),
            ],
            shortcuts: &[
                ("F5", i18n::tr("Refresh connected devices")),
                ("Enter", i18n::tr("Open selected device / Start import")),
                ("F1", i18n::tr("About Import photos and videos")),
                ("Esc", &back_close),
                ("Ctrl+Q", i18n::tr("Quit")),
            ],
            footer: "NFUA OS",
        },
        on_expose,
    );
}

pub fn run_gui(device_spec: String, standalone: bool, shot_path: Option<PathBuf>) -> i32 {
    i18n::reload_active_locale();
    shm_surface::configure_glibc_allocator();
    let sock = ipc::socket_path(APP, false);
    let _lock = if !standalone {
        match InstanceLock::acquire_app(APP) {
            Ok(Some(l)) => Some(l),
            Ok(None) => {
                let msg = if device_spec.is_empty() {
                    "SHOW".to_string()
                } else {
                    format!("SHOW\t{device_spec}")
                };
                return if ipc::hand_over(&sock, &msg, Duration::from_secs(8), Duration::from_secs(2))
                    .is_some()
                {
                    0
                } else {
                    1
                };
            }
            Err(_) => None,
        }
    } else {
        None
    };

    let mut server = if !standalone {
        LineServer::bind(&sock).ok().flatten()
    } else {
        None
    };

    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        eprintln!("{APP}: cannot connect to X11 display");
        return 1;
    };

    // Report the active layout group in key events so Ukrainian text types as Ukrainian.
    keytext::announce_xkb(&conn);
    let scale = shm_surface::detect_scale_strict(Some(&conn), screen_num);
    let Some(mut text) = TextEngine::new(None) else {
        eprintln!("{APP}: libfreetype / libfontconfig unavailable");
        return 1;
    };

    let geom_store = WindowGeomStore::for_app(CFG_APP).ok();
    let def_w = widgets::px(980, scale).max(600) as u32;
    let def_h = widgets::px(680, scale).max(420) as u32;
    let screen = &conn.setup().roots[screen_num];
    let def_x = (i32::from(screen.width_in_pixels) - def_w as i32) / 2;
    let def_y = (i32::from(screen.height_in_pixels) - def_h as i32) / 2;

    let saved = geom_store
        .as_ref()
        .and_then(|st| st.load("main", scale))
        .unwrap_or_else(|| SavedGeom::new(def_x, def_y, def_w, def_h, false, scale));
    let min_w = widgets::px(640, scale).max(480) as u32;
    let min_h = widgets::px(420, scale).max(320) as u32;
    let (wx, wy, ww, wh) =
        window_geom::clamp_to_workarea(&conn, screen_num, saved.x, saved.y, saved.w, saved.h, min_w, min_h);

    let mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW
        | EventMask::FOCUS_CHANGE;

    let Ok(zfw) = window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        wx,
        wy,
        ww,
        wh,
        min_w,
        min_h,
        None,
        mask,
    ) else {
        eprintln!("{APP}: failed to create X11 window");
        return 1;
    };

    window_geom::set_window_title(&conn, zfw.window, i18n::tr(DISPLAY_NAME));
    window_geom::set_wm_class(&conn, zfw.window, APP, APP);

    let mut slot_icons = SlotIcons::new();
    let mut state = AppState::new(scale);
    if let Some(app_pix) = slot_icons.get("import.app", 48, state.pal.accent) {
        if let Ok(Ok(atom_rep)) = conn.intern_atom(false, b"_NET_WM_ICON").map(|c| c.reply()) {
            let icon_data = icons::to_net_wm_icon(&app_pix);
            let _ = conn.change_property32(
                PropMode::REPLACE,
                zfw.window,
                atom_rep.atom,
                AtomEnum::CARDINAL,
                &icon_data,
            );
        }
    }

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, ww, wh);
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut wheel = WheelCoalescer::new();
    let mut clip = ClipboardManager::new(&conn).expect("clipboard atoms");
    let mut menu_icons = IconLoader::new();
    let mut pkeys = PhysicalKeys::from_connection(&conn);
    let mut text_keys = TextKeymap::from_connection(&conn);

    // Signal self-pipe for instant SIGTERM / SIGINT / SIGHUP exit
    let sig_pipe = create_nonblock_pipe();
    if let Some((_, wr)) = sig_pipe {
        SIGNAL_PIPE_WR.store(wr, Ordering::Relaxed);
        SIGNAL_PIPE_RD.store(sig_pipe.map_or(-1, |(rd, _)| rd), Ordering::Relaxed);
        unsafe {
            libc::signal(libc::SIGTERM, handle_term_signal as *const () as usize);
            libc::signal(libc::SIGINT, handle_term_signal as *const () as usize);
            libc::signal(libc::SIGHUP, handle_term_signal as *const () as usize);
        }
    }

    // Worker + Thumb wake pipe
    let wake_pipe = create_nonblock_pipe();
    let wake_rd = wake_pipe.map(|(r, _)| r).unwrap_or(-1);
    let wake_wr = wake_pipe.map(|(_, w)| w).unwrap_or(-1);

    let (tx, rx): (Sender<WorkerMsg>, Receiver<WorkerMsg>) = mpsc::channel();
    let mut thumbs = ThumbLoader::new(wake_wr);
    let mut monitor = GioMonitor::new();

    // Paint initial frame BEFORE mapping window (zero flicker!)
    render_window(&mut surf, &mut text, &mut slot_icons, &mut state);
    let _ = conn.map_window(zfw.window);
    let _ = surf.present(&conn, zfw.window, zfw.gc, zfw.depth);
    let _ = conn.flush();
    state.painted = true;
    window_geom::raise_and_activate(&conn, zfw.root, zfw.window);

    // Kick off initial device discovery / spec open
    if !device_spec.is_empty() {
        spawn_resolve_spec(device_spec, tx.clone(), wake_wr);
    } else {
        state.auto_open_single = true;
        if !monitor.start() {
            state.poll_at = Some(Instant::now() + RETRY_INTERVAL);
        }
        spawn_refresh_devices(tx.clone(), wake_wr);
    }

    let keys_tbl = settings::key_table();
    // Theme / font smoothing changes arrive through inotify on the shared config files; only
    // without inotify does the loop fall back to a once-a-second check.
    let mut theme_watch = nfua_common_rs::inotify::FileWatcher::new(&[
        nfua_common_rs::theme::theme_file(),
        nfua_common_rs::theme::fonts_file(),
    ])
    .ok();
    let mut last_theme_check = Instant::now();
    let shot_deadline = Instant::now() + Duration::from_secs(3);

    let mut pending_ev: Option<x11rb::protocol::Event> = None;
    while !state.leaving {
        let mut dirty = false;

        // 1. Check termination signals
        if let Some((rd, _)) = sig_pipe {
            if drain_fd(rd) {
                state.leaving = true;
                break;
            }
        }

        // 2. Drain worker + thumb wake pipe
        if wake_rd >= 0 {
            drain_fd(wake_rd);
        }
        while let Ok(msg) = rx.try_recv() {
            match msg {
                WorkerMsg::Devices(res) => {
                    let prev_id = state.devs.get(state.dev_selected).map(|d| d.id.clone());
                    match res {
                        Ok(devs) => {
                            state.devs = devs;
                            state.dev_err.clear();
                        }
                        Err(e) => {
                            state.devs.clear();
                            state.dev_err = e;
                        }
                    }
                    let st = State::load();
                    state.dev_last_imports.clear();
                    for d in &state.devs {
                        state.dev_last_imports.insert(d.id.clone(), st.last_import(&d.id));
                    }
                    if let Some(pid) = prev_id {
                        if let Some(idx) = state.devs.iter().position(|d| d.id == pid) {
                            state.dev_selected = idx;
                        } else {
                            state.dev_selected = 0;
                        }
                    } else {
                        state.dev_selected = 0;
                    }
                    if state.auto_open_single {
                        state.auto_open_single = false;
                        if state.devs.len() == 1 {
                            let d = state.devs[0].clone();
                            start_open_device(&mut state, d, &thumbs, &tx, wake_wr);
                        }
                    }
                    dirty = true;
                }
                WorkerMsg::ResolvedSpec(spec, found) => {
                    if let Some(d) = found {
                        start_open_device(&mut state, d, &thumbs, &tx, wake_wr);
                    } else {
                        state.page = Page::Devices;
                        state.dev_err = plan::tr_tpl(
                            "No device {0} is connected.",
                            "Пристрій {0} не підключено.",
                        )
                        .replace("{0}", &spec);
                        state.message = "no device".into();
                        if !monitor.start() {
                            state.poll_at = Some(Instant::now() + RETRY_INTERVAL);
                        }
                        spawn_refresh_devices(tx.clone(), wake_wr);
                    }
                    dirty = true;
                }
                WorkerMsg::ScanProgress(gen, n, where_str) => {
                    if gen == state.scan_gen && state.page == Page::Scan {
                        let suffix = if !where_str.is_empty() && where_str != "." {
                            format!(" · {where_str}")
                        } else {
                            String::new()
                        };
                        state.scan_text = if i18n::current_locale() == "uk" {
                            format!(
                                "Поки знайдено {}{suffix}",
                                plan::plural_uk(n, "фото чи відео", "фото чи відео", "фото й відео")
                            )
                        } else if n == 1 {
                            format!(
                                "{}{suffix}",
                                plan::tr_tpl(
                                    "Found 1 photo or video so far",
                                    "Поки знайдено 1 фото чи відео",
                                )
                            )
                        } else {
                            format!(
                                "{}{suffix}",
                                plan::tr_tpl(
                                    "Found {0} photos and videos so far",
                                    "Поки знайдено {0} фото й відео",
                                )
                                .replace("{0}", &plan::fmt_num_u64(n as u64))
                            )
                        };
                        dirty = true;
                    }
                }
                WorkerMsg::ScanDone(gen, outcome) => {
                    if gen == state.scan_gen {
                        state.busy = Busy::None;
                        match *outcome {
                            ScanOutcome::Cancelled => {}
                            ScanOutcome::Ready(d, p) => {
                                state.dev = Some(d);
                                state.plan = Some(*p);
                                enter_review(&mut state, &thumbs);
                                dirty = true;
                            }
                            ScanOutcome::Locked(d) => {
                                state.dev = Some(d);
                                state.page = Page::Locked;
                                state.message = devices::LOCKED_TEXT.into();
                                state.retry_at = Some(Instant::now() + RETRY_INTERVAL);
                                dirty = true;
                            }
                            ScanOutcome::Error(msg) => {
                                let dname = state.dev.as_ref().map(|d| d.name.clone()).unwrap_or_default();
                                state.page = Page::Devices;
                                let msg_ui = tr_err_ui(&msg);
                                state.dev_err = if dname.is_empty() {
                                    msg_ui
                                } else {
                                    plan::tr_tpl(
                                        "Could not read {0}: {1}",
                                        "Не вдалося прочитати {0}: {1}",
                                    )
                                    .replace("{0}", &dname)
                                    .replace("{1}", &msg_ui)
                                };
                                state.message = msg;
                                spawn_refresh_devices(tx.clone(), wake_wr);
                                dirty = true;
                            }
                        }
                    }
                }
                WorkerMsg::ImportProgress(v) => {
                    if state.page == Page::Progress {
                        let shown = (v.index + 1).min(v.items);
                        state.prog_text = plan::tr_tpl(
                            "Item {0} of {1} · {2} of {3}",
                            "Елемент {0} із {1} · {2} з {3}",
                        )
                        .replace("{0}", &plan::fmt_num_u64(shown as u64))
                        .replace("{1}", &plan::fmt_num_u64(v.items as u64))
                        .replace("{2}", &plan::fmt_size_ui(v.bytes))
                        .replace("{3}", &plan::fmt_size_ui(v.bytes_total));
                        state.prog_frac = if v.bytes_total > 0 {
                            (v.bytes as f32 / v.bytes_total as f32).clamp(0.0, 1.0)
                        } else if v.items > 0 {
                            (v.index as f32 / v.items as f32).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        state.prog_file = v.current;
                        dirty = true;
                    }
                }
                WorkerMsg::ImportDone(res) => {
                    state.busy = Busy::None;
                    state.prog_stopping = false;
                    match res {
                        Ok(r) => {
                            if r.locked {
                                state.last_result = Some(r);
                                state.page = Page::Locked;
                                state.message = devices::LOCKED_TEXT.into();
                                state.retry_at = Some(Instant::now() + RETRY_INTERVAL);
                            } else {
                                state.last_result = Some(r);
                                state.page = Page::Done;
                                state.message = "done".into();
                            }
                        }
                        Err(e) => {
                            let mut r = ImportResult::default();
                            r.errors.push(importer::ImportErrorEntry {
                                item: String::new(),
                                why: e,
                            });
                            state.last_result = Some(r);
                            state.page = Page::Done;
                            state.message = "done".into();
                        }
                    }
                    dirty = true;
                }
            }
        }

        for tr in thumbs.drain_ready() {
            state.thumbs_map.insert(tr.key, tr.pixmap);
            state.thumb_count += 1;
            dirty = true;
        }

        // 3. Check gio monitor output. Always drain the pipe (it is in the poll set on every
        // page; an undrained mount event would make poll(2) return at once forever), but
        // only the Devices page acts on it: going back there refreshes the list anyway.
        let (saw, exited_early) = monitor.poll_events();
        if state.page == Page::Devices {
            if saw {
                state.monitor_debounce_at = Some(Instant::now() + DEBOUNCE_MONITOR);
            }
            if exited_early && state.poll_at.is_none() {
                state.poll_at = Some(Instant::now() + RETRY_INTERVAL);
            }
        }

        // 4. Timers
        let now = Instant::now();
        if let Some(t) = state.monitor_debounce_at {
            if now >= t {
                state.monitor_debounce_at = None;
                if state.busy == Busy::None {
                    spawn_refresh_devices(tx.clone(), wake_wr);
                }
            }
        }
        if let Some(t) = state.poll_at {
            if now >= t {
                if state.page == Page::Devices {
                    state.poll_at = Some(now + RETRY_INTERVAL);
                    if state.busy == Busy::None {
                        spawn_refresh_devices(tx.clone(), wake_wr);
                    }
                } else {
                    state.poll_at = None;
                }
            }
        }
        if let Some(t) = state.retry_at {
            if now >= t {
                state.retry_at = None;
                if state.page == Page::Locked {
                    if let Some(d) = state.dev.clone() {
                        start_open_device(&mut state, d, &thumbs, &tx, wake_wr);
                        dirty = true;
                    }
                }
            }
        }
        if let Some(t) = state.regroup_at {
            if now >= t {
                state.regroup_at = None;
                regroup_now(&mut state, &thumbs);
                dirty = true;
            }
        }
        let theme_changed = match theme_watch.as_mut() {
            Some(w) => !w.drain_changes().is_empty(),
            None => last_theme_check.elapsed() >= THEME_FALLBACK_CHECK,
        };
        if theme_changed {
            last_theme_check = now;
            if state.refresh_theme(&mut slot_icons) {
                dirty = true;
            }
            text.reload_smoothing();
        }
        if state.page == Page::Scan {
            dirty = true; // animate indeterminate progress bar
        }

        // 5. Handle IPC commands
        if let Some(ref mut srv) = server {
            let mut ipc_show_spec: Option<String> = None;
            let mut ipc_quit = false;
            let mut ipc_applied: Vec<(String, Value)> = Vec::new();
            let status_snap = state.status_map();
            srv.poll_once(|line, _pid| {
                if let Some(reply) = cli::serve_hook(
                    line,
                    &keys_tbl,
                    || settings::load().to_map(),
                    |k, v| {
                        let parsed = settings::parse_key(k, &v)?;
                        let mut m = Map::new();
                        m.insert(k.to_string(), parsed.clone());
                        settings::save(&m)?;
                        ipc_applied.push((k.to_string(), parsed));
                        Ok(())
                    },
                    || status_snap.clone(),
                ) {
                    return Some(reply);
                }
                if line == "PING" {
                    return Some("OK".into());
                }
                if line == "QUIT" {
                    ipc_quit = true;
                    return Some("OK".into());
                }
                if line == "SHOW" || line.starts_with("SHOW\t") {
                    let spec = line.strip_prefix("SHOW\t").unwrap_or("").to_string();
                    ipc_show_spec = Some(spec);
                    return Some("OK".into());
                }
                Some("ERR unknown command".into())
            });
            if !ipc_applied.is_empty() {
                state.settings = settings::load();
                let mut ipc_regroup = false;
                for (k, v) in ipc_applied {
                    if k == "theme" {
                        state.refresh_theme(&mut slot_icons);
                    }
                    if k == "gap_hours" {
                        if let Some(f) = v.as_f64() {
                            state.set_gap_exact(f);
                            ipc_regroup = true;
                        }
                    }
                }
                if ipc_regroup && state.plan.is_some() {
                    regroup_now(&mut state, &thumbs);
                }
                dirty = true;
            }
            if let Some(spec) = ipc_show_spec {
                window_geom::raise_and_activate(&conn, zfw.root, zfw.window);
                if !spec.is_empty() && state.busy != Busy::Import {
                    spawn_resolve_spec(spec, tx.clone(), wake_wr);
                }
                dirty = true;
            }
            if ipc_quit {
                state.leaving = true;
                break;
            }
        }

        // 6. X11 events (coalescing MotionNotify for zero flicker)
        let mut pending_motion: Option<(i32, i32)> = None;
        while let Some(ev) = pending_ev.take().or_else(|| conn.poll_for_event().ok().flatten()) {
            match ev {
                ref ev if keytext::is_keymap_change(ev) => {
                    // Layouts were added / switched sets: re-read both key tables.
                    pkeys = PhysicalKeys::from_connection(&conn);
                    text_keys = TextKeymap::from_connection(&conn);
                }
                Event::Expose(e) if e.window == zfw.window && e.count == 0 => {
                    dirty = true;
                }
                Event::ConfigureNotify(cn) if cn.window == zfw.window => {
                    let nw = u32::from(cn.width).max(1);
                    let nh = u32::from(cn.height).max(1);
                    if nw != surf.width() || nh != surf.height() {
                        surf.ensure_size(&conn, nw, nh);
                        dirty = true;
                    }
                }
                Event::SelectionRequest(req) => {
                    clip.handle_selection_request(&conn, &req);
                }
                Event::SelectionClear(sc) => {
                    clip.handle_selection_clear(&sc);
                }
                Event::ClientMessage(cm) if cm.window == zfw.window => {
                    if cm.type_ == zfw.wm_protocols
                        && cm.data.as_data32()[0] == zfw.wm_delete_window
                    {
                        if try_close(&conn, screen_num, zfw.window, &mut text, &mut surf, zfw.gc, zfw.depth, &mut state) {
                            break;
                        }
                        dirty = true;
                    }
                }
                Event::MotionNotify(m) if m.event == zfw.window => {
                    pending_motion = Some((i32::from(m.event_x), i32::from(m.event_y)));
                }
                Event::LeaveNotify(l) if l.event == zfw.window => {
                    state.hover_pos = (-1, -1);
                    cursors.set(&conn, zfw.window, CursorKind::Arrow);
                    dirty = true;
                }
                Event::ButtonRelease(br) if br.event == zfw.window && br.detail == 1 => {
                    if state.dragging_slider {
                        state.dragging_slider = false;
                        state.regroup_at = Some(Instant::now() + DEBOUNCE_REGROUP);
                        dirty = true;
                    }
                    if state.dragging_sb.is_some() {
                        state.dragging_sb = None;
                        dirty = true;
                    }
                }
                Event::ButtonPress(bp) if bp.event == zfw.window => {
                    let (mx, my) = (i32::from(bp.event_x), i32::from(bp.event_y));
                    state.hover_pos = (mx, my);

                    // Mouse wheel
                    if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                        let horiz = matches!(bp.detail, 6 | 7);
                        match state.page {
                            Page::Devices => {
                                let step = widgets::px(64, scale);
                                if dir > 0 {
                                    state.dev_scroll = (state.dev_scroll - step).max(0);
                                } else {
                                    state.dev_scroll += step;
                                }
                                dirty = true;
                            }
                            Page::Review => {
                                if state.hits.slider_rect.contains(mx, my) {
                                    if wheel.accept(dir, bp.time) {
                                        let cur = state.gap_step;
                                        let next = if dir > 0 {
                                            (cur + 1).min(GAPS.len() - 1)
                                        } else {
                                            cur.saturating_sub(1)
                                        };
                                        if next != cur {
                                            state.set_gap_by_step(next);
                                            state.regroup_at = Some(Instant::now() + DEBOUNCE_REGROUP);
                                            dirty = true;
                                        }
                                    }
                                } else {
                                    let shift = bp.state.contains(KeyButMask::SHIFT);
                                    if shift || horiz {
                                        if let Some((gi, max_sx)) = state
                                            .hits
                                            .group_hits
                                            .iter()
                                            .enumerate()
                                            .find(|(_, g)| g.strip_rect.contains(mx, my))
                                            .map(|(gi, g)| (gi, g.max_scroll_x))
                                        {
                                            if let Some(gui) = state.group_uis.get_mut(gi) {
                                                let step = widgets::px(60, scale);
                                                let next = strip_scroll_step(gui.scroll_x, dir, step, max_sx);
                                                if next != gui.scroll_x {
                                                    gui.scroll_x = next;
                                                    dirty = true;
                                                }
                                            }
                                        }
                                    } else {
                                        let step = widgets::px(48, scale);
                                        let max_s = (state.hits.groups_content_h - state.hits.groups_view.h).max(0);
                                        if dir > 0 {
                                            state.review_scroll = (state.review_scroll - step).max(0);
                                        } else {
                                            state.review_scroll = (state.review_scroll + step).min(max_s);
                                        }
                                        dirty = true;
                                    }
                                }
                            }
                            _ => {}
                        }
                        continue;
                    }

                    // Right-click context menu
                    if bp.detail == 3 {
                        let mut items = Vec::new();
                        match state.page {
                            Page::Devices => {
                                if let Some((idx, _)) = state.hits.dev_rows.iter().find(|(_, r)| r.contains(mx, my)) {
                                    state.dev_selected = *idx;
                                    items.push(MenuItem::action("open_dev", i18n::tr("Import from this device")).with_shortcut("Enter"));
                                    items.push(MenuItem::action("forget_dev", i18n::tr("Forget import history...")).with_danger());
                                    items.push(MenuItem::Separator);
                                }
                                items.push(MenuItem::action("refresh", i18n::tr("Refresh")).with_shortcut("F5"));
                            }
                            Page::Review => {
                                items.push(MenuItem::action("sel_new", i18n::tr("Select all new")));
                                items.push(MenuItem::action("sel_all", i18n::tr("Select all")));
                                items.push(MenuItem::action("sel_none", i18n::tr("Select none")));
                                items.push(MenuItem::Separator);
                                items.push(MenuItem::action("options", i18n::tr("More options...")));
                                items.push(MenuItem::action("back", i18n::tr("Back to devices")));
                            }
                            _ => {}
                        }
                        if !items.is_empty() {
                            items.push(MenuItem::Separator);
                        }
                        items.push(MenuItem::action("about", i18n::tr("About Import photos and videos")).with_shortcut("F1"));

                        let rx_root = i32::from(bp.root_x);
                        let ry_root = i32::from(bp.root_y);
                        let mut on_exp = || {
                            let _ = surf.present(&conn, zfw.window, zfw.gc, zfw.depth);
                            let _ = conn.flush();
                        };
                        if let Some(picked) = context_menu::show_context_menu_with_expose(
                            &conn,
                            screen_num,
                            &mut text,
                            &mut menu_icons,
                            &items,
                            rx_root,
                            ry_root,
                            scale,
                            None,
                            Some(state.pal.light),
                            Some(&mut on_exp),
                        ) {
                            match picked.as_str() {
                                "open_dev" => {
                                    if let Some(d) = state.devs.get(state.dev_selected).cloned() {
                                        start_open_device(&mut state, d, &thumbs, &tx, wake_wr);
                                    }
                                }
                                "forget_dev" => {
                                    if let Some(d) = state.devs.get(state.dev_selected).cloned() {
                                        if safety::gate().is_none() {
                                            let ok = dialogs::show_confirm_dialog(
                                                &conn,
                                                screen_num,
                                                zfw.window,
                                                &mut text,
                                                scale,
                                                state.pal.light,
                                                &ConfirmOpts {
                                                    title: i18n::tr("Forget device"),
                                                    heading: i18n::tr("Forget import history for this device?"),
                                                    body: i18n::tr("Files already on this PC are not deleted, but every item on the device will appear as new next time."),
                                                    confirm_label: i18n::tr("Forget"),
                                                    cancel_label: i18n::tr("Cancel"),
                                                    danger: true,
                                                },
                                                &mut on_exp,
                                            );
                                            if ok {
                                                let mut st = State::load();
                                                st.forget(&d.id);
                                                let _ = st.save();
                                                spawn_refresh_devices(tx.clone(), wake_wr);
                                            }
                                        }
                                    }
                                }
                                "refresh" => spawn_refresh_devices(tx.clone(), wake_wr),
                                "sel_new" => select_bundles(&mut state, "new"),
                                "sel_all" => select_bundles(&mut state, "all"),
                                "sel_none" => select_bundles(&mut state, "none"),
                                "options" => {
                                    open_options_modal(
                                        &conn,
                                        screen_num,
                                        zfw.window,
                                        &mut text,
                                        &mut clip,
                                        &mut surf,
                                        zfw.gc,
                                        zfw.depth,
                                        &mut state,
                                        &thumbs,
                                    );
                                }
                                "back" => back_to_devices(&mut state, &thumbs, &mut monitor, &tx, wake_wr),
                                "about" => show_about(&conn, screen_num, zfw.window, &mut text, scale, state.pal.light, &mut on_exp),
                                _ => {}
                            }
                            dirty = true;
                        }
                        continue;
                    }

                    if bp.detail != 1 {
                        continue;
                    }

                    // Double-click detection
                    let is_dbl = state
                        .last_click
                        .map(|(t, lx, ly)| {
                            t.elapsed() < Duration::from_millis(400)
                                && (lx - mx).abs() < 6
                                && (ly - my).abs() < 6
                        })
                        .unwrap_or(false);
                    state.last_click = Some((Instant::now(), mx, my));

                    match state.page {
                        Page::Devices => {
                            if let Some((idx, _)) = state.hits.dev_rows.iter().find(|(_, r)| r.contains(mx, my)) {
                                let i = *idx;
                                state.dev_selected = i;
                                if is_dbl {
                                    if let Some(d) = state.devs.get(i).cloned() {
                                        start_open_device(&mut state, d, &thumbs, &tx, wake_wr);
                                    }
                                }
                                dirty = true;
                            } else if state.hits.btn_refresh.contains(mx, my) {
                                spawn_refresh_devices(tx.clone(), wake_wr);
                                dirty = true;
                            } else if state.hits.btn_open.contains(mx, my) {
                                if let Some(d) = state.devs.get(state.dev_selected).cloned() {
                                    start_open_device(&mut state, d, &thumbs, &tx, wake_wr);
                                    dirty = true;
                                }
                            }
                        }
                        Page::Scan => {
                            if state.hits.btn_scan_cancel.contains(mx, my) {
                                back_to_devices(&mut state, &thumbs, &mut monitor, &tx, wake_wr);
                                dirty = true;
                            }
                        }
                        Page::Locked => {
                            if state.hits.btn_retry.contains(mx, my) {
                                if let Some(d) = state.dev.clone() {
                                    start_open_device(&mut state, d, &thumbs, &tx, wake_wr);
                                    dirty = true;
                                }
                            } else if state.hits.btn_locked_back.contains(mx, my) {
                                back_to_devices(&mut state, &thumbs, &mut monitor, &tx, wake_wr);
                                dirty = true;
                            }
                        }
                        Page::Review => {
                            state.focused_group_input = None;
                            match review_click_target(&state.hits, mx, my) {
                                ReviewClick::SelectNew => {
                                    select_bundles(&mut state, "new");
                                    dirty = true;
                                }
                                ReviewClick::SelectAll => {
                                    select_bundles(&mut state, "all");
                                    dirty = true;
                                }
                                ReviewClick::SelectNone => {
                                    select_bundles(&mut state, "none");
                                    dirty = true;
                                }
                                ReviewClick::Slider => {
                                    state.dragging_slider = true;
                                    update_slider_from_x(&mut state, mx);
                                    state.regroup_at = Some(Instant::now() + DEBOUNCE_REGROUP);
                                    dirty = true;
                                }
                                ReviewClick::ScrollThumb => {
                                    state.dragging_sb = Some((my, state.review_scroll));
                                    dirty = true;
                                }
                                ReviewClick::ScrollTrack => {
                                    let max_s = (state.hits.groups_content_h - state.hits.groups_view.h).max(0);
                                    let frac = ((my - state.hits.groups_sb_track.y) as f64
                                        / state.hits.groups_sb_track.h.max(1) as f64)
                                        .clamp(0.0, 1.0);
                                    state.review_scroll = (frac * max_s as f64).round() as i32;
                                    dirty = true;
                                }
                                ReviewClick::Options => {
                                    open_options_modal(
                                        &conn,
                                        screen_num,
                                        zfw.window,
                                        &mut text,
                                        &mut clip,
                                        &mut surf,
                                        zfw.gc,
                                        zfw.depth,
                                        &mut state,
                                        &thumbs,
                                    );
                                    dirty = true;
                                }
                                ReviewClick::Import => {
                                    start_import_action(
                                        &conn,
                                        screen_num,
                                        zfw.window,
                                        &mut text,
                                        &mut surf,
                                        zfw.gc,
                                        zfw.depth,
                                        &mut state,
                                        &thumbs,
                                        &tx,
                                        wake_wr,
                                    );
                                    dirty = true;
                                }
                                ReviewClick::Back => {
                                    back_to_devices(&mut state, &thumbs, &mut monitor, &tx, wake_wr);
                                    dirty = true;
                                }
                                ReviewClick::GroupTick(gi) => {
                                    if let Some(ref mut p) = state.plan {
                                        if let Some(g) = p.groups.get_mut(gi) {
                                            let new_on = group_check_state(g) == CheckState::Unchecked;
                                            for b in &mut g.bundles {
                                                b.selected = new_on;
                                            }
                                        }
                                    }
                                    dirty = true;
                                }
                                ReviewClick::GroupName(gi) => {
                                    state.focused_group_input = Some(gi);
                                    let rel_x = mx - state.hits.group_hits[gi].name_rect.x - widgets::input_pad_x(scale);
                                    if let Some(gui) = state.group_uis.get_mut(gi) {
                                        if is_dbl {
                                            gui.name_input.select_all = true;
                                        } else {
                                            gui.name_input.place_cursor_at_x(&mut text, rel_x, scale);
                                        }
                                    }
                                    dirty = true;
                                }
                                ReviewClick::Tile(gi, bi) => {
                                    if let Some(ref mut p) = state.plan {
                                        if let Some(b) = p.groups.get_mut(gi).and_then(|g| g.bundles.get_mut(bi)) {
                                            b.selected = !b.selected;
                                        }
                                    }
                                    dirty = true;
                                }
                                ReviewClick::Nothing => {}
                            }
                        }
                        Page::Progress => {
                            if state.hits.btn_imp_cancel.contains(mx, my) && !state.prog_stopping {
                                state.import_cancel.store(true, Ordering::Relaxed);
                                state.prog_stopping = true;
                                state.prog_text = i18n::tr("Stopping after the current item...").into();
                                dirty = true;
                            }
                        }
                        Page::Done => {
                            if state.hits.btn_open_folder.contains(mx, my) {
                                if let Some(ref r) = state.last_result {
                                    if let Some(first) = r.folders.first() {
                                        importer::open_folder_external(first);
                                    }
                                }
                            } else if state.hits.btn_import_more.contains(mx, my) {
                                back_to_devices(&mut state, &thumbs, &mut monitor, &tx, wake_wr);
                                dirty = true;
                            } else if state.hits.btn_close.contains(mx, my) {
                                state.leaving = true;
                                break;
                            }
                        }
                    }
                }
                Event::KeyPress(kp) if kp.event == zfw.window => {
                    let ctrl = kp.state.contains(KeyButMask::CONTROL);
                    let ks0 = pkeys.group0_keysym(kp.detail);

                    if ctrl && (ks0 == 0x0071 || ks0 == 0x0051) {
                        if try_close(&conn, screen_num, zfw.window, &mut text, &mut surf, zfw.gc, zfw.depth, &mut state) {
                            break;
                        }
                        dirty = true;
                        continue;
                    }
                    if ks0 == XK_F1 {
                        let mut on_exp = || {
                            let _ = surf.present(&conn, zfw.window, zfw.gc, zfw.depth);
                            let _ = conn.flush();
                        };
                        show_about(&conn, screen_num, zfw.window, &mut text, scale, state.pal.light, &mut on_exp);
                        dirty = true;
                        continue;
                    }

                    // Active group name input on Review page
                    if state.page == Page::Review {
                        if let Some(gi) = state.focused_group_input {
                            if ks0 == XK_ESCAPE || ks0 == XK_RETURN || ks0 == XK_KP_ENTER || ks0 == XK_TAB {
                                state.focused_group_input = None;
                                dirty = true;
                                continue;
                            }
                            if let Some(gui) = state.group_uis.get_mut(gi) {
                                let mut edited = false;
                                if ctrl {
                                    match ks0 {
                                        0x0061 | 0x0041 => {
                                            gui.name_input.select_all = true;
                                            dirty = true;
                                        }
                                        0x0063 | 0x0043 => {
                                            clip.set_text(&conn, zfw.window, gui.name_input.text.clone());
                                        }
                                        0x0078 | 0x0058 => {
                                            clip.set_text(&conn, zfw.window, gui.name_input.text.clone());
                                            gui.name_input.set_text("");
                                            edited = true;
                                        }
                                        0x0076 | 0x0056 => {
                                            if let Some(pasted) =
                                                clip.read_text(&conn, zfw.window, false, Duration::from_millis(120))
                                            {
                                                gui.name_input.insert_str(&pasted);
                                                edited = true;
                                            }
                                        }
                                        _ => {}
                                    }
                                } else {
                                    match ks0 {
                                        XK_BACKSPACE => edited = gui.name_input.backspace(),
                                        XK_DELETE => edited = gui.name_input.delete(),
                                        XK_LEFT => {
                                            gui.name_input.move_left();
                                            dirty = true;
                                        }
                                        XK_RIGHT => {
                                            gui.name_input.move_right();
                                            dirty = true;
                                        }
                                        XK_HOME => {
                                            gui.name_input.move_home();
                                            dirty = true;
                                        }
                                        XK_END => {
                                            gui.name_input.move_end();
                                            dirty = true;
                                        }
                                        _ => {
                                            if let Some(ch) = text_keys.typed_char(kp.detail, u16::from(kp.state)) {
                                                gui.name_input.insert_char(ch);
                                                edited = true;
                                            }
                                        }
                                    }
                                }
                                if edited {
                                    if let Some(ref mut p) = state.plan {
                                        if let Some(g) = p.groups.get_mut(gi) {
                                            g.name = gui.name_input.text.clone();
                                        }
                                    }
                                    dirty = true;
                                }
                                continue;
                            }
                        }
                    }

                    match state.page {
                        Page::Devices => match ks0 {
                            XK_UP => {
                                state.dev_selected = state.dev_selected.saturating_sub(1);
                                dirty = true;
                            }
                            XK_DOWN => {
                                if !state.devs.is_empty() {
                                    state.dev_selected = (state.dev_selected + 1).min(state.devs.len() - 1);
                                    dirty = true;
                                }
                            }
                            XK_RETURN | XK_KP_ENTER => {
                                if let Some(d) = state.devs.get(state.dev_selected).cloned() {
                                    start_open_device(&mut state, d, &thumbs, &tx, wake_wr);
                                    dirty = true;
                                }
                            }
                            XK_F5 => {
                                spawn_refresh_devices(tx.clone(), wake_wr);
                                dirty = true;
                            }
                            XK_ESCAPE => {
                                state.leaving = true;
                                break;
                            }
                            _ => {}
                        },
                        Page::Scan => {
                            if ks0 == XK_ESCAPE {
                                back_to_devices(&mut state, &thumbs, &mut monitor, &tx, wake_wr);
                                dirty = true;
                            }
                        }
                        Page::Locked => match ks0 {
                            XK_RETURN | XK_KP_ENTER | XK_F5 => {
                                if let Some(d) = state.dev.clone() {
                                    start_open_device(&mut state, d, &thumbs, &tx, wake_wr);
                                    dirty = true;
                                }
                            }
                            XK_ESCAPE => {
                                back_to_devices(&mut state, &thumbs, &mut monitor, &tx, wake_wr);
                                dirty = true;
                            }
                            _ => {}
                        },
                        Page::Review => match ks0 {
                            XK_PAGE_UP | XK_UP => {
                                let step = if ks0 == XK_PAGE_UP { widgets::px(200, scale) } else { widgets::px(48, scale) };
                                state.review_scroll = (state.review_scroll - step).max(0);
                                dirty = true;
                            }
                            XK_PAGE_DOWN | XK_DOWN => {
                                let step = if ks0 == XK_PAGE_DOWN { widgets::px(200, scale) } else { widgets::px(48, scale) };
                                let max_s = (state.hits.groups_content_h - state.hits.groups_view.h).max(0);
                                state.review_scroll = (state.review_scroll + step).min(max_s);
                                dirty = true;
                            }
                            XK_HOME => {
                                state.review_scroll = 0;
                                dirty = true;
                            }
                            XK_END => {
                                state.review_scroll = (state.hits.groups_content_h - state.hits.groups_view.h).max(0);
                                dirty = true;
                            }
                            XK_RETURN | XK_KP_ENTER => {
                                start_import_action(
                                    &conn,
                                    screen_num,
                                    zfw.window,
                                    &mut text,
                                    &mut surf,
                                    zfw.gc,
                                    zfw.depth,
                                    &mut state,
                                    &thumbs,
                                    &tx,
                                    wake_wr,
                                );
                                dirty = true;
                            }
                            XK_ESCAPE => {
                                back_to_devices(&mut state, &thumbs, &mut monitor, &tx, wake_wr);
                                dirty = true;
                            }
                            _ => {}
                        },
                        Page::Progress => {
                            if ks0 == XK_ESCAPE && !state.prog_stopping {
                                state.import_cancel.store(true, Ordering::Relaxed);
                                state.prog_stopping = true;
                                state.prog_text = i18n::tr("Stopping after the current item...").into();
                                dirty = true;
                            }
                        }
                        Page::Done => match ks0 {
                            XK_ESCAPE | XK_RETURN | XK_KP_ENTER | XK_SPACE => {
                                state.leaving = true;
                                break;
                            }
                            _ => {}
                        },
                    }
                }
                _ => {}
            }
        }

        if let Some((mx, my)) = pending_motion {
            state.hover_pos = (mx, my);
            if state.dragging_slider {
                update_slider_from_x(&mut state, mx);
                dirty = true;
            } else if let Some((start_y, start_scroll)) = state.dragging_sb {
                let track_h = state.hits.groups_sb_track.h.max(1);
                let max_s = (state.hits.groups_content_h - state.hits.groups_view.h).max(0);
                let delta = ((my - start_y) as f64 * (state.hits.groups_content_h as f64 / track_h as f64)).round() as i32;
                state.review_scroll = (start_scroll + delta).clamp(0, max_s);
                dirty = true;
            } else {
                update_cursor(&conn, zfw.window, &mut cursors, &state, mx, my);
                dirty = true;
            }
        }

        if state.leaving {
            break;
        }

        if dirty {
            render_window(&mut surf, &mut text, &mut slot_icons, &mut state);
            let _ = surf.present(&conn, zfw.window, zfw.gc, zfw.depth);
            let _ = conn.flush();
        }

        // Optional `--shot PATH` automated capture once rendered & settled
        if let Some(ref sp) = shot_path {
            let ready_for_shot = match state.page {
                Page::Devices => !state.devs.is_empty() || Instant::now() >= shot_deadline,
                Page::Review => {
                    let photo_cnt = state
                        .plan
                        .as_ref()
                        .map(|p| {
                            p.groups
                                .iter()
                                .flat_map(|g| g.bundles.iter())
                                .filter(|b| b.kind == "photo")
                                .count()
                        })
                        .unwrap_or(0);
                    state.thumb_count >= photo_cnt.min(3) || Instant::now() >= shot_deadline
                }
                Page::Locked | Page::Done => true,
                _ => Instant::now() >= shot_deadline,
            };
            if ready_for_shot {
                render_window(&mut surf, &mut text, &mut slot_icons, &mut state);
                let _ = surf.present(&conn, zfw.window, zfw.gc, zfw.depth);
                let _ = conn.flush();
                let _ = surf.save_png(sp);
                state.leaving = true;
                break;
            }
        }

        // 7. Sleep cleanly in poll(2) over X11 + IPC + wake pipe + signal pipe + monitor pipe
        let mut pfds = Vec::with_capacity(8);
        pfds.push(libc::pollfd {
            fd: conn.stream().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        if let Some((rd, _)) = sig_pipe {
            pfds.push(libc::pollfd {
                fd: rd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if wake_rd >= 0 {
            pfds.push(libc::pollfd {
                fd: wake_rd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some(ref srv) = server {
            pfds.push(libc::pollfd {
                fd: srv.listener_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            for cfd in srv.client_fds() {
                pfds.push(libc::pollfd {
                    fd: cfd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
        }
        if let Some(ref tw) = theme_watch {
            pfds.push(libc::pollfd {
                fd: tw.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some(mfd) = monitor.read_fd {
            pfds.push(libc::pollfd {
                fd: mfd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let timeout_ms = if state.page == Page::Scan || shot_path.is_some() {
            // Indeterminate progress animation / screenshot readiness checks.
            24
        } else {
            let now = Instant::now();
            let theme_due = theme_watch
                .is_none()
                .then(|| last_theme_check + THEME_FALLBACK_CHECK);
            // A monitor child that died without closing its pipe must still be noticed.
            let monitor_due = (monitor.child.is_some() && monitor.read_fd.is_none())
                .then(|| now + Duration::from_secs(5));
            poll_timeout_ms(
                now,
                &[
                    state.monitor_debounce_at,
                    state.poll_at,
                    state.retry_at,
                    state.regroup_at,
                    theme_due,
                    monitor_due,
                ],
            )
        };
        // Rendering can do round trips that pull events into x11rb's own queue; the socket is
        // then empty and poll(2) would sleep past them. Take one queued event first.
        if pending_ev.is_none() {
            pending_ev = conn.poll_for_event().ok().flatten();
        }
        if pending_ev.is_none() {
            unsafe {
                libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
            }
        }
    }

    // Persist window outer geometry cleanly before destroying window
    if let Some(ref store) = geom_store {
        if safety::gate().is_none() || !safety::in_harness() {
            if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, zfw.root, zfw.window) {
                let _ = store.save("main", SavedGeom::new(ox, oy, ow, oh, false, scale));
            }
        }
    }

    state.scan_cancel.store(true, Ordering::Relaxed);
    state.import_cancel.store(true, Ordering::Relaxed);
    monitor.stop();
    thumbs.stop();
    cursors.release(&conn);
    let _ = conn.unmap_window(zfw.window);
    surf.release(&conn);
    let _ = conn.free_gc(zfw.gc);
    let _ = conn.destroy_window(zfw.window);
    let _ = conn.sync();
    if let Some((r, w)) = sig_pipe {
        SIGNAL_PIPE_WR.store(-1, Ordering::Relaxed);
        unsafe {
            libc::close(r);
            libc::close(w);
        }
    }
    if let Some((r, w)) = wake_pipe {
        unsafe {
            libc::close(r);
            libc::close(w);
        }
    }
    0
}

fn update_slider_from_x(state: &mut AppState, mx: i32) {
    let r = state.hits.slider_track;
    if r.w <= 1 {
        return;
    }
    let frac = ((mx - r.x) as f32 / r.w as f32).clamp(0.0, 1.0);
    let idx = (frac * (GAPS.len() - 1) as f32).round() as usize;
    state.set_gap_by_step(idx);
}

fn back_to_devices(
    state: &mut AppState,
    thumbs: &ThumbLoader,
    monitor: &mut GioMonitor,
    tx: &Sender<WorkerMsg>,
    wake_wr: RawFd,
) {
    state.retry_at = None;
    state.scan_cancel.store(true, Ordering::Relaxed);
    thumbs.clear();
    state.busy = Busy::None;
    state.page = Page::Devices;
    if !monitor.start() {
        state.poll_at = Some(Instant::now() + RETRY_INTERVAL);
    }
    spawn_refresh_devices(tx.clone(), wake_wr);
}

#[allow(clippy::too_many_arguments)]
fn try_close(
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    text: &mut TextEngine,
    surf: &mut ShmSurface,
    gc: u32,
    depth: u8,
    state: &mut AppState,
) -> bool {
    if state.busy == Busy::Import && !state.leaving {
        let mut on_exp = || {
            let _ = surf.present(conn, win, gc, depth);
            let _ = conn.flush();
        };
        let ok = dialogs::show_confirm_dialog(
            conn,
            screen_num,
            win,
            text,
            state.scale,
            state.pal.light,
            &ConfirmOpts {
                title: i18n::tr(DISPLAY_NAME),
                heading: i18n::tr("An import is running. Stop it after the current item?"),
                body: i18n::tr("Items already copied remain safely saved on this PC."),
                confirm_label: i18n::tr("Yes"),
                cancel_label: i18n::tr("No"),
                danger: false,
            },
            &mut on_exp,
        );
        if !ok {
            return false;
        }
    }
    state.leaving = true;
    true
}

#[allow(clippy::too_many_arguments)]
fn open_options_modal(
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    text: &mut TextEngine,
    clip: &mut ClipboardManager,
    surf: &mut ShmSurface,
    gc: u32,
    depth: u8,
    state: &mut AppState,
    thumbs: &ThumbLoader,
) {
    let mut on_exp = || {
        let _ = surf.present(conn, win, gc, depth);
        let _ = conn.flush();
    };
    let Some(res) = options_dlg::show_options_dialog(
        conn,
        screen_num,
        win,
        text,
        clip,
        state.scale,
        &state.pal,
        &state.settings,
        &mut on_exp,
    ) else {
        return;
    };

    let mut ch = Map::new();
    ch.insert("pictures".into(), json!(res.pictures));
    ch.insert("videos".into(), json!(res.videos));
    ch.insert("pattern".into(), json!(res.pattern));
    if (res.gap_hours - res.gap_hours.trunc()).abs() < 1e-9 {
        ch.insert("gap_hours".into(), json!(res.gap_hours as i64));
    } else {
        ch.insert("gap_hours".into(), json!(res.gap_hours));
    }
    ch.insert("delete_after".into(), json!(res.delete_after));

    if safety::gate().is_some() {
        state.settings.pictures = res.pictures;
        state.settings.videos = res.videos;
        state.settings.pattern = res.pattern;
        state.settings.gap_hours = res.gap_hours;
        state.settings.delete_after = res.delete_after;
    } else if settings::save(&ch).is_ok() {
        state.settings = settings::load();
    }

    if let Some(ref mut p) = state.plan {
        p.dest = settings::destinations(&state.settings);
    }
    if (res.gap_hours - state.gap_hours()).abs() > 1e-9 {
        state.set_gap_exact(res.gap_hours);
        regroup_now(state, thumbs);
    }
}

#[allow(clippy::too_many_arguments)]
fn start_import_action(
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    text: &mut TextEngine,
    surf: &mut ShmSurface,
    gc: u32,
    depth: u8,
    state: &mut AppState,
    thumbs: &ThumbLoader,
    tx: &Sender<WorkerMsg>,
    wake_wr: RawFd,
) {
    let mut on_exp = || {
        let _ = surf.present(conn, win, gc, depth);
        let _ = conn.flush();
    };
    if let Some(why) = safety::gate() {
        let why_ui = i18n::tr_dyn(&why);
        let app_ui = i18n::tr(DISPLAY_NAME);
        dialogs::show_confirm_dialog(
            conn,
            screen_num,
            win,
            text,
            state.scale,
            state.pal.light,
            &ConfirmOpts {
                title: app_ui,
                heading: app_ui,
                body: &why_ui,
                confirm_label: i18n::tr("OK"),
                cancel_label: i18n::tr("Close"),
                danger: false,
            },
            &mut on_exp,
        );
        state.message = "refused".into();
        return;
    }
    let Some(ref p) = state.plan else {
        return;
    };
    if plan::selected_count(p) == 0 {
        return;
    }
    if state.settings.delete_after {
        let ok = dialogs::show_confirm_dialog(
            conn,
            screen_num,
            win,
            text,
            state.scale,
            state.pal.light,
            &ConfirmOpts {
                title: i18n::tr("Delete from device"),
                heading: i18n::tr("Delete the imported items from the device?"),
                body: i18n::tr("Each item is read again from the device and compared with its copy on this PC first; only matching items are deleted. Deleted items cannot be brought back on the device."),
                confirm_label: i18n::tr("Yes"),
                cancel_label: i18n::tr("No"),
                danger: true,
            },
            &mut on_exp,
        );
        if !ok {
            return;
        }
    }

    let Some(dev) = state.dev.clone() else {
        return;
    };
    let plan_clone = p.clone();
    let sett_clone = state.settings.clone();
    state.import_cancel = Arc::new(AtomicBool::new(false));
    state.busy = Busy::Import;
    state.prog_stopping = false;
    thumbs.clear();
    state.prog_head = plan::tr_tpl("Importing from {0}", "Імпортування з {0}").replace("{0}", &dev.name);
    state.prog_text = i18n::tr("Starting...").into();
    state.prog_file.clear();
    state.prog_frac = 0.0;
    state.page = Page::Progress;
    spawn_import(
        dev,
        plan_clone,
        sett_clone,
        Arc::clone(&state.import_cancel),
        tx.clone(),
        wake_wr,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A long Review page: scrollbar present, three groups, footer buttons.
    fn long_review_hits() -> FrameHits {
        let mut h = FrameHits {
            link_new: Rect::new(10, 10, 40, 20),
            link_all: Rect::new(60, 10, 40, 20),
            link_none: Rect::new(110, 10, 40, 20),
            slider_rect: Rect::new(600, 10, 200, 20),
            groups_view: Rect::new(10, 40, 900, 500),
            groups_sb_track: Rect::new(920, 40, 12, 500),
            groups_sb_thumb: Some(Rect::new(920, 40, 12, 120)),
            groups_content_h: 1400,
            btn_options: Rect::new(500, 560, 120, 30),
            btn_import: Rect::new(630, 560, 120, 30),
            btn_rev_back: Rect::new(760, 560, 120, 30),
            ..FrameHits::default()
        };
        h.group_hits.push(GroupHit {
            tick_rect: Rect::new(20, 50, 16, 16),
            name_rect: Rect::new(20, 80, 200, 28),
            strip_rect: Rect::new(20, 120, 880, 200),
            max_scroll_x: 0,
            tiles: vec![(0, Rect::new(20, 120, 100, 200), Rect::new(24, 124, 16, 16))],
        });
        h.group_hits.push(GroupHit::default()); // scrolled out of view
        h
    }

    #[test]
    fn scrollbar_does_not_swallow_clicks_on_a_long_list() {
        let h = long_review_hits();
        // Regression: with a scrollbar every click below it in the chain was ignored.
        assert_eq!(review_click_target(&h, 690, 575), ReviewClick::Import);
        assert_eq!(review_click_target(&h, 560, 575), ReviewClick::Options);
        assert_eq!(review_click_target(&h, 820, 575), ReviewClick::Back);
        assert_eq!(review_click_target(&h, 25, 55), ReviewClick::GroupTick(0));
        assert_eq!(review_click_target(&h, 100, 90), ReviewClick::GroupName(0));
        assert_eq!(review_click_target(&h, 60, 200), ReviewClick::Tile(0, 0));
        // The scrollbar still owns its own track.
        assert_eq!(review_click_target(&h, 925, 60), ReviewClick::ScrollThumb);
        assert_eq!(review_click_target(&h, 925, 400), ReviewClick::ScrollTrack);
        assert_eq!(review_click_target(&h, 700, 20), ReviewClick::Slider);
        assert_eq!(review_click_target(&h, 120, 20), ReviewClick::SelectNone);
        // Empty card space and an off-screen group (default rects) hit nothing.
        assert_eq!(review_click_target(&h, 600, 300), ReviewClick::Nothing);
        assert_eq!(review_click_target(&h, 0, 0), ReviewClick::Nothing);
    }

    #[test]
    fn short_list_without_scrollbar_routes_clicks_too() {
        let mut h = long_review_hits();
        h.groups_sb_thumb = None;
        h.groups_sb_track = Rect::new(920, 40, 0, 500);
        assert_eq!(review_click_target(&h, 690, 575), ReviewClick::Import);
        assert_eq!(review_click_target(&h, 925, 60), ReviewClick::Nothing);
    }

    #[test]
    fn strip_scroll_is_bounded_by_its_tiles() {
        // 10 tiles of 100 px with 10 px gaps = 1090 px in a 500 px strip.
        assert_eq!(strip_max_scroll(10, 100, 10, 500), 590);
        // Everything fits: no scrolling at all.
        assert_eq!(strip_max_scroll(3, 100, 10, 500), 0);
        assert_eq!(strip_max_scroll(0, 100, 10, 500), 0);
        let max = strip_max_scroll(10, 100, 10, 500);
        let mut x = 0;
        for _ in 0..50 {
            x = strip_scroll_step(x, -1, 60, max);
        }
        assert_eq!(x, max, "scrolling right stops at the last tile");
        for _ in 0..50 {
            x = strip_scroll_step(x, 1, 60, max);
        }
        assert_eq!(x, 0, "scrolling left stops at the first tile");
        assert_eq!(strip_scroll_step(0, -1, 60, 0), 0, "a strip that fits never moves");
    }

    #[test]
    fn term_signal_flag_reaches_modal_loops() {
        assert!(!term_requested());
        handle_term_signal(libc::SIGTERM);
        assert!(term_requested());
        TERM_REQUESTED.store(false, Ordering::Relaxed);
    }

    #[test]
    fn idle_loop_sleeps_forever_and_deadlines_round_up() {
        let now = Instant::now();
        assert_eq!(poll_timeout_ms(now, &[]), -1);
        assert_eq!(poll_timeout_ms(now, &[None, None]), -1);
        let t = poll_timeout_ms(now, &[None, Some(now + Duration::from_micros(1500)), Some(now + Duration::from_secs(3))]);
        assert_eq!(t, 2, "earliest deadline wins, rounded up");
        // Overdue deadlines poll without sleeping, never a negative (= infinite) timeout.
        assert_eq!(poll_timeout_ms(now + Duration::from_secs(1), &[Some(now)]), 0);
        assert_eq!(poll_timeout_ms(now, &[Some(now + Duration::from_secs(86_400 * 365))]), i32::MAX);
    }

    #[test]
    fn monitor_pipe_eof_is_reported_so_it_leaves_the_poll_set() {
        let (rd, wr) = create_nonblock_pipe().expect("pipe");
        assert_eq!(drain_fd_eof(rd), (false, false), "empty open pipe: no data, no EOF");
        unsafe {
            libc::write(wr, b"mount\n".as_ptr().cast(), 6);
        }
        assert_eq!(drain_fd_eof(rd), (true, false));
        unsafe {
            libc::write(wr, b"x".as_ptr().cast(), 1);
            libc::close(wr);
        }
        assert_eq!(drain_fd_eof(rd), (true, true));
        assert_eq!(drain_fd_eof(rd), (false, true));
        unsafe {
            libc::close(rd);
        }
    }

    #[test]
    fn caret_never_panics_on_a_field_narrower_than_its_padding() {
        assert_eq!(widgets::caret_x(20, 5, 100), 25);
        assert_eq!(widgets::caret_x(20, 500, 100), 100);
        assert_eq!(widgets::caret_x(20, -30, 100), 20);
        // clip_x left of the text start (tiny window / large right_reserved).
        assert_eq!(widgets::caret_x(20, 5, 4), 20);
        assert_eq!(widgets::caret_x(20, i32::MIN / 2, i32::MIN), 20);
    }
}
