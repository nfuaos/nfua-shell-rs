//! Native 200% HiDPI X11 MIT-SHM UI for NFUA System Restore (`nfua-restore-rs`).
//!
//! Implements 1:1 visual and behavioral parity with `nfua_restore/ui/app.py`:
//! - System Restore Wizard (`--wizard`, default): Welcome (with Undo / Pending / No-points states)
//!   -> Restore Points List (`Show more`, `Scan for affected programs`, right-click context menu)
//!   -> Confirm (red warning box with package counts + Finish shield button -> confirm -> helper -> Restart)
//! - Create a restore point (`--create-dialog`): description input, single in-flight guard, progress + Cancel
//! - Configure system protection (`--configure-dialog`): protection radio, auto-before-changes, schedule
//!   dropdown, disk usage + spinboxes (with wheel coalescing), 4-column points table with multi-select,
//!   Pin/Unpin, Delete, Delete all, OK/Cancel/Apply
//! - Scan for affected programs modal (`ScanDialog`): 3 grouped package tables + kernels + notes
//! - Restore result dialog (`--result-dialog`, `--after-sign-in` with display wait/retry)

use std::collections::HashSet;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::context_menu::{self, MenuItem, MenuMark};
use nfua_common_rs::dialogs::{self, AboutInfo, ConfirmOpts};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::paths as common_paths;
use nfua_common_rs::scrollbar::{clamp_len, VScrollbar};
use nfua_common_rs::session;
use nfua_common_rs::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_DELETE, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT,
    XK_RETURN, XK_RIGHT, XK_SPACE, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::{self, ThemeCache};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConfigureWindowAux, ConnectionExt, EventMask, KeyButMask};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::cli::{ParsedArgs, WindowMode};
use crate::config::{self, RestoreConfig};
use crate::data::{self, Ctx, PointMeta, ScanReport};
use crate::dbus_client::{self, RestoreClient, ServiceError};
use crate::icons::{self, RestoreIcon};
use crate::names;
use crate::widgets::{
    self, ButtonStyle, Palette, Rect, HEADING_LPX, SMALL_LPX, UI_LPX,
};

const SHORT_LIST: usize = 5;
const EX_TEMPFAIL: i32 = 75;
const XK_BACKSPACE: u32 = 0xff08;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_F1: u32 = 0xffbe;
const XK_KP_ENTER: u32 = 0xff8d;

const SCHEDULE_KEYS: &[&str] = &["none", "daily", "weekly"];
const SCHEDULE_LABELS: &[&str] = &["None", "Every day", "Every week"];

/// Which top-level dialog is currently shown in the main window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveView {
    WizardWelcome,
    WizardList,
    WizardConfirm,
    Create,
    Configure,
    Scan,
    Result,
}

impl ActiveView {
    pub fn geom_key(self) -> Option<&'static str> {
        match self {
            Self::WizardWelcome | Self::WizardList | Self::WizardConfirm => Some("wizard"),
            Self::Create => Some("create"),
            Self::Configure => Some("configure"),
            Self::Scan | Self::Result => None,
        }
    }

    pub fn default_logical_size(self) -> (u32, u32) {
        match self {
            Self::WizardWelcome | Self::WizardList | Self::WizardConfirm => (620, 470),
            Self::Create => (440, 168),
            Self::Configure => (600, 600),
            Self::Scan => (560, 560),
            Self::Result => (460, 146),
        }
    }

    pub fn min_logical_size(self) -> (u32, u32) {
        match self {
            Self::WizardWelcome | Self::WizardList | Self::WizardConfirm => (540, 400),
            Self::Create => (420, 160),
            Self::Configure => (540, 520),
            Self::Scan => (480, 440),
            Self::Result => (420, 130),
        }
    }

    pub fn window_title(self) -> &'static str {
        match self {
            Self::WizardWelcome | Self::WizardList | Self::WizardConfirm | Self::Scan | Self::Result => {
                names::WIZARD
            }
            Self::Create => "System Protection",
            Self::Configure => "System Protection for the system disk",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HitId {
    Back,
    Next,
    Finish,
    Cancel,
    RadioUndo,
    RadioChoose,
    CancelPending,
    OpenConfigure,
    ShowMore,
    ScanBtn,
    WizardRow(usize),
    // Create
    DescEdit,
    CreateBtn,
    CreateConfigureBtn,
    // Configure
    ProtOn,
    ProtOff,
    AutoBefore,
    ScheduleCombo,
    MaxPctUp,
    MaxPctDown,
    MaxPctBox,
    KeepUp,
    KeepDown,
    KeepBox,
    ConfigRow(usize),
    PinBtn,
    DeleteBtn,
    DeleteAllBtn,
    OkBtn,
    ApplyBtn,
    // Scan
    ScanClose,
    // Result
    ResultUndo,
    ResultClose,
    // Overlay modal (Progress / Message)
    OverlayCancel,
    OverlayOk,
}

#[derive(Debug, Clone)]
pub(crate) struct HitRegion {
    id: HitId,
    rect: Rect,
    cursor: CursorKind,
    tooltip: Option<String>,
}

pub(crate) enum WorkerEvent {
    Progress {
        phase: String,
        percent: f64,
        text: String,
    },
    Done {
        op: WorkerOp,
        result: Result<Map<String, Value>, ServiceError>,
    },
}

#[derive(Debug, Clone)]
pub(crate) enum WorkerOp {
    Restore(PointMeta),
    CancelPending,
    Create,
    Configure { close: bool },
    Pin,
    Delete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SbTarget {
    Wizard,
    Config,
    Scan(usize),
}

#[derive(Debug, Clone)]
pub(crate) enum OverlayModal {
    None,
    Progress {
        title: String,
        words: String,
        note: String,
        percent: Option<f64>,
        token: Option<String>,
        stopping: bool,
    },
    Message {
        title: String,
        body: String,
        detail: Option<String>,
        icon: RestoreIcon,
        is_error: bool,
    },
}

/// Complete mutable UI state for `nfua-restore-rs`.
pub struct AppState {
    pub ctx: Ctx,
    pub standalone: bool,
    pub gate: Option<&'static str>,
    pub helper: bool,
    pub view: ActiveView,
    pub return_view: Option<ActiveView>,

    // Data
    pub cfg: RestoreConfig,
    pub points: Vec<PointMeta>,
    pub pending: Option<Map<String, Value>>,
    pub last_result: Option<Map<String, Value>>,
    pub used_bytes: Option<u64>,
    pub disk_total: u64,
    pub disk_free: u64,
    pub disk_floor: u64,
    pub tz_name: String,

    // Wizard state
    pub undo_selected: bool,
    pub show_more: bool,
    pub wizard_selected: Option<usize>,
    pub wizard_scroll: usize,
    pub chosen: Option<PointMeta>,
    pub confirm_scan_counts: Option<(usize, usize, usize)>,
    pub pending_cancelled: bool,

    // Create state
    pub create_desc: String,
    pub create_cursor: usize,
    pub create_select_all: bool,
    pub create_focused: bool,
    pub creating_token: Option<String>,

    // Configure state
    pub cfg_enabled: bool,
    pub cfg_auto_before: bool,
    pub cfg_schedule_idx: usize,
    pub cfg_max_pct: i64,
    pub cfg_keep: i64,
    pub cfg_selected: HashSet<usize>,
    pub cfg_anchor: Option<usize>,
    pub cfg_scroll: usize,
    pub cfg_focus_spin: Option<u8>, // 0 = max_pct, 1 = keep

    // Scan state
    pub scan_report: Option<ScanReport>,
    pub scan_scroll: [usize; 3],
    /// Body rectangles of the three scan tables from the last render (wheel targets).
    pub scan_tables: Vec<(usize, Rect)>,
    /// Rows the wizard list showed at the last render (keyboard scroll-into-view).
    pub wizard_vis_rows: usize,
    /// Physical height the current page needs to show everything without overlap
    /// (0 = no requirement); the event loop grows the window to it.
    pub content_min_h: i32,

    // Interaction state
    pub(crate) hits: Vec<HitRegion>,
    pub(crate) hovered: Option<HitId>,
    pub(crate) pressed: Option<HitId>,
    pub(crate) sbs: Vec<(SbTarget, VScrollbar)>,
    pub(crate) sb_drag: Option<(SbTarget, i32)>,
    pub(crate) sb_hover: Option<SbTarget>,
    pub pointer_x: i32,
    pub pointer_y: i32,
    pub last_click_row: Option<(usize, Instant)>,
    pub(crate) overlay: OverlayModal,
    pub(crate) worker_rx: Option<Receiver<WorkerEvent>>,
    pub worker_busy: bool,
    /// AltGr modifier mask of the live server (for `ґ` on AltGr+г).
    pub level3_mask: u16,
    pub quit: bool,
    pub force_light: Option<bool>,
}

impl AppState {
    pub fn new(
        ctx: Ctx,
        initial_view: ActiveView,
        standalone: bool,
        force_light: Option<bool>,
    ) -> Self {
        let mut st = Self {
            ctx,
            standalone,
            gate: names::gate_refusal(),
            helper: !standalone && dbus_client::installed(None),
            view: initial_view,
            return_view: None,
            cfg: RestoreConfig::default(),
            points: Vec::new(),
            pending: None,
            last_result: None,
            used_bytes: None,
            disk_total: 0,
            disk_free: 0,
            disk_floor: 0,
            tz_name: names::local_tz_name(),
            undo_selected: false,
            show_more: false,
            wizard_selected: None,
            wizard_scroll: 0,
            chosen: None,
            confirm_scan_counts: None,
            pending_cancelled: false,
            create_desc: String::new(),
            create_cursor: 0,
            create_select_all: false,
            create_focused: true,
            creating_token: None,
            cfg_enabled: false,
            cfg_auto_before: true,
            cfg_schedule_idx: 0,
            cfg_max_pct: 10,
            cfg_keep: 10,
            cfg_selected: HashSet::new(),
            cfg_anchor: None,
            cfg_scroll: 0,
            cfg_focus_spin: None,
            scan_report: None,
            scan_scroll: [0, 0, 0],
            scan_tables: Vec::new(),
            wizard_vis_rows: 1,
            content_min_h: 0,
            hits: Vec::new(),
            hovered: None,
            pressed: None,
            sbs: Vec::new(),
            sb_drag: None,
            sb_hover: None,
            pointer_x: 0,
            pointer_y: 0,
            last_click_row: None,
            overlay: OverlayModal::None,
            worker_rx: None,
            worker_busy: false,
            level3_mask: nfua_common_rs::xkb::DEFAULT_LEVEL3_MASK,
            quit: false,
            force_light,
        };
        st.reload_data();
        st
    }

    pub fn reload_data(&mut self) {
        self.cfg = config::load(&self.ctx.root);
        self.points = data::points_newest_first(&self.ctx);
        self.pending = data::boot_pending(&self.ctx);
        self.last_result = data::boot_last_result(&self.ctx);
        let (total, free) = self.ctx.disk();
        self.disk_total = total;
        self.disk_free = free;
        self.disk_floor = data::floor_bytes(&self.cfg, total);
        let usage_path = self.ctx.p(names::STATE_DIR).join("usage.json");
        self.used_bytes = fs::read_to_string(usage_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v.get("bytes").and_then(Value::as_u64));

        if self.standalone && self.points.is_empty() {
            self.cfg.enabled = true;
            self.points = data::standalone_demo_points();
            self.used_bytes = Some(307_200);
            if self.disk_total == 0 {
                self.disk_total = 31 * names::GB + 300 * 1024 * 1024;
                self.disk_free = self.disk_total;
                self.disk_floor = 15 * names::GB;
            }
        }

        if self.standalone && self.view == ActiveView::Result && self.last_result.is_none() {
            if let Some(first) = self.points.last() {
                let mut m = Map::new();
                m.insert("id".into(), json!(first.id));
                m.insert("ok".into(), json!(true));
                m.insert("changed".into(), json!(true));
                m.insert("undo_id".into(), json!(self.points[0].id));
                m.insert("message".into(), json!("Restored."));
                self.last_result = Some(m);
            }
        }

        self.undo_selected = self.undo_point().is_some();
        self.sync_configure_fields_from_cfg();
        if !self.points.is_empty() && self.wizard_selected.is_none() {
            self.wizard_selected = Some(0);
        }
        if self.wizard_selected.is_some_and(|i| i >= self.wizard_visible_points().len()) {
            self.wizard_selected = if self.wizard_visible_points().is_empty() {
                None
            } else {
                Some(0)
            };
        }
        self.cfg_selected.retain(|&i| i < self.points.len());
    }

    fn sync_configure_fields_from_cfg(&mut self) {
        self.cfg_enabled = self.cfg.enabled;
        self.cfg_auto_before = self.cfg.auto_before_changes;
        self.cfg_schedule_idx = SCHEDULE_KEYS
            .iter()
            .position(|&k| k == self.cfg.schedule.as_str())
            .unwrap_or(0);
        self.cfg_max_pct = self.cfg.max_percent.clamp(0, 90);
        self.cfg_keep = self.cfg.keep_count.clamp(1, 100);
    }

    pub fn undo_point(&self) -> Option<PointMeta> {
        let r = self.last_result.as_ref()?;
        if !r.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            return None;
        }
        let uid = r.get("undo_id")?.as_str()?;
        self.points.iter().find(|p| p.id == uid).cloned()
    }

    pub fn wizard_visible_points(&self) -> &[PointMeta] {
        if self.show_more || self.points.len() <= SHORT_LIST {
            &self.points
        } else {
            &self.points[..SHORT_LIST]
        }
    }

    pub fn selected_wizard_point(&self) -> Option<PointMeta> {
        let idx = self.wizard_selected?;
        self.wizard_visible_points().get(idx).cloned()
    }

    pub fn mutation_refusal(&self) -> Option<&'static str> {
        if let Some(why) = self.gate {
            return Some(why);
        }
        if !self.helper && !self.standalone {
            return Some(dbus_client::words_not_installed());
        }
        None
    }

    pub fn configure_changes(&self) -> Map<String, Value> {
        let mut out = Map::new();
        if self.cfg_enabled != self.cfg.enabled {
            out.insert("enabled".into(), json!(self.cfg_enabled));
        }
        if self.cfg_auto_before != self.cfg.auto_before_changes {
            out.insert("auto_before_changes".into(), json!(self.cfg_auto_before));
        }
        let sched = SCHEDULE_KEYS
            .get(self.cfg_schedule_idx)
            .copied()
            .unwrap_or("none");
        if sched != self.cfg.schedule.as_str() {
            out.insert("schedule".into(), json!(sched));
        }
        if self.cfg_max_pct != self.cfg.max_percent {
            out.insert("max_percent".into(), json!(self.cfg_max_pct));
        }
        if self.cfg_keep != self.cfg.keep_count {
            out.insert("keep_count".into(), json!(self.cfg_keep));
        }
        out
    }

    pub fn go_wizard_next(&mut self) {
        match self.view {
            ActiveView::WizardWelcome => {
                if self.undo_selected {
                    if let Some(u) = self.undo_point() {
                        self.prepare_confirm(u);
                        self.view = ActiveView::WizardConfirm;
                        return;
                    }
                }
                if !self.points.is_empty() {
                    if self.wizard_selected.is_none() {
                        self.wizard_selected = Some(0);
                    }
                    self.view = ActiveView::WizardList;
                }
            }
            ActiveView::WizardList => {
                if let Some(p) = self.selected_wizard_point() {
                    self.prepare_confirm(p);
                    self.view = ActiveView::WizardConfirm;
                }
            }
            _ => {}
        }
    }

    pub fn go_wizard_back(&mut self) {
        match self.view {
            ActiveView::WizardConfirm => {
                let is_undo = self.undo_selected
                    && self
                        .undo_point()
                        .zip(self.chosen.as_ref())
                        .is_some_and(|(u, c)| u.id == c.id);
                self.view = if is_undo {
                    ActiveView::WizardWelcome
                } else {
                    ActiveView::WizardList
                };
            }
            ActiveView::WizardList => {
                self.view = ActiveView::WizardWelcome;
            }
            _ => {}
        }
    }

    pub fn prepare_confirm(&mut self, point: PointMeta) {
        let rep = self.compute_scan(&point);
        self.confirm_scan_counts = rep.ok().map(|r| r.counts());
        self.chosen = Some(point);
    }

    pub fn compute_scan(&self, point: &PointMeta) -> Result<ScanReport, data::Failure> {
        match data::scan(&self.ctx, &point.id) {
            Ok(r) => Ok(r),
            Err(_) if self.standalone => Ok(data::standalone_demo_scan(point)),
            Err(e) => Err(e),
        }
    }

    pub fn open_scan_for_current(&mut self) {
        let target = match self.view {
            ActiveView::WizardList => self.selected_wizard_point(),
            ActiveView::WizardConfirm => self.chosen.clone(),
            ActiveView::Configure => self
                .cfg_selected
                .iter()
                .min()
                .and_then(|&i| self.points.get(i).cloned()),
            _ => None,
        };
        let Some(p) = target else { return };
        match self.compute_scan(&p) {
            Ok(rep) => {
                self.return_view = Some(self.view);
                self.scan_report = Some(rep);
                self.scan_scroll = [0, 0, 0];
                self.view = ActiveView::Scan;
            }
            Err(e) => {
                self.overlay = OverlayModal::Message {
                    title: names::WIZARD.into(),
                    body: e.message,
                    detail: None,
                    icon: RestoreIcon::ErrorCircle,
                    is_error: true,
                };
            }
        }
    }

    /// Scroll the wizard list so the selected row is inside the visible rows.
    pub fn ensure_wizard_selection_visible(&mut self) {
        let Some(sel) = self.wizard_selected else { return };
        let vis = self.wizard_vis_rows.max(1);
        if sel < self.wizard_scroll {
            self.wizard_scroll = sel;
        } else if sel >= self.wizard_scroll + vis {
            self.wizard_scroll = sel + 1 - vis;
        }
    }

    /// Wheel over one of the scan tables: scroll that table by one row, within its range.
    pub fn scan_wheel(&mut self, px: i32, py: i32, dir: i32) -> bool {
        let Some(&(si, _)) = self.scan_tables.iter().find(|(_, r)| r.contains(px, py)) else {
            return false;
        };
        let max = self
            .sbs
            .iter()
            .find(|(t, _)| *t == SbTarget::Scan(si))
            .map(|(_, sb)| sb.max_scroll.max(0) as usize)
            .unwrap_or(0);
        let cur = self.scan_scroll[si].min(max);
        let next = if dir > 0 { cur.saturating_sub(1) } else { (cur + 1).min(max) };
        let changed = next != self.scan_scroll[si];
        self.scan_scroll[si] = next;
        changed
    }

    pub fn is_overlay_active(&self) -> bool {
        !matches!(self.overlay, OverlayModal::None)
    }

    fn spawn_worker<F>(&mut self, op: WorkerOp, f: F)
    where
        F: FnOnce(mpsc::Sender<WorkerEvent>) -> Result<Map<String, Value>, ServiceError>
            + Send
            + 'static,
    {
        let (tx, rx) = mpsc::channel();
        self.worker_rx = Some(rx);
        self.worker_busy = true;
        thread::spawn(move || {
            let tx_done = tx.clone();
            let result = f(tx);
            let _ = tx_done.send(WorkerEvent::Done { op, result });
        });
    }

    pub(crate) fn poll_worker(&mut self) -> Option<(WorkerOp, Result<Map<String, Value>, ServiceError>)> {
        let mut finished = None;
        if let Some(ref rx) = self.worker_rx {
            while let Ok(ev) = rx.try_recv() {
                match ev {
                    WorkerEvent::Progress {
                        phase,
                        percent,
                        text,
                    } => {
                        if let OverlayModal::Progress {
                            note: ref mut note_slot,
                            percent: ref mut pc_slot,
                            ..
                        } = self.overlay
                        {
                            if phase == "copy" || phase == "restore" {
                                *pc_slot = Some(percent.clamp(0.0, 100.0));
                                *note_slot = format!("Copying the system files: {} %", percent as i32);
                            } else if phase == "measure" {
                                *note_slot = "Measuring the space used".into();
                            } else if !text.is_empty() {
                                *note_slot = text;
                            }
                        }
                    }
                    WorkerEvent::Done { op, result } => {
                        finished = Some((op, result));
                    }
                }
            }
        }
        if finished.is_some() {
            self.worker_rx = None;
            self.worker_busy = false;
        }
        finished
    }
}

// ---------------------------------------------------------------------------
// Rendering Engine (1:1 Pixel Parity with Python PyQt6 Reference)
// ---------------------------------------------------------------------------

pub fn render_app(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
    caret_visible: bool,
) {
    state.hits.clear();
    state.sbs.clear();
    state.scan_tables.clear();
    state.content_min_h = 0;
    surf.clear(pal.dialog);

    match state.view {
        ActiveView::WizardWelcome | ActiveView::WizardList | ActiveView::WizardConfirm => {
            render_wizard(surf, text, icons, state, pal, scale);
        }
        ActiveView::Create => {
            render_create(surf, text, icons, state, pal, scale, caret_visible);
        }
        ActiveView::Configure => {
            render_configure(surf, text, icons, state, pal, scale);
        }
        ActiveView::Scan => {
            render_scan(surf, text, icons, state, pal, scale);
        }
        ActiveView::Result => {
            render_result(surf, text, icons, state, pal, scale);
        }
    }

    // Hover tooltip for disabled/gated controls
    if !state.is_overlay_active() {
        if let Some(hid) = state.hovered {
            if let Some(tip) = state
                .hits
                .iter()
                .find(|h| h.id == hid)
                .and_then(|h| h.tooltip.as_deref())
            {
                if !tip.is_empty() {
                    widgets::draw_tooltip(
                        surf,
                        text,
                        pal,
                        state.pointer_x,
                        state.pointer_y,
                        tip,
                        scale,
                    );
                }
            }
        }
    }

    // In-window modal overlay (Progress / Message)
    if state.is_overlay_active() {
        render_overlay_modal(surf, text, icons, state, pal, scale);
    }
}

fn push_btn(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    state: &mut AppState,
    pal: &Palette,
    id: HitId,
    rect: Rect,
    label: &str,
    enabled: bool,
    default: bool,
    icon: Option<RestoreIcon>,
    tooltip: Option<String>,
    scale: f32,
) {
    let hovered = state.hovered == Some(id) && !state.is_overlay_active();
    let pressed = state.pressed == Some(id) && !state.is_overlay_active();
    widgets::draw_button(
        surf,
        text,
        icons,
        pal,
        rect,
        label,
        ButtonStyle {
            enabled,
            default,
            hovered,
            pressed,
            focused: false,
            icon,
        },
        scale,
    );
    state.hits.push(HitRegion {
        id,
        rect,
        cursor: if enabled {
            CursorKind::Pointer
        } else {
            CursorKind::Arrow
        },
        tooltip,
    });
}

fn render_wizard(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let m_outer = widgets::spx(11, scale);
    let m_page = widgets::spx(20, scale);
    let strip_h = widgets::spx(42, scale);
    let div_y = h - strip_h;

    match state.view {
        ActiveView::WizardWelcome => {
            let icon_sz = widgets::spx(48, scale);
            let icon_x = widgets::spx(22, scale);
            let icon_y = widgets::spx(22, scale);
            icons::draw_icon(
                surf,
                icons,
                RestoreIcon::History,
                Some("restore.app"),
                icon_x,
                icon_y,
                icon_sz,
                pal.accent,
            );

            let col_x = icon_x + icon_sz + widgets::spx(10, scale);
            let col_w = (w - col_x - m_page).max(widgets::spx(200, scale));
            let mut cy = widgets::spx(20, scale);

            cy = widgets::draw_wrapped(
                surf,
                text,
                col_x,
                cy,
                col_w,
                "Restore system files and settings",
                HEADING_LPX,
                scale,
                FontRole::UiRegular,
                pal.accent,
            );
            cy += widgets::spx(6, scale);
            cy = widgets::draw_wrapped(
                surf,
                text,
                col_x,
                cy,
                col_w,
                "System Restore can help fix problems that might be making your computer run slowly or stop responding.\n\nSystem Restore does not change your documents, pictures or other personal files. Programs and drivers installed after the restore point you pick might be removed.",
                UI_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );

            if let Some(undo) = state.undo_point() {
                cy += widgets::spx(12, scale);
                let r1 = widgets::draw_radio(
                    surf,
                    text,
                    pal,
                    col_x,
                    cy,
                    "Undo the last restore",
                    state.undo_selected,
                    true,
                    state.hovered == Some(HitId::RadioUndo),
                    scale,
                );
                state.hits.push(HitRegion {
                    id: HitId::RadioUndo,
                    rect: r1,
                    cursor: CursorKind::Pointer,
                    tooltip: None,
                });
                cy += r1.h + widgets::spx(4, scale);
                let desc = format!(
                    "    Goes back to how the system was before the restore of {}.",
                    undo.when_ui()
                );
                cy = widgets::draw_wrapped(
                    surf,
                    text,
                    col_x,
                    cy,
                    col_w,
                    &desc,
                    UI_LPX,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                cy += widgets::spx(4, scale);
                let r2 = widgets::draw_radio(
                    surf,
                    text,
                    pal,
                    col_x,
                    cy,
                    "Choose a restore point",
                    !state.undo_selected,
                    true,
                    state.hovered == Some(HitId::RadioChoose),
                    scale,
                );
                state.hits.push(HitRegion {
                    id: HitId::RadioChoose,
                    rect: r2,
                    cursor: CursorKind::Pointer,
                    tooltip: None,
                });
                cy += r2.h;
            }

            if let Some(pend) = state.pending.clone() {
                let pid = pend.get("id").and_then(Value::as_str).unwrap_or("");
                let matched = state.points.iter().find(|p| p.id == pid);
                let when_s = matched
                    .map(PointMeta::when_ui)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| pid.to_string());
                let desc_s = matched.map(|p| p.description.as_str()).unwrap_or("");
                cy += widgets::spx(12, scale);
                let msg = format!(
                    "A restore to {when_s} ({desc_s}) is scheduled for the next start."
                );
                cy = widgets::draw_wrapped(
                    surf,
                    text,
                    col_x,
                    cy,
                    col_w,
                    &msg,
                    UI_LPX,
                    scale,
                    FontRole::UiRegular,
                    pal.warn_text,
                );
                cy += widgets::spx(6, scale);
                let bw = widgets::spx(195, scale);
                let bh = widgets::spx(24, scale);
                let enabled = !state.pending_cancelled && state.gate.is_none();
                push_btn(
                    surf,
                    text,
                    icons,
                    state,
                    pal,
                    HitId::CancelPending,
                    Rect::new(col_x, cy, bw, bh),
                    "Cancel the scheduled restore",
                    enabled,
                    false,
                    None,
                    state.gate.map(ToString::to_string),
                    scale,
                );
                cy += bh;
            }

            if state.points.is_empty() {
                cy += widgets::spx(12, scale);
                cy = widgets::draw_wrapped(
                    surf,
                    text,
                    col_x,
                    cy,
                    col_w,
                    "No restore points have been made on the system disk. Turn on system protection with the button below, then create a point (System Properties > System Protection > Create, or Create a restore point in Search).",
                    UI_LPX,
                    scale,
                    FontRole::UiRegular,
                    pal.warn_text,
                );
                cy += widgets::spx(6, scale);
                let bw = widgets::spx(198, scale);
                let bh = widgets::spx(24, scale);
                push_btn(
                    surf,
                    text,
                    icons,
                    state,
                    pal,
                    HitId::OpenConfigure,
                    Rect::new(col_x, cy, bw, bh),
                    "Configure system protection...",
                    true,
                    false,
                    None,
                    None,
                    scale,
                );
            }
        }
        ActiveView::WizardList => {
            let mut cy = widgets::spx(19, scale);
            let content_w = w - m_page * 2;
            cy = widgets::draw_wrapped(
                surf,
                text,
                m_page,
                cy,
                content_w,
                "Restore your computer to the state it was in before the selected event",
                HEADING_LPX,
                scale,
                FontRole::UiRegular,
                pal.accent,
            );
            cy += widgets::spx(4, scale);
            let tz_line = format!("Time zone: {}", state.tz_name);
            cy = widgets::draw_wrapped(
                surf,
                text,
                m_page,
                cy,
                content_w,
                &tz_line,
                UI_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            cy += widgets::spx(6, scale);

            let action_h = widgets::spx(26, scale);
            let action_y = div_y - widgets::spx(14, scale) - action_h;
            let table_h = (action_y - cy - widgets::spx(8, scale)).max(widgets::spx(100, scale));
            let table_rect = Rect::new(m_page, cy, content_w, table_h);
            render_wizard_table(surf, text, icons, state, pal, table_rect, scale);

            // Bottom action row: Show more checkbox + Scan button
            if state.points.len() > SHORT_LIST {
                let cb_y = action_y + widgets::spx(4, scale);
                let cb_rect = widgets::draw_checkbox(
                    surf,
                    text,
                    pal,
                    m_page,
                    cb_y,
                    "Show more restore points",
                    state.show_more,
                    true,
                    state.hovered == Some(HitId::ShowMore),
                    scale,
                );
                state.hits.push(HitRegion {
                    id: HitId::ShowMore,
                    rect: cb_rect,
                    cursor: CursorKind::Pointer,
                    tooltip: None,
                });
            }

            let scan_w = widgets::spx(178, scale);
            let scan_h = widgets::spx(24, scale);
            let scan_rect = Rect::new(w - m_page - scan_w, action_y, scan_w, scan_h);
            let has_sel = state.selected_wizard_point().is_some();
            push_btn(
                surf,
                text,
                icons,
                state,
                pal,
                HitId::ScanBtn,
                scan_rect,
                "Scan for affected programs",
                has_sel,
                false,
                None,
                None,
                scale,
            );
        }
        ActiveView::WizardConfirm => {
            let mut cy = widgets::spx(19, scale);
            let content_w = w - m_page * 2;
            cy = widgets::draw_wrapped(
                surf,
                text,
                m_page,
                cy,
                content_w,
                "Confirm your restore point",
                HEADING_LPX,
                scale,
                FontRole::UiRegular,
                pal.accent,
            );
            cy += widgets::spx(6, scale);
            cy = widgets::draw_wrapped(
                surf,
                text,
                m_page,
                cy,
                content_w,
                "Your computer will be restored to the state it was in before the event in the Description field below.",
                UI_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            cy += widgets::spx(6, scale);

            let (when_s, desc_s, type_s) = if let Some(ref m) = state.chosen {
                (m.when_ui(), m.description.as_str(), m.r#type.as_str())
            } else {
                (String::new(), "", "")
            };
            let summary = format!(
                "Time:  {when_s}\nDescription:  {desc_s} ({type_s})\nDrive:  the system disk (personal folders, other drives and the EFI system partition are not changed)"
            );
            cy = widgets::draw_wrapped(
                surf,
                text,
                m_page,
                cy,
                content_w,
                &summary,
                UI_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            cy += widgets::spx(8, scale);

            let scan_w = widgets::spx(178, scale);
            let scan_h = widgets::spx(24, scale);
            push_btn(
                surf,
                text,
                icons,
                state,
                pal,
                HitId::ScanBtn,
                Rect::new(m_page, cy, scan_w, scan_h),
                "Scan for affected programs",
                state.chosen.is_some(),
                false,
                None,
                None,
                scale,
            );
            cy += scan_h + widgets::spx(10, scale);

            let pk_prefix = if let Some((rem, add, chg)) = state.confirm_scan_counts {
                format!("{rem} program(s) and driver(s) removed, {add} put back, {chg} changed to an earlier version. ")
            } else {
                String::new()
            };
            let warn_msg = format!(
                "{pk_prefix}The computer restarts, restores the system files while it starts, and restarts once more. Save your files and close your programs before you continue. A restore point of the current system is made first, so you can undo this restore."
            );

            let pad = widgets::spx(12, scale);
            let ic_sz = widgets::spx(32, scale);
            let text_x = m_page + pad + ic_sz + widgets::spx(10, scale);
            let text_w = (m_page + content_w - pad - text_x).max(widgets::spx(120, scale));
            let text_h = widgets::measure_wrapped_height(
                text,
                text_w,
                &warn_msg,
                UI_LPX,
                scale,
                FontRole::UiRegular,
            );
            let box_h = (text_h + pad * 2).max(ic_sz + pad * 2);
            let box_rect = Rect::new(m_page, cy, content_w, box_h);
            surf.stroke_rect(
                box_rect.x,
                box_rect.y,
                box_rect.w,
                box_rect.h,
                widgets::spx_min1(1, scale),
                pal.critical,
            );
            icons::draw_icon(
                surf,
                icons,
                RestoreIcon::WarningTriangle,
                None,
                box_rect.x + pad,
                box_rect.y + pad,
                ic_sz,
                pal.critical,
            );
            widgets::draw_wrapped(
                surf,
                text,
                text_x,
                box_rect.y + pad,
                text_w,
                &warn_msg,
                UI_LPX,
                scale,
                FontRole::UiRegular,
                pal.warn_text,
            );
        }
        _ => {}
    }

    // Bottom horizontal divider line
    surf.fill_rect(
        m_outer,
        div_y,
        w - m_outer * 2,
        widgets::spx_min1(1, scale),
        pal.divider,
    );

    // Bottom button strip: < Back | Next > (or [shield] Finish) | Cancel
    let btn_h = widgets::spx(24, scale);
    let btn_w = widgets::spx(85, scale);
    let gap = widgets::spx(7, scale);
    let by = div_y + (strip_h - btn_h) / 2;

    let cancel_rect = Rect::new(w - m_outer - btn_w, by, btn_w, btn_h);
    let mid_rect = Rect::new(cancel_rect.x - gap - btn_w, by, btn_w, btn_h);
    let back_rect = Rect::new(mid_rect.x - gap - btn_w, by, btn_w, btn_h);

    let back_en = state.view != ActiveView::WizardWelcome;
    push_btn(
        surf,
        text,
        icons,
        state,
        pal,
        HitId::Back,
        back_rect,
        "< Back",
        back_en,
        false,
        None,
        None,
        scale,
    );

    if state.view == ActiveView::WizardConfirm {
        let why = state.mutation_refusal();
        let finish_en = why.is_none() && state.chosen.is_some() && !state.worker_busy;
        push_btn(
            surf,
            text,
            icons,
            state,
            pal,
            HitId::Finish,
            mid_rect,
            "Finish",
            finish_en,
            true,
            Some(RestoreIcon::Shield),
            why.map(ToString::to_string),
            scale,
        );
    } else {
        let next_en = match state.view {
            ActiveView::WizardWelcome => !state.points.is_empty() || state.undo_point().is_some(),
            ActiveView::WizardList => state.selected_wizard_point().is_some(),
            _ => false,
        };
        push_btn(
            surf,
            text,
            icons,
            state,
            pal,
            HitId::Next,
            mid_rect,
            "Next >",
            next_en,
            true,
            None,
            None,
            scale,
        );
    }

    push_btn(
        surf,
        text,
        icons,
        state,
        pal,
        HitId::Cancel,
        cancel_rect,
        "Cancel",
        true,
        false,
        None,
        None,
        scale,
    );
}

fn render_wizard_table(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    state: &mut AppState,
    pal: &Palette,
    rect: Rect,
    scale: f32,
) {
    let bdr = widgets::spx_min1(1, scale);
    surf.fill_rect(rect.x, rect.y, rect.w, rect.h, pal.list);
    surf.stroke_rect(rect.x, rect.y, rect.w, rect.h, bdr, pal.list_border);

    let inner_x = rect.x + bdr;
    let inner_y = rect.y + bdr;
    let inner_w = (rect.w - bdr * 2).max(1);
    let inner_h = (rect.h - bdr * 2).max(1);

    let hdr_h = widgets::spx(21, scale);
    let row_h = widgets::spx(21, scale);
    let body_h = (inner_h - hdr_h).max(0);
    let vis_rows = (body_h / row_h).max(1) as usize;

    let pts_len = state.wizard_visible_points().len();
    let needs_sb = pts_len > vis_rows;
    let sb_w = if needs_sb { widgets::spx(14, scale) } else { 0 };
    let content_w = (inner_w - sb_w).max(1);

    // Column widths matching Qt QTreeWidget (`resizeColumnToContents(0)`, stretch 1 & 2)
    let sample_date_w = text
        .layout_line("09/22/2026 00:13", UI_LPX, scale, FontRole::UiRegular)
        .width_phys;
    let c0_w = (sample_date_w + widgets::spx(30, scale))
        .max(widgets::spx(138, scale))
        .min(content_w / 2);
    let rem = (content_w - c0_w).max(20);
    let c1_w = (rem * 54) / 100;
    let c2_w = rem - c1_w;

    // Header bar
    widgets::fill_vgrad(
        surf,
        Rect::new(inner_x, inner_y, inner_w, hdr_h),
        pal.header_top,
        pal.header_bot,
    );
    surf.fill_rect(inner_x, inner_y + hdr_h - bdr, inner_w, bdr, pal.header_div);

    let hdr_sample = text.layout_line("Ag", UI_LPX, scale, FontRole::UiRegular);
    let hdr_base = inner_y + (hdr_h + hdr_sample.ascent_phys - hdr_sample.descent_phys) / 2;
    let pad = widgets::spx(5, scale);
    let cols = [
        (inner_x, c0_w, "Date and Time"),
        (inner_x + c0_w, c1_w, "Description"),
        (inner_x + c0_w + c1_w, c2_w, "Type"),
    ];
    for (ci, &(cx, cw, label)) in cols.iter().enumerate() {
        if ci > 0 {
            surf.fill_rect(cx, inner_y + bdr, bdr, hdr_h - bdr * 2, pal.header_div);
        }
        surf.draw_text(
            text,
            cx + pad,
            hdr_base,
            cx + cw - pad,
            label,
            UI_LPX,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
    }

    state.wizard_vis_rows = vis_rows;
    // Clamp scroll
    let max_scroll = pts_len.saturating_sub(vis_rows);
    if state.wizard_scroll > max_scroll {
        state.wizard_scroll = max_scroll;
    }
    let scroll = state.wizard_scroll;

    // Rows
    let ic_sz = widgets::spx(16, scale);
    let pts_snapshot: Vec<PointMeta> = state
        .wizard_visible_points()
        .iter()
        .skip(scroll)
        .take(vis_rows)
        .cloned()
        .collect();

    for (vi, m) in pts_snapshot.iter().enumerate() {
        let idx = scroll + vi;
        let ry = inner_y + hdr_h + (vi as i32) * row_h;
        if ry + row_h > inner_y + inner_h {
            break;
        }
        let row_rect = Rect::new(inner_x, ry, content_w, row_h);
        let is_sel = state.wizard_selected == Some(idx);
        let is_hov = state.hovered == Some(HitId::WizardRow(idx)) && !state.is_overlay_active();
        if is_sel {
            surf.fill_rect(row_rect.x, row_rect.y, row_rect.w, row_rect.h, pal.selected);
        } else if is_hov {
            surf.fill_rect(row_rect.x, row_rect.y, row_rect.w, row_rect.h, pal.hover_list);
        }

        let ic_x = inner_x + widgets::spx(4, scale);
        let ic_y = ry + (row_h - ic_sz) / 2;
        icons::draw_icon(surf, icons, RestoreIcon::History, None, ic_x, ic_y, ic_sz, pal.text);

        let base = ry + (row_h + hdr_sample.ascent_phys - hdr_sample.descent_phys) / 2;
        let when_s = m.when_ui();
        let when_elided = text.elide_right(
            &when_s,
            c0_w - ic_sz - widgets::spx(12, scale),
            UI_LPX,
            scale,
            FontRole::UiRegular,
        );
        surf.draw_text(
            text,
            ic_x + ic_sz + widgets::spx(5, scale),
            base,
            inner_x + c0_w - pad,
            &when_elided,
            UI_LPX,
            scale,
            FontRole::UiRegular,
            pal.text,
        );

        let desc_elided = text.elide_right(
            &m.description,
            c1_w - pad * 2,
            UI_LPX,
            scale,
            FontRole::UiRegular,
        );
        surf.draw_text(
            text,
            inner_x + c0_w + pad,
            base,
            inner_x + c0_w + c1_w - pad,
            &desc_elided,
            UI_LPX,
            scale,
            FontRole::UiRegular,
            pal.text,
        );

        let type_elided = text.elide_right(
            &m.r#type,
            c2_w - pad * 2,
            UI_LPX,
            scale,
            FontRole::UiRegular,
        );
        surf.draw_text(
            text,
            inner_x + c0_w + c1_w + pad,
            base,
            inner_x + content_w - pad,
            &type_elided,
            UI_LPX,
            scale,
            FontRole::UiRegular,
            pal.text,
        );

        state.hits.push(HitRegion {
            id: HitId::WizardRow(idx),
            rect: row_rect,
            cursor: CursorKind::Pointer,
            tooltip: None,
        });
    }

    // Vertical scrollbar
    if needs_sb {
        let track_x = inner_x + content_w;
        let track_y = inner_y + hdr_h;
        let min_hit_w = (14.0 * scale).round() as i32;
        if let Some(sb) = VScrollbar::from_counts(
            track_x,
            track_y,
            sb_w,
            body_h,
            vis_rows as i32,
            pts_len as i32,
            scroll as i32,
            widgets::spx(20, scale),
            min_hit_w,
        ) {
            surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
            let pad_sb = widgets::spx_min1(2, scale);
            let thumb_col = if matches!(state.sb_drag, Some((SbTarget::Wizard, _))) {
                pal.scroll_handle_active
            } else if state.sb_hover == Some(SbTarget::Wizard) {
                pal.scroll_handle_hover
            } else {
                pal.scroll_handle
            };
            surf.fill_rect(
                sb.track_x + pad_sb,
                sb.thumb_y,
                (sb.track_w - pad_sb * 2).max(2),
                sb.thumb_h,
                thumb_col,
            );
            state.sbs.push((SbTarget::Wizard, sb));
        }
    }
}

fn render_create(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
    caret_visible: bool,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let m = widgets::spx(11, scale);
    let content_w = w - m * 2;
    let mut cy = widgets::spx(12, scale);

    cy = widgets::draw_wrapped(
        surf,
        text,
        m,
        cy,
        content_w,
        "Create a restore point",
        HEADING_LPX,
        scale,
        FontRole::UiRegular,
        pal.accent,
    );
    cy += widgets::spx(6, scale);
    cy = widgets::draw_wrapped(
        surf,
        text,
        m,
        cy,
        content_w,
        "Type a description to help you find the restore point. The current date and time are added to it automatically.",
        UI_LPX,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    cy += widgets::spx(8, scale);

    let edit_h = widgets::spx(24, scale);
    let edit_rect = Rect::new(m, cy, content_w, edit_h);
    widgets::draw_line_edit(
        surf,
        text,
        pal,
        edit_rect,
        &state.create_desc,
        state.create_cursor,
        state.create_select_all,
        state.create_focused && !state.is_overlay_active(),
        state.hovered == Some(HitId::DescEdit),
        caret_visible,
        scale,
    );
    state.hits.push(HitRegion {
        id: HitId::DescEdit,
        rect: edit_rect,
        cursor: CursorKind::Text,
        tooltip: None,
    });
    cy += edit_h + widgets::spx(6, scale);

    let base_why = state.mutation_refusal();
    let off = !state.cfg.enabled;
    let show_cfg = off && base_why.is_none();
    let why = base_why.or(if off {
        Some(dbus_client::words_protection_off())
    } else {
        None
    });

    let mut text_end = cy;
    if let Some(w_str) = why {
        text_end = widgets::draw_wrapped(
            surf,
            text,
            m,
            cy,
            content_w,
            w_str,
            UI_LPX,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    }

    let btn_h = widgets::spx(24, scale);
    let btn_w = widgets::spx(92, scale);
    let gap = widgets::spx(7, scale);
    let by = h - m - btn_h;
    // The reason text must end above the button row (it ran under Create / Cancel).
    state.content_min_h = text_end + widgets::spx(8, scale) + btn_h + m;

    if show_cfg {
        push_btn(
            surf,
            text,
            icons,
            state,
            pal,
            HitId::CreateConfigureBtn,
            Rect::new(m, by, widgets::spx(98, scale), btn_h),
            "Configure...",
            true,
            false,
            None,
            None,
            scale,
        );
    }

    let cancel_rect = Rect::new(w - m - btn_w, by, btn_w, btn_h);
    let create_rect = Rect::new(cancel_rect.x - gap - btn_w, by, btn_w, btn_h);
    let create_en = why.is_none()
        && !state.create_desc.trim().is_empty()
        && state.creating_token.is_none()
        && !state.worker_busy;

    push_btn(
        surf,
        text,
        icons,
        state,
        pal,
        HitId::CreateBtn,
        create_rect,
        "Create",
        create_en,
        true,
        Some(RestoreIcon::Shield),
        why.map(ToString::to_string),
        scale,
    );
    push_btn(
        surf,
        text,
        icons,
        state,
        pal,
        HitId::Cancel,
        cancel_rect,
        "Cancel",
        true,
        false,
        None,
        None,
        scale,
    );
}

/// The dim note above Configure's OK / Cancel / Apply row ("" when there is none).
fn configure_note(state: &AppState) -> &'static str {
    if let Some(w_str) = state.mutation_refusal() {
        w_str
    } else if !state.cfg_enabled && !state.points.is_empty() {
        "Turning protection off keeps the existing points; delete them with Delete all."
    } else {
        ""
    }
}

fn render_configure(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let m = widgets::spx(11, scale);
    let content_w = w - m * 2;
    let pad = widgets::spx(12, scale);

    // GroupBox 1: Restore Settings
    let g1_y = m;
    let g1_h = widgets::spx(158, scale);
    let g1 = Rect::new(m, g1_y, content_w, g1_h);
    widgets::draw_groupbox(surf, text, pal, g1, "Restore Settings", scale);

    let mut cy = g1.y + widgets::spx(22, scale);
    let gx = g1.x + pad;
    let gw = g1.w - pad * 2;
    cy = widgets::draw_wrapped(
        surf,
        text,
        gx,
        cy,
        gw,
        "With system protection on, you can undo unwanted changes by going back to an earlier point in time.",
        UI_LPX,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    cy += widgets::spx(6, scale);

    let r_on = widgets::draw_radio(
        surf,
        text,
        pal,
        gx,
        cy,
        "Turn on system protection",
        state.cfg_enabled,
        true,
        state.hovered == Some(HitId::ProtOn),
        scale,
    );
    state.hits.push(HitRegion {
        id: HitId::ProtOn,
        rect: r_on,
        cursor: CursorKind::Pointer,
        tooltip: None,
    });
    cy += r_on.h + widgets::spx(4, scale);

    let r_off = widgets::draw_radio(
        surf,
        text,
        pal,
        gx,
        cy,
        "Disable system protection",
        !state.cfg_enabled,
        true,
        state.hovered == Some(HitId::ProtOff),
        scale,
    );
    state.hits.push(HitRegion {
        id: HitId::ProtOff,
        rect: r_off,
        cursor: CursorKind::Pointer,
        tooltip: None,
    });
    cy += r_off.h + widgets::spx(5, scale);

    let cb_before = widgets::draw_checkbox(
        surf,
        text,
        pal,
        gx,
        cy,
        "Make a restore point before installs, updates and driver changes",
        state.cfg_auto_before,
        true,
        state.hovered == Some(HitId::AutoBefore),
        scale,
    );
    state.hits.push(HitRegion {
        id: HitId::AutoBefore,
        rect: cb_before,
        cursor: CursorKind::Pointer,
        tooltip: None,
    });
    cy += cb_before.h + widgets::spx(6, scale);

    let sched_lbl = "Scheduled restore points:";
    let sl = text.layout_line(sched_lbl, UI_LPX, scale, FontRole::UiRegular);
    let combo_h = widgets::spx(22, scale);
    let base_s = cy + (combo_h + sl.ascent_phys - sl.descent_phys) / 2;
    surf.draw_text(
        text,
        gx,
        base_s,
        gx + sl.width_phys + widgets::spx(4, scale),
        sched_lbl,
        UI_LPX,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    let combo_rect = Rect::new(
        gx + sl.width_phys + widgets::spx(8, scale),
        cy,
        widgets::spx(96, scale),
        combo_h,
    );
    let sched_txt = SCHEDULE_LABELS
        .get(state.cfg_schedule_idx)
        .copied()
        .unwrap_or("None");
    widgets::draw_combobox(
        surf,
        text,
        pal,
        combo_rect,
        sched_txt,
        state.hovered == Some(HitId::ScheduleCombo),
        false,
        scale,
    );
    state.hits.push(HitRegion {
        id: HitId::ScheduleCombo,
        rect: combo_rect,
        cursor: CursorKind::Pointer,
        tooltip: None,
    });

    // GroupBox 2: Disk Space Usage
    let g2_y = g1.y + g1.h + widgets::spx(8, scale);
    let g2_h = widgets::spx(84, scale);
    let g2 = Rect::new(m, g2_y, content_w, g2_h);
    widgets::draw_groupbox(surf, text, pal, g2, "Disk Space Usage", scale);

    let mut cy2 = g2.y + widgets::spx(22, scale);
    let usage_str = format!(
        "Current usage: {} of {}.  Free: {}; {} always stays free.",
        names::fmt_size(state.used_bytes, "not measured yet"),
        names::fmt_size(Some(state.disk_total), "not measured yet"),
        names::fmt_size(Some(state.disk_free), "not measured yet"),
        names::fmt_size(Some(state.disk_floor), "not measured yet"),
    );
    cy2 = widgets::draw_wrapped(
        surf,
        text,
        gx,
        cy2,
        gw,
        &usage_str,
        UI_LPX,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    cy2 += widgets::spx(8, scale);

    let spin_h = widgets::spx(22, scale);
    let spin_w = widgets::spx(64, scale);
    let max_lbl = "Max usage (%):";
    let ml = text.layout_line(max_lbl, UI_LPX, scale, FontRole::UiRegular);
    let sbase = cy2 + (spin_h + ml.ascent_phys - ml.descent_phys) / 2;
    surf.draw_text(
        text,
        gx,
        sbase,
        gx + ml.width_phys + widgets::spx(4, scale),
        max_lbl,
        UI_LPX,
        scale,
        FontRole::UiRegular,
        pal.text,
    );

    let max_spin_rect = Rect::new(gx + ml.width_phys + widgets::spx(6, scale), cy2, spin_w, spin_h);
    let (up1, dn1) = widgets::draw_spinbox(
        surf,
        text,
        pal,
        max_spin_rect,
        state.cfg_max_pct,
        state.hovered == Some(HitId::MaxPctUp),
        state.hovered == Some(HitId::MaxPctDown),
        state.cfg_focus_spin == Some(0),
        scale,
    );
    state.hits.push(HitRegion {
        id: HitId::MaxPctUp,
        rect: up1,
        cursor: CursorKind::Pointer,
        tooltip: None,
    });
    state.hits.push(HitRegion {
        id: HitId::MaxPctDown,
        rect: dn1,
        cursor: CursorKind::Pointer,
        tooltip: None,
    });
    state.hits.push(HitRegion {
        id: HitId::MaxPctBox,
        rect: max_spin_rect,
        cursor: CursorKind::Text,
        tooltip: None,
    });

    let pct_words = if state.cfg_max_pct > 0 {
        let lim = ((state.disk_total as u128 * state.cfg_max_pct as u128) / 100) as u64;
        format!(" = {}", names::fmt_size(Some(lim), ""))
    } else {
        " no limit".into()
    };
    surf.draw_text(
        text,
        max_spin_rect.x + max_spin_rect.w + widgets::spx(4, scale),
        sbase,
        g2.x + g2.w - widgets::spx(195, scale),
        &pct_words,
        UI_LPX,
        scale,
        FontRole::UiRegular,
        pal.text,
    );

    // Right side: Keep at most: [10] points
    let pts_lbl = "points";
    let pl = text.layout_line(pts_lbl, UI_LPX, scale, FontRole::UiRegular);
    let keep_lbl = "Keep at most:";
    let kl = text.layout_line(keep_lbl, UI_LPX, scale, FontRole::UiRegular);
    let pts_x = g2.x + g2.w - pad - pl.width_phys;
    let keep_spin_rect = Rect::new(pts_x - widgets::spx(6, scale) - spin_w, cy2, spin_w, spin_h);
    let keep_lbl_x = keep_spin_rect.x - widgets::spx(6, scale) - kl.width_phys;

    surf.draw_text(
        text,
        keep_lbl_x,
        sbase,
        keep_spin_rect.x,
        keep_lbl,
        UI_LPX,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    let (up2, dn2) = widgets::draw_spinbox(
        surf,
        text,
        pal,
        keep_spin_rect,
        state.cfg_keep,
        state.hovered == Some(HitId::KeepUp),
        state.hovered == Some(HitId::KeepDown),
        state.cfg_focus_spin == Some(1),
        scale,
    );
    state.hits.push(HitRegion {
        id: HitId::KeepUp,
        rect: up2,
        cursor: CursorKind::Pointer,
        tooltip: None,
    });
    state.hits.push(HitRegion {
        id: HitId::KeepDown,
        rect: dn2,
        cursor: CursorKind::Pointer,
        tooltip: None,
    });
    state.hits.push(HitRegion {
        id: HitId::KeepBox,
        rect: keep_spin_rect,
        cursor: CursorKind::Text,
        tooltip: None,
    });
    surf.draw_text(
        text,
        pts_x,
        sbase,
        g2.x + g2.w - pad + widgets::spx(2, scale),
        pts_lbl,
        UI_LPX,
        scale,
        FontRole::UiRegular,
        pal.text,
    );

    // GroupBox 3: Restore points (4 columns)
    let btn_h = widgets::spx(24, scale);
    let bottom_strip_y = h - m - btn_h;
    let note_txt = configure_note(state);
    // Measured: the two-line automation / helper note ran under the OK button.
    let note_h = if note_txt.is_empty() {
        widgets::spx(20, scale)
    } else {
        widgets::measure_wrapped_height(text, content_w, note_txt, SMALL_LPX, scale, FontRole::UiRegular)
            .max(widgets::spx(20, scale))
    };
    let note_y = bottom_strip_y - widgets::spx(8, scale) - note_h;
    let g3_y = g2.y + g2.h + widgets::spx(8, scale);
    let g3_min_h = widgets::spx(160, scale);
    state.content_min_h = g3_y + g3_min_h + widgets::spx(4, scale) + (h - note_y);
    let g3_h = (note_y - g3_y - widgets::spx(4, scale)).max(g3_min_h);
    let g3 = Rect::new(m, g3_y, content_w, g3_h);
    widgets::draw_groupbox(surf, text, pal, g3, "Restore points", scale);

    let tb_x = g3.x + pad;
    let tb_y = g3.y + widgets::spx(22, scale);
    let tb_w = g3.w - pad * 2;
    let row_btn_y = g3.y + g3.h - pad - btn_h;
    let tb_h = (row_btn_y - tb_y - widgets::spx(8, scale)).max(widgets::spx(80, scale));
    render_configure_table(
        surf,
        text,
        icons,
        state,
        pal,
        Rect::new(tb_x, tb_y, tb_w, tb_h),
        scale,
    );

    // Pin / Delete / Delete all
    let why = state.mutation_refusal();
    let has_sel = !state.cfg_selected.is_empty();
    let all_pinned = has_sel
        && state
            .cfg_selected
            .iter()
            .all(|&i| state.points.get(i).is_some_and(|p| p.pinned));
    let pin_label = if all_pinned { "Unpin" } else { "Pin" };
    let small_bw = widgets::spx(86, scale);
    let gap = widgets::spx(7, scale);

    push_btn(
        surf,
        text,
        icons,
        state,
        pal,
        HitId::PinBtn,
        Rect::new(tb_x, row_btn_y, small_bw, btn_h),
        pin_label,
        why.is_none() && has_sel && !state.worker_busy,
        false,
        None,
        why.map(ToString::to_string),
        scale,
    );
    push_btn(
        surf,
        text,
        icons,
        state,
        pal,
        HitId::DeleteBtn,
        Rect::new(tb_x + small_bw + gap, row_btn_y, small_bw, btn_h),
        "Delete",
        why.is_none() && has_sel && !state.worker_busy,
        false,
        Some(RestoreIcon::Shield),
        why.map(ToString::to_string),
        scale,
    );
    push_btn(
        surf,
        text,
        icons,
        state,
        pal,
        HitId::DeleteAllBtn,
        Rect::new(tb_x + tb_w - small_bw, row_btn_y, small_bw, btn_h),
        "Delete all",
        why.is_none() && !state.points.is_empty() && !state.worker_busy,
        false,
        None,
        why.map(ToString::to_string),
        scale,
    );

    // Dim note line
    if !note_txt.is_empty() {
        widgets::draw_wrapped(
            surf,
            text,
            m,
            note_y,
            content_w,
            note_txt,
            SMALL_LPX,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    }

    // Bottom strip: OK (default), Cancel, Apply
    let apply_rect = Rect::new(w - m - small_bw, bottom_strip_y, small_bw, btn_h);
    let cancel_rect = Rect::new(apply_rect.x - gap - small_bw, bottom_strip_y, small_bw, btn_h);
    let ok_rect = Rect::new(cancel_rect.x - gap - small_bw, bottom_strip_y, small_bw, btn_h);

    push_btn(
        surf,
        text,
        icons,
        state,
        pal,
        HitId::OkBtn,
        ok_rect,
        "OK",
        true,
        true,
        None,
        why.map(ToString::to_string),
        scale,
    );
    push_btn(
        surf,
        text,
        icons,
        state,
        pal,
        HitId::Cancel,
        cancel_rect,
        "Cancel",
        true,
        false,
        None,
        None,
        scale,
    );
    push_btn(
        surf,
        text,
        icons,
        state,
        pal,
        HitId::ApplyBtn,
        apply_rect,
        "Apply",
        why.is_none() && !state.worker_busy,
        false,
        None,
        why.map(ToString::to_string),
        scale,
    );
}

fn render_configure_table(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    state: &mut AppState,
    pal: &Palette,
    rect: Rect,
    scale: f32,
) {
    let bdr = widgets::spx_min1(1, scale);
    surf.fill_rect(rect.x, rect.y, rect.w, rect.h, pal.list);
    surf.stroke_rect(rect.x, rect.y, rect.w, rect.h, bdr, pal.list_border);

    let inner_x = rect.x + bdr;
    let inner_y = rect.y + bdr;
    let inner_w = (rect.w - bdr * 2).max(1);
    let inner_h = (rect.h - bdr * 2).max(1);
    let hdr_h = widgets::spx(21, scale);
    let row_h = widgets::spx(21, scale);
    let body_h = (inner_h - hdr_h).max(0);
    let vis_rows = (body_h / row_h).max(1) as usize;
    let pts_len = state.points.len();
    let needs_sb = pts_len > vis_rows;
    let sb_w = if needs_sb { widgets::spx(14, scale) } else { 0 };
    let content_w = (inner_w - sb_w).max(1);

    // 4 columns: Date and Time | Description | Type | Kept (auto-sized to never clip dates/types)
    let sample_date_w = text
        .layout_line("09/22/2026 00:13", UI_LPX, scale, FontRole::UiRegular)
        .width_phys;
    let sample_type_w = text
        .layout_line("Scheduled", UI_LPX, scale, FontRole::UiRegular)
        .width_phys;
    let c0_w = (sample_date_w + widgets::spx(30, scale))
        .max(widgets::spx(138, scale))
        .min(content_w / 3);
    let c2_w = (sample_type_w + widgets::spx(18, scale)).max(widgets::spx(78, scale));
    let c3_w = widgets::spx(108, scale).min(content_w / 4);
    let c1_w = (content_w - c0_w - c2_w - c3_w).max(widgets::spx(100, scale));

    widgets::fill_vgrad(
        surf,
        Rect::new(inner_x, inner_y, inner_w, hdr_h),
        pal.header_top,
        pal.header_bot,
    );
    surf.fill_rect(inner_x, inner_y + hdr_h - bdr, inner_w, bdr, pal.header_div);

    let hdr_sample = text.layout_line("Ag", UI_LPX, scale, FontRole::UiRegular);
    let hdr_base = inner_y + (hdr_h + hdr_sample.ascent_phys - hdr_sample.descent_phys) / 2;
    let pad = widgets::spx(5, scale);

    let cols = [
        (inner_x, c0_w, "Date and Time"),
        (inner_x + c0_w, c1_w, "Description"),
        (inner_x + c0_w + c1_w, c2_w, "Type"),
        (inner_x + c0_w + c1_w + c2_w, c3_w, "Kept"),
    ];
    for (ci, &(cx, cw, label)) in cols.iter().enumerate() {
        if ci > 0 {
            surf.fill_rect(cx, inner_y + bdr, bdr, hdr_h - bdr * 2, pal.header_div);
        }
        surf.draw_text(
            text,
            cx + pad,
            hdr_base,
            cx + cw - pad,
            label,
            UI_LPX,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
    }

    let max_scroll = pts_len.saturating_sub(vis_rows);
    if state.cfg_scroll > max_scroll {
        state.cfg_scroll = max_scroll;
    }
    let scroll = state.cfg_scroll;
    let ic_sz = widgets::spx(16, scale);
    let rows: Vec<PointMeta> = state
        .points
        .iter()
        .skip(scroll)
        .take(vis_rows)
        .cloned()
        .collect();

    for (vi, m) in rows.iter().enumerate() {
        let idx = scroll + vi;
        let ry = inner_y + hdr_h + (vi as i32) * row_h;
        if ry + row_h > inner_y + inner_h {
            break;
        }
        let row_rect = Rect::new(inner_x, ry, content_w, row_h);
        let is_sel = state.cfg_selected.contains(&idx);
        let is_hov = state.hovered == Some(HitId::ConfigRow(idx)) && !state.is_overlay_active();
        if is_sel {
            surf.fill_rect(row_rect.x, row_rect.y, row_rect.w, row_rect.h, pal.selected);
        } else if is_hov {
            surf.fill_rect(row_rect.x, row_rect.y, row_rect.w, row_rect.h, pal.hover_list);
        }

        let ic_x = inner_x + widgets::spx(4, scale);
        let ic_y = ry + (row_h - ic_sz) / 2;
        let icon = if m.pinned {
            RestoreIcon::Pin
        } else {
            RestoreIcon::History
        };
        icons::draw_icon(surf, icons, icon, None, ic_x, ic_y, ic_sz, pal.text);

        let base = ry + (row_h + hdr_sample.ascent_phys - hdr_sample.descent_phys) / 2;
        let when_s = m.when_ui();
        let w_el = text.elide_right(
            &when_s,
            c0_w - ic_sz - widgets::spx(12, scale),
            UI_LPX,
            scale,
            FontRole::UiRegular,
        );
        surf.draw_text(
            text,
            ic_x + ic_sz + widgets::spx(5, scale),
            base,
            inner_x + c0_w - pad,
            &w_el,
            UI_LPX,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        let d_el = text.elide_right(&m.description, c1_w - pad * 2, UI_LPX, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            inner_x + c0_w + pad,
            base,
            inner_x + c0_w + c1_w - pad,
            &d_el,
            UI_LPX,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        let t_el = text.elide_right(&m.r#type, c2_w - pad * 2, UI_LPX, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            inner_x + c0_w + c1_w + pad,
            base,
            inner_x + c0_w + c1_w + c2_w - pad,
            &t_el,
            UI_LPX,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        if m.pinned {
            surf.draw_text(
                text,
                inner_x + c0_w + c1_w + c2_w + pad,
                base,
                inner_x + content_w - pad,
                "Pinned",
                UI_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
        }

        state.hits.push(HitRegion {
            id: HitId::ConfigRow(idx),
            rect: row_rect,
            cursor: CursorKind::Pointer,
            tooltip: None,
        });
    }

    if needs_sb {
        let track_x = inner_x + content_w;
        let track_y = inner_y + hdr_h;
        let min_hit_w = (14.0 * scale).round() as i32;
        if let Some(sb) = VScrollbar::from_counts(
            track_x,
            track_y,
            sb_w,
            body_h,
            vis_rows as i32,
            pts_len as i32,
            scroll as i32,
            widgets::spx(20, scale),
            min_hit_w,
        ) {
            surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
            let pad_sb = widgets::spx_min1(2, scale);
            let thumb_col = if matches!(state.sb_drag, Some((SbTarget::Config, _))) {
                pal.scroll_handle_active
            } else if state.sb_hover == Some(SbTarget::Config) {
                pal.scroll_handle_hover
            } else {
                pal.scroll_handle
            };
            surf.fill_rect(
                sb.track_x + pad_sb,
                sb.thumb_y,
                (sb.track_w - pad_sb * 2).max(2),
                sb.thumb_h,
                thumb_col,
            );
            state.sbs.push((SbTarget::Config, sb));
        }
    }
}

fn render_scan(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let m = widgets::spx(11, scale);
    let content_w = w - m * 2;
    let mut cy = m;

    let Some(rep) = state.scan_report.clone() else {
        return;
    };
    let hdr = format!(
        "Description:  {}\nDate:  {}",
        rep.point.description,
        rep.point.when_ui()
    );
    cy = widgets::draw_wrapped(
        surf,
        text,
        m,
        cy,
        content_w,
        &hdr,
        UI_LPX,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    cy += widgets::spx(6, scale);

    let btn_h = widgets::spx(24, scale);
    let btn_w = widgets::spx(86, scale);
    let close_y = h - m - btn_h;

    let k_list = if rep.kernels_then.is_empty() {
        "none found".into()
    } else {
        rep.kernels_then.join(", ")
    };
    let k_line = format!("Kernels in the point: {k_list}.  {}", rep.boot_loader);
    let notes = scan_display_notes(&rep.notes);
    // Footer height from the measured text (a fixed height cut off the warnings).
    let mut footer_h = widgets::measure_wrapped_height(
        text,
        content_w,
        &k_line,
        UI_LPX,
        scale,
        FontRole::UiRegular,
    ) + widgets::spx(4, scale);
    for note in &notes {
        footer_h += widgets::measure_wrapped_height(
            text,
            content_w,
            note,
            UI_LPX,
            scale,
            FontRole::UiRegular,
        ) + widgets::spx(2, scale);
    }
    let footer_y = close_y - widgets::spx(6, scale) - footer_h;

    let group_gap = widgets::spx(8, scale);
    // Each table keeps at least Qt's 90 px minimum (header + a few rows); a shorter
    // window is grown by the event loop instead of squashing every table to one row.
    let min_group_h = widgets::spx(SCAN_TABLE_MIN_LPX + 30, scale);
    let need_groups_h = min_group_h * 3 + group_gap * 2;
    state.content_min_h = cy + widgets::spx(8, scale) + need_groups_h + (h - footer_y);
    let total_groups_h = (footer_y - cy - widgets::spx(8, scale)).max(need_groups_h);
    let group_h = (total_groups_h - group_gap * 2) / 3;

    let empty = data::PkgDiff::default();
    let diff = rep.packages.as_ref().unwrap_or(&empty);

    let sections: [(&str, &[&str], Vec<Vec<String>>); 3] = [
        (
            "Programs and drivers that will be deleted:",
            &["Name", "Version now"],
            diff.removed
                .iter()
                .map(|x| vec![x.name.clone(), x.version.clone()])
                .collect(),
        ),
        (
            "Programs and drivers that will be put back (they might need to be set up again):",
            &["Name", "Version"],
            diff.added
                .iter()
                .map(|x| vec![x.name.clone(), x.version.clone()])
                .collect(),
        ),
        (
            "Programs and drivers that go back to an earlier version:",
            &["Name", "Version now", "After the restore"],
            diff.changed
                .iter()
                .map(|x| vec![x.name.clone(), x.now.clone(), x.then.clone()])
                .collect(),
        ),
    ];

    for (si, (title, headers, rows)) in sections.iter().enumerate() {
        let g = Rect::new(m, cy, content_w, group_h);
        widgets::draw_groupbox(surf, text, pal, g, title, scale);
        let pad = widgets::spx(10, scale);
        let tb = Rect::new(
            g.x + pad,
            g.y + widgets::spx(22, scale),
            g.w - pad * 2,
            g.h - widgets::spx(30, scale),
        );
        let hdr_h = widgets::spx(20, scale);
        state
            .scan_tables
            .push((si, Rect::new(tb.x, tb.y + hdr_h, tb.w, (tb.h - hdr_h).max(1))));
        let tgt = SbTarget::Scan(si);
        let is_drag = matches!(state.sb_drag, Some((t, _)) if t == tgt);
        let is_hov = state.sb_hover == Some(tgt);
        if let Some(sb) = render_scan_table(
            surf,
            text,
            icons,
            pal,
            tb,
            headers,
            rows,
            state.scan_scroll[si],
            scale,
            is_drag,
            is_hov,
        ) {
            state.sbs.push((tgt, sb));
        }
        cy += group_h + group_gap;
    }

    let mut fy = footer_y;
    fy = widgets::draw_wrapped(
        surf,
        text,
        m,
        fy,
        content_w,
        &k_line,
        UI_LPX,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
    fy += widgets::spx(4, scale);
    for note in notes {
        fy = widgets::draw_wrapped(
            surf,
            text,
            m,
            fy,
            content_w,
            note,
            UI_LPX,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        fy += widgets::spx(2, scale);
    }

    push_btn(
        surf,
        text,
        icons,
        state,
        pal,
        HitId::ScanClose,
        Rect::new(w - m - btn_w, close_y, btn_w, btn_h),
        "Close",
        true,
        true,
        None,
        None,
        scale,
    );
}

/// Minimum logical height of one scan table (Qt's `setMinimumHeight(90)`).
const SCAN_TABLE_MIN_LPX: i32 = 90;

/// Notes shown under the scan tables: the two general ones, then every situational
/// warning (kernel not in the point, unreadable package list, nested subvolumes). Notes
/// 3 and 4 (restarts twice / undo point) are already said on the confirm page; the
/// situational ones after them were never shown in the window before.
pub(crate) fn scan_display_notes(notes: &[String]) -> Vec<&str> {
    notes
        .iter()
        .enumerate()
        .filter(|(i, _)| *i < 2 || *i >= 4)
        .map(|(_, n)| n.as_str())
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn render_scan_table(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    pal: &Palette,
    rect: Rect,
    headers: &[&str],
    rows: &[Vec<String>],
    scroll: usize,
    scale: f32,
    sb_dragging: bool,
    sb_hovered: bool,
) -> Option<VScrollbar> {
    let bdr = widgets::spx_min1(1, scale);
    surf.fill_rect(rect.x, rect.y, rect.w, rect.h, pal.list);
    surf.stroke_rect(rect.x, rect.y, rect.w, rect.h, bdr, pal.list_border);

    let ix = rect.x + bdr;
    let iy = rect.y + bdr;
    let iw = (rect.w - bdr * 2).max(1);
    let ih = (rect.h - bdr * 2).max(1);
    let hdr_h = widgets::spx(20, scale);
    let row_h = widgets::spx(20, scale);

    widgets::fill_vgrad(
        surf,
        Rect::new(ix, iy, iw, hdr_h),
        pal.header_top,
        pal.header_bot,
    );
    surf.fill_rect(ix, iy + hdr_h - bdr, iw, bdr, pal.header_div);

    let col_widths: Vec<i32> = if headers.len() == 2 {
        let c0 = (iw * 50) / 100;
        vec![c0, iw - c0]
    } else {
        let c0 = (iw * 40) / 100;
        let c1 = (iw * 20) / 100;
        vec![c0, c1, iw - c0 - c1]
    };

    let sample = text.layout_line("Ag", UI_LPX, scale, FontRole::UiRegular);
    let hbase = iy + (hdr_h + sample.ascent_phys - sample.descent_phys) / 2;
    let pad = widgets::spx(5, scale);
    let mut cx = ix;
    for (ci, (&hdr, &cw)) in headers.iter().zip(&col_widths).enumerate() {
        if ci > 0 {
            surf.fill_rect(cx, iy + bdr, bdr, hdr_h - bdr * 2, pal.header_div);
        }
        surf.draw_text(
            text,
            cx + pad,
            hbase,
            cx + cw - pad,
            hdr,
            UI_LPX,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        cx += cw;
    }

    let body_h = (ih - hdr_h).max(0);
    let vis = (body_h / row_h).max(1) as usize;
    let ic_sz = widgets::spx(16, scale);

    if rows.is_empty() {
        let ry = iy + hdr_h;
        let base = ry + (row_h + sample.ascent_phys - sample.descent_phys) / 2;
        surf.draw_text(
            text,
            ix + pad,
            base,
            ix + iw - pad,
            "None detected",
            UI_LPX,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        return None;
    }

    for (vi, row) in rows.iter().skip(scroll).take(vis).enumerate() {
        let ry = iy + hdr_h + (vi as i32) * row_h;
        if ry + row_h > iy + ih {
            break;
        }
        let base = ry + (row_h + sample.ascent_phys - sample.descent_phys) / 2;
        let mut rcx = ix;
        for (ci, &cw) in col_widths.iter().enumerate() {
            let cell = row.get(ci).map(String::as_str).unwrap_or("");
            if ci == 0 {
                let ic_x = rcx + widgets::spx(4, scale);
                let ic_y = ry + (row_h - ic_sz) / 2;
                icons::draw_icon(surf, icons, RestoreIcon::Package, None, ic_x, ic_y, ic_sz, pal.text);
                let el = text.elide_right(
                    cell,
                    cw - ic_sz - widgets::spx(12, scale),
                    UI_LPX,
                    scale,
                    FontRole::UiRegular,
                );
                surf.draw_text(
                    text,
                    ic_x + ic_sz + widgets::spx(5, scale),
                    base,
                    rcx + cw - pad,
                    &el,
                    UI_LPX,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            } else {
                let el = text.elide_right(cell, cw - pad * 2, UI_LPX, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    rcx + pad,
                    base,
                    rcx + cw - pad,
                    &el,
                    UI_LPX,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
            rcx += cw;
        }
    }
    let sb_w = widgets::spx(14, scale);
    let min_hit_w = (14.0 * scale).round() as i32;
    if let Some(sb) = VScrollbar::from_counts(
        ix + iw - sb_w,
        iy + hdr_h,
        sb_w,
        body_h,
        vis as i32,
        rows.len() as i32,
        scroll as i32,
        widgets::spx(20, scale),
        min_hit_w,
    ) {
        surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
        let pad_sb = widgets::spx_min1(2, scale);
        let thumb_col = if sb_dragging {
            pal.scroll_handle_active
        } else if sb_hovered {
            pal.scroll_handle_hover
        } else {
            pal.scroll_handle
        };
        surf.fill_rect(
            sb.track_x + pad_sb,
            sb.thumb_y,
            (sb.track_w - pad_sb * 2).max(2),
            sb.thumb_h,
            thumb_col,
        );
        return Some(sb);
    }
    None
}

fn render_result(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let m = widgets::spx(12, scale);
    let ic_sz = widgets::spx(32, scale);

    let r = state.last_result.clone().unwrap_or_default();
    let ok = r.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let icon = if ok {
        RestoreIcon::OkCircle
    } else {
        RestoreIcon::ErrorCircle
    };
    let ic_col = if ok { pal.accent } else { pal.critical };
    icons::draw_icon(surf, icons, icon, None, m, m, ic_sz, ic_col);

    let col_x = m + ic_sz + widgets::spx(10, scale);
    let col_w = (w - col_x - m).max(widgets::spx(160, scale));
    let mut cy = m;

    if ok {
        cy = widgets::draw_wrapped(
            surf,
            text,
            col_x,
            cy,
            col_w,
            "System Restore completed successfully.",
            HEADING_LPX,
            scale,
            FontRole::UiRegular,
            pal.accent,
        );
        cy += widgets::spx(6, scale);
        let pid = r.get("id").and_then(Value::as_str).unwrap_or("");
        let matched = state.points.iter().find(|p| p.id == pid);
        let when_s = matched
            .map(PointMeta::when_ui)
            .unwrap_or_else(|| pid.to_string());
        let desc = matched
            .map(|p| p.description.as_str())
            .or_else(|| r.get("description").and_then(Value::as_str))
            .unwrap_or("");
        let body = format!(
            "The system has been restored to {when_s} ({desc}). Your documents have not been affected."
        );
        cy = widgets::draw_wrapped(
            surf,
            text,
            col_x,
            cy,
            col_w,
            &body,
            UI_LPX,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        if let Some(warns) = r.get("warnings").and_then(Value::as_array) {
            let joined: Vec<String> = warns
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(ToString::to_string)
                        .unwrap_or_else(|| v.to_string())
                })
                .collect();
            if !joined.is_empty() {
                cy += widgets::spx(4, scale);
                widgets::draw_wrapped(
                    surf,
                    text,
                    col_x,
                    cy,
                    col_w,
                    &joined.join("\n"),
                    UI_LPX,
                    scale,
                    FontRole::UiRegular,
                    pal.warn_text,
                );
            }
        }
    } else {
        cy = widgets::draw_wrapped(
            surf,
            text,
            col_x,
            cy,
            col_w,
            "System Restore did not complete successfully.",
            HEADING_LPX,
            scale,
            FontRole::UiRegular,
            pal.accent,
        );
        cy += widgets::spx(6, scale);
        let msg = r.get("message").and_then(Value::as_str).unwrap_or("");
        widgets::draw_wrapped(
            surf,
            text,
            col_x,
            cy,
            col_w,
            msg,
            UI_LPX,
            scale,
            FontRole::UiRegular,
            pal.warn_text,
        );
    }

    let btn_h = widgets::spx(24, scale);
    let by = h - m - btn_h;
    if ok && r.get("undo_id").and_then(Value::as_str).is_some() {
        push_btn(
            surf,
            text,
            icons,
            state,
            pal,
            HitId::ResultUndo,
            Rect::new(m, by, widgets::spx(154, scale), btn_h),
            "Undo this restore...",
            true,
            false,
            Some(RestoreIcon::Undo),
            None,
            scale,
        );
    }
    let close_w = widgets::spx(90, scale);
    push_btn(
        surf,
        text,
        icons,
        state,
        pal,
        HitId::ResultClose,
        Rect::new(w - m - close_w, by, close_w, btn_h),
        "Close",
        true,
        true,
        None,
        None,
        scale,
    );
}

fn render_overlay_modal(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
) {
    surf.dim_all(120);
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let modal = state.overlay.clone();

    match modal {
        OverlayModal::None => {}
        OverlayModal::Progress {
            title,
            words,
            note,
            percent,
            ..
        } => {
            let mw = widgets::spx(380, scale).min(bw - widgets::spx(32, scale));
            let mh = widgets::spx(140, scale);
            let mx = (bw - mw) / 2;
            let my = (bh - mh) / 2;
            let pad = widgets::spx(14, scale);
            surf.fill_rect(mx, my, mw, mh, pal.dialog);
            surf.stroke_rect(mx, my, mw, mh, widgets::spx_min1(1, scale), pal.list_border);

            let mut cy = my + pad;
            cy = widgets::draw_wrapped(
                surf,
                text,
                mx + pad,
                cy,
                mw - pad * 2,
                &title,
                UI_LPX,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            cy += widgets::spx(6, scale);
            cy = widgets::draw_wrapped(
                surf,
                text,
                mx + pad,
                cy,
                mw - pad * 2,
                &words,
                UI_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            cy += widgets::spx(8, scale);

            let bar_h = widgets::spx(14, scale);
            let bar_rect = Rect::new(mx + pad, cy, mw - pad * 2, bar_h);
            surf.fill_rect(bar_rect.x, bar_rect.y, bar_rect.w, bar_rect.h, pal.field);
            surf.stroke_rect(
                bar_rect.x,
                bar_rect.y,
                bar_rect.w,
                bar_rect.h,
                widgets::spx_min1(1, scale),
                pal.list_border,
            );
            let fill_w = match percent {
                Some(p) => ((bar_rect.w - 2) as f64 * (p.clamp(0.0, 100.0) / 100.0)) as i32,
                None => bar_rect.w / 3,
            };
            if fill_w > 0 {
                surf.fill_rect(
                    bar_rect.x + 1,
                    bar_rect.y + 1,
                    fill_w,
                    (bar_rect.h - 2).max(1),
                    pal.accent,
                );
            }
            cy += bar_h + widgets::spx(6, scale);
            if !note.is_empty() {
                widgets::draw_wrapped(
                    surf,
                    text,
                    mx + pad,
                    cy,
                    mw - pad * 2,
                    &note,
                    SMALL_LPX,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            }

            let btn_w = widgets::spx(84, scale);
            let btn_h = widgets::spx(24, scale);
            let cr = Rect::new(mx + mw - pad - btn_w, my + mh - pad - btn_h, btn_w, btn_h);
            widgets::draw_button(
                surf,
                text,
                icons,
                pal,
                cr,
                "Cancel",
                ButtonStyle {
                    enabled: true,
                    default: false,
                    hovered: state.hovered == Some(HitId::OverlayCancel),
                    pressed: state.pressed == Some(HitId::OverlayCancel),
                    focused: false,
                    icon: None,
                },
                scale,
            );
            state.hits.push(HitRegion {
                id: HitId::OverlayCancel,
                rect: cr,
                cursor: CursorKind::Pointer,
                tooltip: None,
            });
        }
        OverlayModal::Message {
            title,
            body,
            detail,
            icon,
            is_error,
        } => {
            let mw = widgets::spx(400, scale).min(bw - widgets::spx(32, scale));
            let pad = widgets::spx(14, scale);
            let ic_sz = widgets::spx(32, scale);
            let col_w = mw - pad * 2 - ic_sz - widgets::spx(10, scale);
            let body_h = widgets::measure_wrapped_height(
                text,
                col_w,
                &body,
                UI_LPX,
                scale,
                FontRole::UiRegular,
            );
            let det_h = detail.as_deref().map_or(0, |d| {
                widgets::spx(6, scale)
                    + widgets::measure_wrapped_height(
                        text,
                        col_w,
                        d,
                        SMALL_LPX,
                        scale,
                        FontRole::UiRegular,
                    )
            });
            // clamp_len: a window shorter than the 130 px minimum (tiny WM resize) must
            // never panic with `min > max`.
            let mh = clamp_len(
                pad * 3 + widgets::spx(48, scale) + body_h.max(ic_sz) + det_h,
                widgets::spx(130, scale),
                bh - widgets::spx(32, scale),
            );
            let mx = (bw - mw) / 2;
            let my = (bh - mh) / 2;

            surf.fill_rect(mx, my, mw, mh, pal.dialog);
            surf.stroke_rect(mx, my, mw, mh, widgets::spx_min1(1, scale), pal.list_border);

            let mut cy = my + pad;
            cy = widgets::draw_wrapped(
                surf,
                text,
                mx + pad,
                cy,
                mw - pad * 2,
                &title,
                UI_LPX,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            cy += widgets::spx(8, scale);
            let ic_col = if is_error { pal.critical } else { pal.accent };
            icons::draw_icon(surf, icons, icon, None, mx + pad, cy, ic_sz, ic_col);
            let tx = mx + pad + ic_sz + widgets::spx(10, scale);
            let by_end = widgets::draw_wrapped(
                surf,
                text,
                tx,
                cy,
                col_w,
                &body,
                UI_LPX,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            if let Some(ref d) = detail {
                widgets::draw_wrapped(
                    surf,
                    text,
                    tx,
                    by_end + widgets::spx(4, scale),
                    col_w,
                    d,
                    SMALL_LPX,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            }

            let btn_w = widgets::spx(84, scale);
            let btn_h = widgets::spx(24, scale);
            let ok_r = Rect::new(mx + mw - pad - btn_w, my + mh - pad - btn_h, btn_w, btn_h);
            widgets::draw_button(
                surf,
                text,
                icons,
                pal,
                ok_r,
                "OK",
                ButtonStyle {
                    enabled: true,
                    default: true,
                    hovered: state.hovered == Some(HitId::OverlayOk),
                    pressed: state.pressed == Some(HitId::OverlayOk),
                    focused: false,
                    icon: None,
                },
                scale,
            );
            state.hits.push(HitRegion {
                id: HitId::OverlayOk,
                rect: ok_r,
                cursor: CursorKind::Pointer,
                tooltip: None,
            });
        }
    }
}

// ---------------------------------------------------------------------------
// Display wait / retry for --after-sign-in (mirrors displayretry.py)
// ---------------------------------------------------------------------------

fn wait_for_display(is_after_sign_in: bool) -> Result<(RustConnection, usize), i32> {
    let wait_secs: f64 = env::var("NFUA_DISPLAY_WAIT")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|&v: &f64| v.is_finite() && v >= 0.0)
        .unwrap_or(8.0);
    let tries: u32 = if is_after_sign_in {
        env::var("NFUA_RESTORE_DISPLAY_TRIES")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(5)
    } else {
        0
    };
    let pause_secs: f64 = env::var("NFUA_RESTORE_DISPLAY_PAUSE")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|&v: &f64| v.is_finite() && v >= 0.0)
        .unwrap_or(2.0);

    let log_path = common_paths::xdg_base(common_paths::XdgKind::Cache)
        .join("nfua/restore/after-sign-in.log");

    for attempt in 0..=tries {
        if is_after_sign_in && attempt > 0 {
            // Re-check unseen result before retrying (result may have been shown meanwhile)
            if data::unseen_result(&Ctx::from_env()).is_none() {
                return Err(0);
            }
        }
        let deadline = Instant::now() + Duration::from_secs_f64(wait_secs);
        loop {
            if let Ok(pair) = RustConnection::connect(None) {
                return Ok(pair);
            }
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        let disp = env::var("DISPLAY").unwrap_or_else(|_| "(DISPLAY not set)".into());
        if attempt >= tries {
            let line = format!(
                "{}: no X display {disp} after {} start(s), giving up (exit {EX_TEMPFAIL})",
                names::APP,
                attempt + 1
            );
            eprintln!("{line}");
            if is_after_sign_in {
                if let Some(p) = log_path.parent() {
                    let _ = fs::create_dir_all(p);
                }
                if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&log_path) {
                    let _ = writeln!(f, "{line}");
                }
            }
            return Err(EX_TEMPFAIL);
        }
        eprintln!(
            "{}: display {disp} not there yet (exit {EX_TEMPFAIL}), start {} of {} in {pause_secs} s",
            names::APP,
            attempt + 2,
            tries + 1
        );
        thread::sleep(Duration::from_secs_f64(pause_secs));
    }
    Err(EX_TEMPFAIL)
}

// ---------------------------------------------------------------------------
// Main GUI Entrypoint + X11 Event Loop
// ---------------------------------------------------------------------------

/// Timed theme re-check, used only when inotify is unavailable.
const THEME_FALLBACK_POLL: Duration = Duration::from_millis(500);
/// Text caret blink half-period (Qt's default flash time is 1060 ms).
const CARET_BLINK: Duration = Duration::from_millis(530);
/// Result / progress check while a helper job runs on the worker thread.
const WORKER_POLL: Duration = Duration::from_millis(25);

/// Milliseconds for poll(2), rounded up so a sub-millisecond remainder never spins at 0 ms.
fn poll_timeout_ms(d: Duration) -> i32 {
    let ms = d.as_micros().div_ceil(1000).max(1);
    i32::try_from(ms).unwrap_or(i32::MAX)
}

/// poll(2) timeout for the event loop: `-1` (sleep until input) unless a worker job runs,
/// the caret blinks, or the theme has to be re-checked by time.
fn loop_timeout_ms(worker_busy: bool, caret_in: Option<Duration>, theme_in: Option<Duration>) -> i32 {
    [worker_busy.then_some(WORKER_POLL), caret_in, theme_in]
        .into_iter()
        .flatten()
        .min()
        .map_or(-1, poll_timeout_ms)
}

/// Block until one of `fds` is readable (or hung up) or `timeout_ms` passes (-1 = no timeout).
/// EINTR and errors just return: the caller re-checks everything on every pass.
fn wait_readable(fds: &[RawFd], timeout_ms: i32) {
    let mut pfds: Vec<libc::pollfd> = fds
        .iter()
        .filter(|&&fd| fd >= 0)
        .map(|&fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 })
        .collect();
    // SAFETY: `pfds` is a valid, initialised array of `pfds.len()` pollfd entries.
    unsafe {
        libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
    }
}

/// SIGTERM / SIGINT / SIGHUP delivered through a `signalfd`, so the main loop exits cleanly
/// (geometry saved, cursors and the SHM segment released) instead of dying mid-frame.
struct StopSignals {
    fd: OwnedFd,
}

impl StopSignals {
    fn mask() -> libc::sigset_t {
        // SAFETY: sigset_t is plain data; sigemptyset/sigaddset initialise it.
        unsafe {
            let mut mask: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut mask);
            libc::sigaddset(&mut mask, libc::SIGTERM);
            libc::sigaddset(&mut mask, libc::SIGINT);
            libc::sigaddset(&mut mask, libc::SIGHUP);
            mask
        }
    }

    fn new() -> Option<Self> {
        let mask = Self::mask();
        // SAFETY: valid mask pointer; on signalfd failure the signals are unblocked again so
        // the window never ends up ignoring SIGTERM.
        unsafe {
            if libc::pthread_sigmask(libc::SIG_BLOCK, &mask, std::ptr::null_mut()) != 0 {
                return None;
            }
            let fd = libc::signalfd(-1, &mask, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC);
            if fd < 0 {
                libc::pthread_sigmask(libc::SIG_UNBLOCK, &mask, std::ptr::null_mut());
                return None;
            }
            Some(Self { fd: OwnedFd::from_raw_fd(fd) })
        }
    }

    fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// True when a stop signal is pending (drains all of them).
    fn take(&self) -> bool {
        let mut got = false;
        loop {
            // SAFETY: reading into a properly sized, zeroed signalfd_siginfo.
            let mut info: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
            let sz = std::mem::size_of::<libc::signalfd_siginfo>();
            let n = unsafe {
                libc::read(self.fd.as_raw_fd(), (&mut info as *mut libc::signalfd_siginfo).cast(), sz)
            };
            if n != sz as isize {
                return got;
            }
            got = true;
        }
    }
}

impl Drop for StopSignals {
    fn drop(&mut self) {
        let mask = Self::mask();
        // SAFETY: valid mask pointer; restores the default delivery for this thread.
        unsafe {
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &mask, std::ptr::null_mut());
        }
    }
}

pub fn run_gui(parsed: &ParsedArgs) -> i32 {
    shm_surface::configure_glibc_allocator();
    // Block SIGTERM / SIGINT / SIGHUP before any helper thread (D-Bus, worker) starts, so
    // every thread inherits the mask and the signals arrive on `stop`.
    let stop = StopSignals::new();

    let win_mode = match &parsed.mode {
        crate::cli::CliMode::Window(w) => w.clone(),
        _ => WindowMode::Wizard,
    };

    let ctx = Ctx::from_env();
    let is_after_sign_in = win_mode == WindowMode::AfterSignIn;

    if matches!(win_mode, WindowMode::AfterSignIn | WindowMode::ResultDialog) && !parsed.standalone
    {
        if is_after_sign_in && data::unseen_result(&ctx).is_none() {
            return 0;
        }
        if data::boot_last_result(&ctx).is_none() {
            eprintln!("nfua-restore: no restore has run yet");
            return 1;
        }
    }

    let initial_view = match parsed.shot_page.as_deref() {
        Some("welcome") => ActiveView::WizardWelcome,
        Some("list") => ActiveView::WizardList,
        Some("confirm") => ActiveView::WizardConfirm,
        Some("configure") => ActiveView::Configure,
        Some("create") => ActiveView::Create,
        Some("scan") => ActiveView::Scan,
        Some("result") => ActiveView::Result,
        _ => match win_mode {
            WindowMode::Wizard => ActiveView::WizardWelcome,
            WindowMode::CreateDialog => ActiveView::Create,
            WindowMode::ConfigureDialog => ActiveView::Configure,
            WindowMode::ResultDialog | WindowMode::AfterSignIn => ActiveView::Result,
        },
    };

    let force_light = parsed.theme_override.as_deref().and_then(|t| {
        match t.trim().to_ascii_lowercase().as_str() {
            "light" => Some(true),
            "dark" => Some(false),
            _ => None,
        }
    });

    // Connect X11
    let (conn, screen_num) = match wait_for_display(is_after_sign_in) {
        Ok(pair) => pair,
        Err(rc) => return rc,
    };

    let scale = parsed
        .scale_override
        .unwrap_or_else(|| shm_surface::detect_scale_strict(Some(&conn), screen_num));

    let mut state = AppState::new(ctx, initial_view, parsed.standalone, force_light);
    if matches!(win_mode, WindowMode::AfterSignIn | WindowMode::ResultDialog) {
        if let Some(ref r) = state.last_result {
            if r.get("result_id").and_then(Value::as_str).is_some() && !parsed.standalone {
                data::mark_seen(r);
            }
        }
    }

    // Prepare special shot_page states (confirm / scan)
    if state.view == ActiveView::WizardConfirm {
        if let Some(p) = state.points.last().cloned().or_else(|| state.points.first().cloned()) {
            state.prepare_confirm(p);
        }
    } else if state.view == ActiveView::Scan {
        if let Some(p) = state.points.last().cloned().or_else(|| state.points.first().cloned()) {
            state.scan_report = state.compute_scan(&p).ok();
        }
    }

    let mut theme_cache = ThemeCache::new();
    let mut text = match TextEngine::new(None) {
        Some(t) => t,
        None => {
            eprintln!("nfua-restore: text engine failed to initialize");
            return 1;
        }
    };
    text.set_mode(TextMode::from(theme_cache.snapshot().font_smoothing));
    let mut icons = IconLoader::new();

    let (def_lw, def_lh) = state.view.default_logical_size();
    let (min_lw, min_lh) = state.view.min_logical_size();
    let def_w = ((def_lw as f32) * scale).round() as u32;
    let def_h = ((def_lh as f32) * scale).round() as u32;
    let min_w = ((min_lw as f32) * scale).round() as u32;
    let min_h = ((min_lh as f32) * scale).round() as u32;

    let geom_store = WindowGeomStore::for_app(names::APP).ok();
    let screen = &conn.setup().roots[screen_num];
    let center_x = ((screen.width_in_pixels as i32) - (def_w as i32)) / 2;
    let center_y = ((screen.height_in_pixels as i32) - (def_h as i32)) / 2;

    let saved = if parsed.shot.is_some() {
        None
    } else {
        state
            .view
            .geom_key()
            .and_then(|k| geom_store.as_ref().and_then(|s| s.load(k, scale)))
    };
    let init_geom = saved.unwrap_or_else(|| SavedGeom::new(center_x, center_y, def_w, def_h, false, scale));
    let (wx, wy, ww, wh) = window_geom::clamp_to_workarea(
        &conn,
        screen_num,
        init_geom.x,
        init_geom.y,
        init_geom.w,
        init_geom.h,
        min_w,
        min_h,
    );

    let event_mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW
        | EventMask::FOCUS_CHANGE;

    let win = match window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        wx,
        wy,
        ww,
        wh,
        min_w,
        min_h,
        None,
        event_mask,
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("nfua-restore: window creation failed: {e}");
            return 1;
        }
    };

    window_geom::set_window_title(&conn, win.window, state.view.window_title());
    window_geom::set_wm_class(&conn, win.window, names::APP, names::APP);

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, ww, wh);
    let mut pal = Palette::from_snapshot(theme_cache.snapshot(), state.force_light);
    render_app(&mut surf, &mut text, &mut icons, &mut state, &pal, scale, true);
    // Grow before the first map when the page needs more room (e.g. a two-line note).
    let screen_h = u32::from(conn.setup().roots[screen_num].height_in_pixels);
    let mut wh = wh;
    if let Some(nh) = grown_height(state.content_min_h, wh, screen_h) {
        let _ = conn.configure_window(win.window, &ConfigureWindowAux::new().height(nh));
        wh = nh;
        surf.ensure_size(&conn, ww, wh);
        render_app(&mut surf, &mut text, &mut icons, &mut state, &pal, scale, true);
    }

    // Fast `--shot PATH`: save rendered PNG directly after presenting to X11 window
    if let Some(ref shot_path) = parsed.shot {
        let _ = conn.map_window(win.window);
        let _ = surf.present(&conn, win.window, win.gc, win.depth);
        let _ = conn.sync();
        let p = Path::new(shot_path);
        if let Some(parent) = p.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let rc = match surf.save_png(p) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("nfua-restore: failed to save shot: {e}");
                1
            }
        };
        surf.release(&conn);
        let _ = conn.destroy_window(win.window);
        let _ = conn.flush();
        return rc;
    }

    // Paint initial frame BEFORE map_window (zero flicker!)
    let _ = conn.map_window(win.window);
    let _ = surf.present(&conn, win.window, win.gc, win.depth);
    window_geom::raise_and_activate(&conn, win.root, win.window);

    let phys_keys = PhysicalKeys::from_connection(&conn);
    // Core key events then carry the active layout group (bits 13-14 of `state`).
    state.level3_mask = crate::typing::enable(&conn);
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut wheel = WheelCoalescer::new();
    let mut clipboard = ClipboardManager::new(&conn).ok();

    let mut cur_w = ww;
    let mut cur_h = wh;
    let mut dirty = false;
    let mut caret_on = true;
    let mut last_blink = Instant::now();
    let mut last_theme_poll = Instant::now();
    // Theme / font-smoothing live reload: inotify on the two config files, so an idle window
    // sleeps in poll(2) with no timeout. Without inotify it falls back to a timed check.
    let mut theme_watch = FileWatcher::new(&[theme::theme_file(), theme::fonts_file()]).ok();
    let mut last_view = state.view;
    // (view that grew the window, height before it grew): the scan page shares the
    // wizard's window, which gets its own height back when the scan closes.
    let mut grown_for: Option<(ActiveView, u32)> = None;
    let mut last_grow_req: u32 = 0;
    let xfd = conn.stream().as_raw_fd();

    while !state.quit {
        // Poll worker completion
        if let Some((op, res)) = state.poll_worker() {
            handle_worker_done(
                &conn,
                screen_num,
                win.window,
                win.gc,
                win.depth,
                &mut surf,
                &mut text,
                &mut icons,
                &mut state,
                &pal,
                scale,
                op,
                res,
            );
            dirty = true;
        }

        if stop.as_ref().is_some_and(StopSignals::take) {
            break;
        }

        // Live theme changes (inotify-driven; timed fallback without inotify)
        let theme_due = match theme_watch.as_mut() {
            Some(w) => !w.drain_changes().is_empty(),
            None => last_theme_poll.elapsed() >= THEME_FALLBACK_POLL,
        };
        if theme_due {
            last_theme_poll = Instant::now();
            if theme_cache.refresh() {
                text.set_mode(TextMode::from(theme_cache.snapshot().font_smoothing));
                pal = Palette::from_snapshot(theme_cache.snapshot(), state.force_light);
                dirty = true;
            }
        }

        // Caret blink on Create view
        if state.view == ActiveView::Create
            && state.create_focused
            && !state.is_overlay_active()
            && last_blink.elapsed() >= CARET_BLINK
        {
            caret_on = !caret_on;
            last_blink = Instant::now();
            dirty = true;
        }

        // Update title & cursor when view changes
        if state.view != last_view {
            last_view = state.view;
            window_geom::set_window_title(&conn, win.window, state.view.window_title());
            if let Some((v, h0)) = grown_for {
                if v != state.view {
                    grown_for = None;
                    last_grow_req = 0;
                    if v == ActiveView::Scan && h0 < cur_h {
                        let _ = conn.configure_window(win.window, &ConfigureWindowAux::new().height(h0));
                        let _ = conn.flush();
                    }
                }
            }
            dirty = true;
        }

        if dirty {
            render_app(
                &mut surf,
                &mut text,
                &mut icons,
                &mut state,
                &pal,
                scale,
                caret_on,
            );
            let _ = surf.present(&conn, win.window, win.gc, win.depth);
            dirty = false;
            if let Some(nh) = grown_height(state.content_min_h, cur_h, screen_h) {
                if nh != last_grow_req && !window_geom::is_maximized(&conn, win.window) {
                    last_grow_req = nh;
                    if grown_for.is_none() {
                        grown_for = Some((state.view, cur_h));
                    }
                    let _ = conn.configure_window(win.window, &ConfigureWindowAux::new().height(nh));
                    let _ = conn.flush();
                }
            }
        }

        // Sleep until X11 / theme / signal input arrives. x11rb's own queue is checked first:
        // replies read during render may have queued events that poll(2) would never report.
        let first = match conn.poll_for_event() {
            Ok(Some(ev)) => Some(ev),
            Ok(None) => {
                let caret_blinks = state.view == ActiveView::Create
                    && state.create_focused
                    && !state.is_overlay_active();
                let timeout = loop_timeout_ms(
                    state.worker_busy,
                    caret_blinks.then(|| CARET_BLINK.saturating_sub(last_blink.elapsed())),
                    theme_watch
                        .is_none()
                        .then(|| THEME_FALLBACK_POLL.saturating_sub(last_theme_poll.elapsed())),
                );
                let mut fds = vec![xfd];
                if let Some(ref w) = theme_watch {
                    fds.push(w.as_raw_fd());
                }
                if let Some(ref sfd) = stop {
                    fds.push(sfd.raw_fd());
                }
                wait_readable(&fds, timeout);
                None
            }
            Err(e) => {
                // X server gone: quit instead of spinning on a dead socket.
                eprintln!("{}: X11 connection lost: {e}", names::APP);
                return 0;
            }
        };

        // Drain all queued X11 events, coalescing MotionNotify
        let mut pending_motion: Option<(i32, i32)> = None;
        let mut first = first;
        loop {
            let ev = match first.take() {
                Some(ev) => ev,
                None => match conn.poll_for_event() {
                    Ok(Some(ev)) => ev,
                    Ok(None) => break,
                    Err(e) => {
                        eprintln!("{}: X11 connection lost: {e}", names::APP);
                        return 0;
                    }
                },
            };
            match ev {
                Event::MotionNotify(m) => {
                    pending_motion = Some((m.event_x as i32, m.event_y as i32));
                }
                other => {
                    if let Some((mx, my)) = pending_motion.take() {
                        if handle_motion(&conn, win.window, &mut cursors, &mut state, mx, my) {
                            dirty = true;
                        }
                    }
                    match other {
                        Event::Expose(_) => {
                            let _ = surf.present(&conn, win.window, win.gc, win.depth);
                        }
                        Event::ConfigureNotify(cfg_ev) => {
                            let nw = (cfg_ev.width as u32).max(1);
                            let nh = (cfg_ev.height as u32).max(1);
                            if nw != cur_w || nh != cur_h {
                                cur_w = nw;
                                cur_h = nh;
                                surf.ensure_size(&conn, cur_w, cur_h);
                                dirty = true;
                            }
                        }
                        Event::LeaveNotify(_) => {
                            let mut changed = false;
                            if state.hovered.take().is_some() {
                                cursors.set(&conn, win.window, CursorKind::Arrow);
                                changed = true;
                            }
                            if state.sb_drag.is_none() && state.sb_hover.take().is_some() {
                                changed = true;
                            }
                            if changed {
                                dirty = true;
                            }
                        }
                        Event::ClientMessage(cm) => {
                            if cm.type_ == win.wm_protocols
                                && cm.data.as_data32()[0] == win.wm_delete_window
                            {
                                handle_window_close(&mut state);
                                dirty = true;
                            }
                        }
                        Event::SelectionRequest(req) => {
                            if let Some(ref clip) = clipboard {
                                clip.handle_selection_request(&conn, &req);
                            }
                        }
                        Event::SelectionClear(ev) => {
                            if let Some(ref mut clip) = clipboard {
                                clip.handle_selection_clear(&ev);
                            }
                        }
                        Event::ButtonPress(bp) => {
                            let px = bp.event_x as i32;
                            let py = bp.event_y as i32;
                            state.pointer_x = px;
                            state.pointer_y = py;
                            if let Some(dir) = WheelCoalescer::dir_from_button(bp.detail) {
                                // Spin boxes / combo step once per notch; lists scroll on every event.
                                if !wheel_is_discrete(&state, px, py) || wheel.accept(dir, bp.time) {
                                    if handle_wheel(&mut state, px, py, dir) {
                                        dirty = true;
                                    }
                                }
                            } else if bp.detail == 1 {
                                let mut hit_sb = false;
                                if !state.is_overlay_active() {
                                    for &(tgt, sb) in &state.sbs {
                                        if let Some((grab, jump)) = sb.on_press(px, py) {
                                            state.sb_drag = Some((tgt, grab));
                                            state.sb_hover = Some(tgt);
                                            if let Some(ns) = jump {
                                                let ns = ns.max(0) as usize;
                                                match tgt {
                                                    SbTarget::Wizard => state.wizard_scroll = ns,
                                                    SbTarget::Config => state.cfg_scroll = ns,
                                                    SbTarget::Scan(si) => state.scan_scroll[si] = ns,
                                                }
                                            }
                                            hit_sb = true;
                                            break;
                                        }
                                    }
                                }
                                if !hit_sb {
                                    state.pressed = hit_test(&state, px, py);
                                }
                                dirty = true;
                            } else if bp.detail == 3 && !state.is_overlay_active() {
                                handle_right_click(
                                    &conn,
                                    screen_num,
                                    win.window,
                                    win.gc,
                                    win.depth,
                                    &mut surf,
                                    &mut text,
                                    &mut icons,
                                    clipboard.as_mut(),
                                    &mut state,
                                    &pal,
                                    scale,
                                    px,
                                    py,
                                    bp.root_x as i32,
                                    bp.root_y as i32,
                                );
                                dirty = true;
                            }
                        }
                        Event::ButtonRelease(br) => {
                            if br.detail == 1 {
                                let px = br.event_x as i32;
                                let py = br.event_y as i32;
                                if state.sb_drag.take().is_some() {
                                    state.sb_hover = state
                                        .sbs
                                        .iter()
                                        .find(|(_, sb)| sb.hit_track(px, py))
                                        .map(|(t, _)| *t);
                                    dirty = true;
                                    continue;
                                }
                                let pressed = state.pressed.take();
                                let released = hit_test(&state, px, py);
                                if pressed.is_some() && pressed == released {
                                    let shift = br.state.contains(KeyButMask::SHIFT);
                                    let ctrl = br.state.contains(KeyButMask::CONTROL);
                                    handle_click(
                                        &conn,
                                        screen_num,
                                        win.window,
                                        win.gc,
                                        win.depth,
                                        &mut surf,
                                        &mut text,
                                        &mut icons,
                                        &mut state,
                                        &pal,
                                        scale,
                                        released.unwrap(),
                                        br.root_x as i32,
                                        br.root_y as i32,
                                        shift,
                                        ctrl,
                                    );
                                }
                                dirty = true;
                            }
                        }
                        Event::KeyPress(kp) => {
                            caret_on = true;
                            last_blink = Instant::now();
                            handle_key(
                                &conn,
                                screen_num,
                                win.window,
                                win.gc,
                                win.depth,
                                &mut surf,
                                &mut text,
                                &mut icons,
                                clipboard.as_mut(),
                                &phys_keys,
                                &mut state,
                                &pal,
                                scale,
                                kp.detail,
                                kp.state,
                            );
                            dirty = true;
                        }
                        _ => {}
                    }
                }
            }
        }
        if let Some((mx, my)) = pending_motion {
            if handle_motion(&conn, win.window, &mut cursors, &mut state, mx, my) {
                dirty = true;
            }
        }
    }

    // Save outer window geometry on close
    if let (Some(key), Some(store)) = (state.view.geom_key(), geom_store.as_ref()) {
        if let Some((ox, oy, ow, oh)) =
            window_geom::query_outer_geometry(&conn, win.root, win.window)
        {
            let maxd = window_geom::is_maximized(&conn, win.window);
            let _ = store.save(key, SavedGeom::new(ox, oy, ow, oh, maxd, scale));
        }
    }

    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    shm_surface::trim_heap();
    0
}

/// New window height when the page needs more than `cur_h` (capped at the screen), else `None`.
pub(crate) fn grown_height(content_min_h: i32, cur_h: u32, screen_h: u32) -> Option<u32> {
    let need = u32::try_from(content_min_h).ok()?.min(screen_h.max(1));
    (need > cur_h).then_some(need)
}

fn hit_test(state: &AppState, px: i32, py: i32) -> Option<HitId> {
    if state.is_overlay_active() {
        for h in state.hits.iter().rev() {
            if matches!(h.id, HitId::OverlayCancel | HitId::OverlayOk) && h.rect.contains(px, py) {
                return Some(h.id);
            }
        }
        return None;
    }
    for h in state.hits.iter().rev() {
        if h.rect.contains(px, py) {
            return Some(h.id);
        }
    }
    None
}

fn handle_motion(
    conn: &RustConnection,
    win: u32,
    cursors: &mut CursorManager,
    state: &mut AppState,
    px: i32,
    py: i32,
) -> bool {
    state.pointer_x = px;
    state.pointer_y = py;
    if let Some((tgt, grab)) = state.sb_drag {
        if let Some((_, sb)) = state.sbs.iter().find(|(t, _)| *t == tgt).copied() {
            let ns = sb.drag_scroll(py, grab).max(0) as usize;
            let changed = match tgt {
                SbTarget::Wizard => {
                    let c = state.wizard_scroll != ns;
                    state.wizard_scroll = ns;
                    c
                }
                SbTarget::Config => {
                    let c = state.cfg_scroll != ns;
                    state.cfg_scroll = ns;
                    c
                }
                SbTarget::Scan(si) => {
                    let c = state.scan_scroll[si] != ns;
                    state.scan_scroll[si] = ns;
                    c
                }
            };
            return changed;
        }
        return false;
    }
    let next_sb_hover = if state.is_overlay_active() {
        None
    } else {
        state
            .sbs
            .iter()
            .find(|(_, sb)| sb.hit_track(px, py))
            .map(|(t, _)| *t)
    };
    let sb_changed = next_sb_hover != state.sb_hover;
    state.sb_hover = next_sb_hover;
    let next = if next_sb_hover.is_some() {
        None
    } else {
        hit_test(state, px, py)
    };
    let cursor = if state.worker_busy {
        CursorKind::Wait
    } else if let Some(id) = next {
        state
            .hits
            .iter()
            .rev()
            .find(|h| h.id == id)
            .map(|h| h.cursor)
            .unwrap_or(CursorKind::Arrow)
    } else {
        CursorKind::Arrow
    };
    cursors.set(conn, win, cursor);
    if next != state.hovered || sb_changed {
        state.hovered = next;
        true
    } else {
        false
    }
}

/// `true` when the pointer is over a spin box or combo (one step per physical wheel notch)
/// rather than a scrolling list.
fn wheel_is_discrete(state: &AppState, px: i32, py: i32) -> bool {
    state.view == ActiveView::Configure
        && matches!(
            hit_test(state, px, py),
            Some(
                HitId::MaxPctBox
                    | HitId::MaxPctUp
                    | HitId::MaxPctDown
                    | HitId::KeepBox
                    | HitId::KeepUp
                    | HitId::KeepDown
                    | HitId::ScheduleCombo
            )
        )
}

fn handle_wheel(state: &mut AppState, px: i32, py: i32, dir: i32) -> bool {
    if state.is_overlay_active() {
        return false;
    }
    let hit = hit_test(state, px, py);
    match (state.view, hit) {
        (ActiveView::Configure, Some(HitId::MaxPctBox | HitId::MaxPctUp | HitId::MaxPctDown)) => {
            let next = (state.cfg_max_pct + dir as i64).clamp(0, 90);
            if next != state.cfg_max_pct {
                state.cfg_max_pct = next;
                return true;
            }
            false
        }
        (ActiveView::Configure, Some(HitId::KeepBox | HitId::KeepUp | HitId::KeepDown)) => {
            let next = (state.cfg_keep + dir as i64).clamp(1, 100);
            if next != state.cfg_keep {
                state.cfg_keep = next;
                return true;
            }
            false
        }
        (ActiveView::Configure, Some(HitId::ScheduleCombo)) => {
            let next = if dir > 0 {
                state.cfg_schedule_idx.saturating_sub(1)
            } else {
                (state.cfg_schedule_idx + 1).min(SCHEDULE_KEYS.len() - 1)
            };
            if next != state.cfg_schedule_idx {
                state.cfg_schedule_idx = next;
                return true;
            }
            false
        }
        (ActiveView::WizardList, _) => {
            let next = if dir > 0 {
                state.wizard_scroll.saturating_sub(1)
            } else {
                state.wizard_scroll + 1
            };
            if next != state.wizard_scroll {
                state.wizard_scroll = next;
                return true;
            }
            false
        }
        (ActiveView::Configure, _) => {
            let next = if dir > 0 {
                state.cfg_scroll.saturating_sub(1)
            } else {
                state.cfg_scroll + 1
            };
            if next != state.cfg_scroll {
                state.cfg_scroll = next;
                return true;
            }
            false
        }
        (ActiveView::Scan, _) => state.scan_wheel(px, py, dir),
        _ => false,
    }
}

fn handle_window_close(state: &mut AppState) {
    if let OverlayModal::Progress {
        token: Some(ref tok),
        ref mut stopping,
        ref mut note,
        ..
    } = state.overlay
    {
        if !*stopping {
            *stopping = true;
            *note = "Stopping...".into();
            let t = tok.clone();
            thread::spawn(move || {
                if let Ok(c) = RestoreClient::connect(None) {
                    let _ = c.cancel(&t);
                }
            });
        }
        return;
    }
    if matches!(state.overlay, OverlayModal::Message { .. }) {
        state.overlay = OverlayModal::None;
        return;
    }
    if state.view == ActiveView::Scan {
        if let Some(prev) = state.return_view.take() {
            state.view = prev;
            return;
        }
    }
    state.quit = true;
}

#[allow(clippy::too_many_arguments)]
fn handle_click(
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    gc: u32,
    depth: u8,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
    id: HitId,
    root_x: i32,
    root_y: i32,
    shift: bool,
    ctrl: bool,
) {
    match id {
        HitId::OverlayOk => {
            state.overlay = OverlayModal::None;
        }
        HitId::OverlayCancel => {
            handle_window_close(state);
        }
        HitId::Cancel => {
            if let Some(prev) = state.return_view.take() {
                state.view = prev;
            } else {
                state.quit = true;
            }
        }
        HitId::Back => state.go_wizard_back(),
        HitId::Next => state.go_wizard_next(),
        HitId::RadioUndo => state.undo_selected = true,
        HitId::RadioChoose => state.undo_selected = false,
        HitId::ShowMore => {
            state.show_more = !state.show_more;
            state.wizard_scroll = 0;
            if state
                .wizard_selected
                .is_some_and(|i| i >= state.wizard_visible_points().len())
            {
                state.wizard_selected = if state.wizard_visible_points().is_empty() {
                    None
                } else {
                    Some(0)
                };
            }
        }
        HitId::ScanBtn => state.open_scan_for_current(),
        HitId::ScanClose => {
            if let Some(prev) = state.return_view.take() {
                state.view = prev;
            } else {
                state.quit = true;
            }
        }
        HitId::OpenConfigure | HitId::CreateConfigureBtn => {
            state.return_view = Some(state.view);
            state.view = ActiveView::Configure;
        }
        HitId::WizardRow(idx) => {
            let now = Instant::now();
            let dbl = state
                .last_click_row
                .is_some_and(|(prev, ts)| prev == idx && now.duration_since(ts) < Duration::from_millis(400));
            state.wizard_selected = Some(idx);
            state.last_click_row = Some((idx, now));
            if dbl {
                state.go_wizard_next();
            }
        }
        HitId::CancelPending => {
            if state.gate.is_some() || state.worker_busy {
                return;
            }
            if state.standalone {
                state.pending = None;
                state.pending_cancelled = true;
                return;
            }
            state.spawn_worker(WorkerOp::CancelPending, |_tx| {
                let c = RestoreClient::connect(None)?;
                let ok = c.cancel_restore()?;
                let mut m = Map::new();
                m.insert("cancelled".into(), json!(ok));
                Ok(m)
            });
        }
        HitId::Finish => {
            trigger_finish(
                conn, screen_num, win, gc, depth, surf, text, state, pal, scale,
            );
        }
        HitId::DescEdit => {
            state.create_focused = true;
            state.create_select_all = false;
            state.create_cursor = state.create_desc.chars().count();
        }
        HitId::CreateBtn => {
            trigger_create(state);
        }
        HitId::ProtOn => state.cfg_enabled = true,
        HitId::ProtOff => state.cfg_enabled = false,
        HitId::AutoBefore => state.cfg_auto_before = !state.cfg_auto_before,
        HitId::ScheduleCombo => {
            let items: Vec<MenuItem> = SCHEDULE_LABELS
                .iter()
                .enumerate()
                .map(|(i, &lbl)| {
                    let it = MenuItem::action(i.to_string(), lbl);
                    if i == state.cfg_schedule_idx {
                        it.with_mark(MenuMark::Radio)
                    } else {
                        it
                    }
                })
                .collect();
            let mut repaint = || {
                let _ = surf.present(conn, win, gc, depth);
            };
            if let Some(picked) = context_menu::show_context_menu_with_expose(
                conn,
                screen_num,
                text,
                icons,
                &items,
                root_x,
                root_y,
                scale,
                None,
                Some(pal.light),
                Some(&mut repaint),
            ) {
                if let Ok(idx) = picked.parse::<usize>() {
                    if idx < SCHEDULE_KEYS.len() {
                        state.cfg_schedule_idx = idx;
                    }
                }
            }
        }
        HitId::MaxPctUp => {
            state.cfg_max_pct = (state.cfg_max_pct + 1).clamp(0, 90);
            state.cfg_focus_spin = Some(0);
        }
        HitId::MaxPctDown => {
            state.cfg_max_pct = (state.cfg_max_pct - 1).clamp(0, 90);
            state.cfg_focus_spin = Some(0);
        }
        HitId::MaxPctBox => state.cfg_focus_spin = Some(0),
        HitId::KeepUp => {
            state.cfg_keep = (state.cfg_keep + 1).clamp(1, 100);
            state.cfg_focus_spin = Some(1);
        }
        HitId::KeepDown => {
            state.cfg_keep = (state.cfg_keep - 1).clamp(1, 100);
            state.cfg_focus_spin = Some(1);
        }
        HitId::KeepBox => state.cfg_focus_spin = Some(1),
        HitId::ConfigRow(idx) => {
            if shift {
                let anchor = state.cfg_anchor.unwrap_or(idx);
                let (lo, hi) = if anchor <= idx {
                    (anchor, idx)
                } else {
                    (idx, anchor)
                };
                state.cfg_selected.clear();
                for r in lo..=hi {
                    state.cfg_selected.insert(r);
                }
            } else if ctrl {
                if !state.cfg_selected.remove(&idx) {
                    state.cfg_selected.insert(idx);
                }
                state.cfg_anchor = Some(idx);
            } else {
                state.cfg_selected.clear();
                state.cfg_selected.insert(idx);
                state.cfg_anchor = Some(idx);
            }
        }
        HitId::PinBtn => trigger_pin(state),
        HitId::DeleteBtn => {
            let ids: Vec<String> = state
                .cfg_selected
                .iter()
                .filter_map(|&i| state.points.get(i).map(|p| p.id.clone()))
                .collect();
            trigger_delete(
                conn, screen_num, win, gc, depth, surf, text, state, pal, scale, ids, false,
            );
        }
        HitId::DeleteAllBtn => {
            let ids: Vec<String> = state.points.iter().map(|p| p.id.clone()).collect();
            trigger_delete(
                conn, screen_num, win, gc, depth, surf, text, state, pal, scale, ids, true,
            );
        }
        HitId::OkBtn => {
            trigger_apply_configure(
                conn, screen_num, win, gc, depth, surf, text, state, pal, scale, true,
            );
        }
        HitId::ApplyBtn => {
            trigger_apply_configure(
                conn, screen_num, win, gc, depth, surf, text, state, pal, scale, false,
            );
        }
        HitId::ResultUndo => {
            state.view = ActiveView::WizardWelcome;
        }
        HitId::ResultClose => {
            state.quit = true;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn trigger_finish(
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    gc: u32,
    depth: u8,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
) {
    if state.mutation_refusal().is_some() || state.worker_busy {
        return;
    }
    let Some(m) = state.chosen.clone() else { return };
    let body = format!(
        "Restore to {} ({}): programs installed after it are removed.\n\nSave your work: the computer restarts twice.",
        m.when_ui(),
        m.description
    );
    let mut repaint = || {
        let _ = surf.present(conn, win, gc, depth);
    };
    let ok = dialogs::show_confirm_dialog(
        conn,
        screen_num,
        win,
        text,
        scale,
        pal.light,
        &ConfirmOpts {
            title: names::WIZARD,
            heading: "Once started, System Restore cannot be interrupted until it has finished. Do you want to continue?",
            body: &body,
            confirm_label: "Yes, restore",
            cancel_label: "No",
            danger: true,
        },
        &mut repaint,
    );
    if !ok {
        return;
    }
    if state.standalone {
        state.overlay = OverlayModal::Message {
            title: names::WIZARD.into(),
            body: format!(
                "Standalone preview: would schedule restore to {} ({}). No system changes were made.",
                m.when_ui(),
                m.description
            ),
            detail: None,
            icon: RestoreIcon::OkCircle,
            is_error: false,
        };
        return;
    }
    let pid = m.id.clone();
    state.spawn_worker(WorkerOp::Restore(m), move |tx| {
        let c = RestoreClient::connect(None)?;
        c.restore(
            &pid,
            Some(move |ph: &str, pc: f64, tx_s: &str| {
                let _ = tx.send(WorkerEvent::Progress {
                    phase: ph.into(),
                    percent: pc,
                    text: tx_s.into(),
                });
            }),
        )
    });
}

fn trigger_create(state: &mut AppState) {
    if state.mutation_refusal().is_some()
        || !state.cfg.enabled
        || state.creating_token.is_some()
        || state.worker_busy
    {
        return;
    }
    let clean = match names::clean_description(&state.create_desc) {
        Ok(d) => d,
        Err(_) => return,
    };
    if state.standalone {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(1_790_030_000.0);
        let pt = PointMeta {
            id: "20260922-011500".into(),
            time: now,
            created: "2026-09-22T01:15:00".into(),
            description: clean.clone(),
            r#type: "Manual".into(),
            pinned: false,
            complete: true,
            kernels: vec!["6.8.0-50-generic".into()],
            nested_subvolumes: Vec::new(),
            extra: Map::new(),
        };
        let detail = format!("{}, {}", pt.description, pt.when_ui());
        state.points.insert(0, pt);
        state.overlay = OverlayModal::Message {
            title: "System Protection".into(),
            body: "The restore point was created successfully.".into(),
            detail: Some(detail),
            icon: RestoreIcon::OkCircle,
            is_error: false,
        };
        return;
    }

    let tok = names::new_token();
    state.creating_token = Some(tok.clone());
    state.overlay = OverlayModal::Progress {
        title: "System Protection".into(),
        words: "Creating a restore point...".into(),
        note: String::new(),
        percent: None,
        token: Some(tok.clone()),
        stopping: false,
    };
    state.spawn_worker(WorkerOp::Create, move |tx| {
        let c = RestoreClient::connect(None)?;
        c.create(
            &clean,
            "Manual",
            Some(&tok),
            Some(move |ph: &str, pc: f64, tx_s: &str| {
                let _ = tx.send(WorkerEvent::Progress {
                    phase: ph.into(),
                    percent: pc,
                    text: tx_s.into(),
                });
            }),
        )
    });
}

fn trigger_pin(state: &mut AppState) {
    if state.mutation_refusal().is_some() || state.worker_busy || state.cfg_selected.is_empty() {
        return;
    }
    let ids: Vec<String> = state
        .cfg_selected
        .iter()
        .filter_map(|&i| state.points.get(i).map(|p| p.id.clone()))
        .collect();
    let new_pinned = !state
        .cfg_selected
        .iter()
        .all(|&i| state.points.get(i).is_some_and(|p| p.pinned));
    if state.standalone {
        for &i in &state.cfg_selected {
            if let Some(p) = state.points.get_mut(i) {
                p.pinned = new_pinned;
            }
        }
        return;
    }
    state.spawn_worker(WorkerOp::Pin, move |_tx| {
        let c = RestoreClient::connect(None)?;
        for id in &ids {
            c.pin(id, new_pinned)?;
        }
        Ok(Map::new())
    });
}

#[allow(clippy::too_many_arguments)]
fn trigger_delete(
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    gc: u32,
    depth: u8,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
    ids: Vec<String>,
    everything: bool,
) {
    if state.mutation_refusal().is_some() || state.worker_busy || ids.is_empty() {
        return;
    }
    let pinned_cnt = state
        .points
        .iter()
        .filter(|p| ids.contains(&p.id) && p.pinned)
        .count();
    let mut red_lines = vec![
        "Deleted restore points cannot be brought back. You will not be able to undo system changes made before the newest point you keep.".to_string(),
    ];
    if pinned_cnt > 0 {
        red_lines.push(format!(
            "{pinned_cnt} of them are pinned (kept on purpose)."
        ));
    }
    if state
        .pending
        .as_ref()
        .and_then(|p| p.get("id").and_then(Value::as_str))
        .is_some_and(|pid| ids.iter().any(|x| x == pid))
    {
        red_lines.push("The restore scheduled for the next start is cancelled with it.".into());
    }
    let heading = if everything {
        "Delete all restore points on the system disk?".into()
    } else {
        format!("Delete {} restore point(s)?", ids.len())
    };
    let body = red_lines.join("\n\n");
    let mut repaint = || {
        let _ = surf.present(conn, win, gc, depth);
    };
    let ok = dialogs::show_confirm_dialog(
        conn,
        screen_num,
        win,
        text,
        scale,
        pal.light,
        &ConfirmOpts {
            title: "System Protection",
            heading: &heading,
            body: &body,
            confirm_label: "Delete",
            cancel_label: "Cancel",
            danger: true,
        },
        &mut repaint,
    );
    if !ok {
        return;
    }
    if state.standalone {
        state.points.retain(|p| !ids.contains(&p.id));
        state.cfg_selected.clear();
        return;
    }
    state.spawn_worker(WorkerOp::Delete, move |_tx| {
        let c = RestoreClient::connect(None)?;
        c.delete::<fn(&str, f64, &str)>(&ids, None)
    });
}

#[allow(clippy::too_many_arguments)]
fn trigger_apply_configure(
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    gc: u32,
    depth: u8,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
    close: bool,
) {
    if state.worker_busy {
        return;
    }
    let ch = state.configure_changes();
    if ch.is_empty() || state.gate.is_some() {
        if close {
            if let Some(prev) = state.return_view.take() {
                state.view = prev;
            } else {
                state.quit = true;
            }
        }
        return;
    }
    if state.mutation_refusal().is_some() {
        if close {
            if let Some(prev) = state.return_view.take() {
                state.view = prev;
            } else {
                state.quit = true;
            }
        }
        return;
    }
    if ch.get("enabled").and_then(Value::as_bool) == Some(true) && state.points.is_empty() {
        let sys_sz = state.disk_total.saturating_sub(state.disk_free);
        let body = format!(
            "The first restore point is a full copy of the system files (about {} here); later points only store what changed.",
            names::fmt_size(Some(sys_sz), "")
        );
        let mut repaint = || {
            let _ = surf.present(conn, win, gc, depth);
        };
        let ok = dialogs::show_confirm_dialog(
            conn,
            screen_num,
            win,
            text,
            scale,
            pal.light,
            &ConfirmOpts {
                title: "System Protection",
                heading: "Turn on system protection?",
                body: &body,
                confirm_label: "Turn on",
                cancel_label: "Cancel",
                danger: true,
            },
            &mut repaint,
        );
        if !ok {
            return;
        }
    }

    if state.standalone {
        state.cfg.apply_checked(&ch);
        if close {
            if let Some(prev) = state.return_view.take() {
                state.view = prev;
            } else {
                state.quit = true;
            }
        }
        return;
    }

    state.spawn_worker(WorkerOp::Configure { close }, move |_tx| {
        let c = RestoreClient::connect(None)?;
        c.configure(&ch)
    });
}

#[allow(clippy::too_many_arguments)]
fn handle_worker_done(
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    gc: u32,
    depth: u8,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    _icons: &mut IconLoader,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
    op: WorkerOp,
    res: Result<Map<String, Value>, ServiceError>,
) {
    match op {
        WorkerOp::Create => {
            state.creating_token = None;
            state.overlay = OverlayModal::None;
            match res {
                Ok(r) => {
                    let desc = r
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let when_s = names::fmt_datetime(
                        r.get("time").and_then(Value::as_f64),
                        r.get("created").and_then(Value::as_str),
                    );
                    state.reload_data();
                    state.overlay = OverlayModal::Message {
                        title: "System Protection".into(),
                        body: "The restore point was created successfully.".into(),
                        detail: Some(format!("{desc}, {when_s}")),
                        icon: RestoreIcon::OkCircle,
                        is_error: false,
                    };
                }
                Err(e) => {
                    state.overlay = OverlayModal::Message {
                        title: names::WIZARD.into(),
                        body: e.words(),
                        detail: None,
                        icon: RestoreIcon::ErrorCircle,
                        is_error: true,
                    };
                }
            }
        }
        WorkerOp::Restore(m) => match res {
            Ok(_) => {
                let heading = format!(
                    "The restore to {} runs when the computer starts. Restart now?",
                    m.when_ui()
                );
                let mut repaint = || {
                    let _ = surf.present(conn, win, gc, depth);
                };
                let reboot = dialogs::show_confirm_dialog(
                    conn,
                    screen_num,
                    win,
                    text,
                    scale,
                    pal.light,
                    &ConfirmOpts {
                        title: names::WIZARD,
                        heading: &heading,
                        body: "Save your files and close your programs first.",
                        confirm_label: "Restart now",
                        cancel_label: "Restart later",
                        danger: true,
                    },
                    &mut repaint,
                );
                if reboot {
                    if names::gate_refusal().is_none() {
                        let _ = session::leave_session(session::Leave::Reboot);
                    }
                    state.quit = true;
                } else {
                    state.reload_data();
                    state.overlay = OverlayModal::Message {
                        title: names::WIZARD.into(),
                        body: "The restore runs at the next start of the computer. To cancel it, open System Restore again.".into(),
                        detail: None,
                        icon: RestoreIcon::History,
                        is_error: false,
                    };
                }
            }
            Err(e) => {
                state.overlay = OverlayModal::Message {
                    title: names::WIZARD.into(),
                    body: e.words(),
                    detail: None,
                    icon: RestoreIcon::ErrorCircle,
                    is_error: true,
                };
            }
        },
        WorkerOp::CancelPending => match res {
            Ok(_) => {
                state.pending_cancelled = true;
                state.reload_data();
            }
            Err(e) => {
                state.overlay = OverlayModal::Message {
                    title: names::WIZARD.into(),
                    body: e.words(),
                    detail: None,
                    icon: RestoreIcon::ErrorCircle,
                    is_error: true,
                };
            }
        },
        WorkerOp::Configure { close } => match res {
            Ok(r) => {
                if let Some(s) = r.get("settings").and_then(Value::as_object) {
                    state.cfg.apply_checked(s);
                    state.sync_configure_fields_from_cfg();
                } else {
                    state.reload_data();
                }
                if close {
                    if let Some(prev) = state.return_view.take() {
                        state.view = prev;
                    } else {
                        state.quit = true;
                    }
                }
            }
            Err(e) => {
                state.overlay = OverlayModal::Message {
                    title: names::WIZARD.into(),
                    body: e.words(),
                    detail: None,
                    icon: RestoreIcon::ErrorCircle,
                    is_error: true,
                };
            }
        },
        WorkerOp::Pin | WorkerOp::Delete => match res {
            Ok(_) => state.reload_data(),
            Err(e) => {
                state.overlay = OverlayModal::Message {
                    title: names::WIZARD.into(),
                    body: e.words(),
                    detail: None,
                    icon: RestoreIcon::ErrorCircle,
                    is_error: true,
                };
            }
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_right_click(
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    gc: u32,
    depth: u8,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    mut clipboard: Option<&mut ClipboardManager>,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
    px: i32,
    py: i32,
    root_x: i32,
    root_y: i32,
) {
    let hit = hit_test(state, px, py);
    let mut point_for_menu: Option<PointMeta> = None;

    if let Some(HitId::WizardRow(idx)) = hit {
        state.wizard_selected = Some(idx);
        point_for_menu = state.wizard_visible_points().get(idx).cloned();
    } else if let Some(HitId::ConfigRow(idx)) = hit {
        if !state.cfg_selected.contains(&idx) {
            state.cfg_selected.clear();
            state.cfg_selected.insert(idx);
            state.cfg_anchor = Some(idx);
        }
        point_for_menu = state.points.get(idx).cloned();
    }

    let mut items = Vec::new();
    if let Some(ref pt) = point_for_menu {
        items.push(MenuItem::action("scan", "Scan for affected programs"));
        items.push(MenuItem::Separator);
        if state.view == ActiveView::Configure {
            let can_mut = state.mutation_refusal().is_none() && !state.worker_busy;
            items.push(
                MenuItem::action("pin", if pt.pinned { "Unpin" } else { "Pin" })
                    .with_enabled(can_mut),
            );
            items.push(
                MenuItem::action("delete", "Delete")
                    .with_danger()
                    .with_enabled(can_mut),
            );
            items.push(MenuItem::Separator);
        }
        items.push(MenuItem::action("copy_desc", "Copy description"));
        items.push(MenuItem::action("copy_id", "Copy point ID"));
        items.push(MenuItem::Separator);
    }
    items.push(MenuItem::action("shortcuts", "Keyboard Shortcuts").with_shortcut("F1"));
    items.push(MenuItem::action("about", "About System Restore"));

    let mut repaint = || {
        let _ = surf.present(conn, win, gc, depth);
    };
    let Some(picked) = context_menu::show_context_menu_with_expose(
        conn,
        screen_num,
        text,
        icons,
        &items,
        root_x,
        root_y,
        scale,
        None,
        Some(pal.light),
        Some(&mut repaint),
    ) else {
        return;
    };

    match picked.as_str() {
        "scan" => state.open_scan_for_current(),
        "pin" => trigger_pin(state),
        "delete" => {
            let ids: Vec<String> = state
                .cfg_selected
                .iter()
                .filter_map(|&i| state.points.get(i).map(|p| p.id.clone()))
                .collect();
            trigger_delete(
                conn, screen_num, win, gc, depth, surf, text, state, pal, scale, ids, false,
            );
        }
        "copy_desc" => {
            if let (Some(pt), Some(clip)) = (point_for_menu, clipboard.as_deref_mut()) {
                clip.set_text(conn, win, pt.description);
            }
        }
        "copy_id" => {
            if let (Some(pt), Some(clip)) = (point_for_menu, clipboard.as_deref_mut()) {
                clip.set_text(conn, win, pt.id);
            }
        }
        "shortcuts" => {
            show_restore_shortcuts(conn, screen_num, win, gc, depth, surf, text, pal.light, scale);
        }
        "about" => {
            show_restore_about(conn, screen_num, win, gc, depth, surf, text, pal.light, scale);
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn show_restore_about(
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    gc: u32,
    depth: u8,
    surf: &ShmSurface,
    text: &mut TextEngine,
    light: bool,
    scale: f32,
) {
    let mut repaint = || {
        let _ = surf.present(conn, win, gc, depth);
    };
    dialogs::show_about_dialog(
        conn,
        screen_num,
        win,
        text,
        scale,
        light,
        &AboutInfo {
            app_name: "NFUA System Restore",
            version: names::VERSION,
            summary: "Restore system files and settings to an earlier point without changing personal files.",
            bullets: &[
                "Supports ext4 hard-link snapshots and btrfs @ subvolumes",
                "Boot-time restore with automatic Undo point creation",
                "Scan for affected programs and drivers before restoring",
            ],
            shortcuts: &[
                ("Enter", "Next / Finish / OK"),
                ("Esc", "Cancel / Close"),
                ("Alt+S", "Scan for affected programs"),
                ("F1", "Keyboard Shortcuts"),
            ],
            footer: "NFUA OS",
        },
        &mut repaint,
    );
}

#[allow(clippy::too_many_arguments)]
fn show_restore_shortcuts(
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    gc: u32,
    depth: u8,
    surf: &ShmSurface,
    text: &mut TextEngine,
    light: bool,
    scale: f32,
) {
    let mut repaint = || {
        let _ = surf.present(conn, win, gc, depth);
    };
    dialogs::show_shortcuts_dialog(
        conn,
        screen_num,
        win,
        text,
        scale,
        light,
        "System Restore Shortcuts",
        &[
            (
                "Navigation",
                &[
                    ("Enter / Alt+N", "Next step or confirm"),
                    ("Alt+B", "Previous step"),
                    ("Up / Down", "Select restore point"),
                    ("Home / End", "Jump to first / last point"),
                    ("Esc", "Close dialog / cancel"),
                ],
            ),
            (
                "Actions",
                &[
                    ("Alt+S", "Scan for affected programs"),
                    ("Alt+M", "Toggle Show more restore points"),
                    ("Alt+F", "Finish and schedule restore"),
                    ("Right-click", "Row context menu"),
                    ("F1", "Keyboard shortcuts"),
                ],
            ),
        ],
        &mut repaint,
    );
}

#[allow(clippy::too_many_arguments)]
fn handle_key(
    conn: &RustConnection,
    screen_num: usize,
    win: u32,
    gc: u32,
    depth: u8,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    _icons: &mut IconLoader,
    mut clipboard: Option<&mut ClipboardManager>,
    phys_keys: &PhysicalKeys,
    state: &mut AppState,
    pal: &Palette,
    scale: f32,
    detail: u8,
    mods: KeyButMask,
) {
    let shift = mods.contains(KeyButMask::SHIFT);
    let ctrl = mods.contains(KeyButMask::CONTROL);
    let alt = mods.contains(KeyButMask::MOD1);
    let sym = phys_keys.shifted_keysym(detail, shift);
    let base_sym = phys_keys.group0_keysym(detail);

    if state.is_overlay_active() {
        if sym == XK_ESCAPE {
            handle_window_close(state);
        } else if (sym == XK_RETURN || sym == XK_KP_ENTER)
            && matches!(state.overlay, OverlayModal::Message { .. })
        {
            state.overlay = OverlayModal::None;
        }
        return;
    }

    if sym == XK_F1 {
        show_restore_shortcuts(conn, screen_num, win, gc, depth, surf, text, pal.light, scale);
        return;
    }

    if sym == XK_ESCAPE {
        handle_window_close(state);
        return;
    }

    // CreateDialog text editing
    if state.view == ActiveView::Create && state.create_focused {
        if ctrl && (base_sym == b'a' as u32 || base_sym == b'A' as u32) {
            state.create_select_all = true;
            return;
        }
        if ctrl && (base_sym == b'v' as u32 || base_sym == b'V' as u32) {
            if let Some(clip) = clipboard.as_deref_mut() {
                if let Some(pasted) = clip.read_text(conn, win, false, Duration::from_millis(200)) {
                    let clean: String = pasted
                        .chars()
                        .filter(|c| !c.is_control())
                        .collect();
                    insert_into_create(state, &clean);
                }
            }
            return;
        }
        match sym {
            XK_RETURN | XK_KP_ENTER => {
                trigger_create(state);
                return;
            }
            XK_BACKSPACE => {
                if state.create_select_all {
                    state.create_desc.clear();
                    state.create_cursor = 0;
                    state.create_select_all = false;
                } else if state.create_cursor > 0 {
                    let mut chars: Vec<char> = state.create_desc.chars().collect();
                    chars.remove(state.create_cursor - 1);
                    state.create_desc = chars.into_iter().collect();
                    state.create_cursor -= 1;
                }
                return;
            }
            XK_DELETE => {
                if state.create_select_all {
                    state.create_desc.clear();
                    state.create_cursor = 0;
                    state.create_select_all = false;
                } else {
                    let mut chars: Vec<char> = state.create_desc.chars().collect();
                    if state.create_cursor < chars.len() {
                        chars.remove(state.create_cursor);
                        state.create_desc = chars.into_iter().collect();
                    }
                }
                return;
            }
            XK_LEFT => {
                state.create_select_all = false;
                state.create_cursor = state.create_cursor.saturating_sub(1);
                return;
            }
            XK_RIGHT => {
                state.create_select_all = false;
                let len = state.create_desc.chars().count();
                state.create_cursor = (state.create_cursor + 1).min(len);
                return;
            }
            XK_HOME => {
                state.create_select_all = false;
                state.create_cursor = 0;
                return;
            }
            XK_END => {
                state.create_select_all = false;
                state.create_cursor = state.create_desc.chars().count();
                return;
            }
            _ => {
                if !ctrl && !alt {
                    // The active layout group's character (Ukrainian letters, apostrophe, ...),
                    // not the group-0 keysym, which only ever typed Latin letters.
                    if let Some(ch) = crate::typing::typed_char(conn, detail, mods, state.level3_mask) {
                        insert_into_create(state, &ch.to_string());
                        return;
                    }
                }
            }
        }
    }

    // Alt access keys + navigation across views
    if alt {
        match base_sym {
            x if x == b'n' as u32 => {
                state.go_wizard_next();
                return;
            }
            x if x == b'b' as u32 => {
                state.go_wizard_back();
                return;
            }
            x if x == b's' as u32 => {
                state.open_scan_for_current();
                return;
            }
            x if x == b'm' as u32 && state.view == ActiveView::WizardList => {
                state.show_more = !state.show_more;
                return;
            }
            x if x == b'f' as u32 && state.view == ActiveView::WizardConfirm => {
                trigger_finish(
                    conn, screen_num, win, gc, depth, surf, text, state, pal, scale,
                );
                return;
            }
            _ => {}
        }
    }

    match state.view {
        ActiveView::WizardWelcome => match sym {
            XK_RETURN | XK_KP_ENTER => state.go_wizard_next(),
            XK_UP | XK_DOWN if state.undo_point().is_some() => {
                state.undo_selected = !state.undo_selected;
            }
            _ => {}
        },
        ActiveView::WizardList => {
            let len = state.wizard_visible_points().len();
            match sym {
                XK_RETURN | XK_KP_ENTER => state.go_wizard_next(),
                XK_UP if len > 0 => {
                    let cur = state.wizard_selected.unwrap_or(0);
                    let nxt = cur.saturating_sub(1);
                    state.wizard_selected = Some(nxt);
                    state.ensure_wizard_selection_visible();
                }
                XK_DOWN if len > 0 => {
                    let cur = state.wizard_selected.unwrap_or(0);
                    let nxt = (cur + 1).min(len - 1);
                    state.wizard_selected = Some(nxt);
                    state.ensure_wizard_selection_visible();
                }
                XK_HOME if len > 0 => {
                    state.wizard_selected = Some(0);
                    state.wizard_scroll = 0;
                }
                XK_END if len > 0 => {
                    state.wizard_selected = Some(len - 1);
                    state.ensure_wizard_selection_visible();
                }
                XK_PAGE_UP if len > 0 => {
                    let cur = state.wizard_selected.unwrap_or(0);
                    state.wizard_selected = Some(cur.saturating_sub(5));
                    state.ensure_wizard_selection_visible();
                }
                XK_PAGE_DOWN if len > 0 => {
                    let cur = state.wizard_selected.unwrap_or(0);
                    state.wizard_selected = Some((cur + 5).min(len - 1));
                    state.ensure_wizard_selection_visible();
                }
                XK_SPACE if state.points.len() > SHORT_LIST => {
                    state.show_more = !state.show_more;
                }
                _ => {}
            }
        }
        ActiveView::WizardConfirm => {
            if sym == XK_RETURN || sym == XK_KP_ENTER {
                trigger_finish(
                    conn, screen_num, win, gc, depth, surf, text, state, pal, scale,
                );
            }
        }
        ActiveView::Configure => {
            if let Some(spin) = state.cfg_focus_spin {
                match sym {
                    XK_UP => {
                        if spin == 0 {
                            state.cfg_max_pct = (state.cfg_max_pct + 1).clamp(0, 90);
                        } else {
                            state.cfg_keep = (state.cfg_keep + 1).clamp(1, 100);
                        }
                        return;
                    }
                    XK_DOWN => {
                        if spin == 0 {
                            state.cfg_max_pct = (state.cfg_max_pct - 1).clamp(0, 90);
                        } else {
                            state.cfg_keep = (state.cfg_keep - 1).clamp(1, 100);
                        }
                        return;
                    }
                    XK_TAB => {
                        state.cfg_focus_spin = Some(1 - spin);
                        return;
                    }
                    _ => {}
                }
            }
            if sym == XK_RETURN || sym == XK_KP_ENTER {
                trigger_apply_configure(
                    conn, screen_num, win, gc, depth, surf, text, state, pal, scale, true,
                );
            }
        }
        ActiveView::Scan => {
            if sym == XK_RETURN || sym == XK_KP_ENTER {
                if let Some(prev) = state.return_view.take() {
                    state.view = prev;
                } else {
                    state.quit = true;
                }
            }
        }
        ActiveView::Result => {
            if sym == XK_RETURN || sym == XK_KP_ENTER {
                state.quit = true;
            }
        }
        ActiveView::Create => {}
    }
}

fn insert_into_create(state: &mut AppState, s: &str) {
    if state.create_select_all {
        state.create_desc.clear();
        state.create_cursor = 0;
        state.create_select_all = false;
    }
    let mut chars: Vec<char> = state.create_desc.chars().collect();
    for ch in s.chars() {
        if chars.len() >= names::DESC_MAX {
            break;
        }
        chars.insert(state.create_cursor, ch);
        state.create_cursor += 1;
    }
    state.create_desc = chars.into_iter().collect();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn demo_state(view: ActiveView) -> AppState {
        let root = env::temp_dir().join(format!("nfua-restore-ui-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&root);
        let ctx = Ctx {
            root: root.to_string_lossy().into_owned(),
            proc_dir: root.join("proc").to_string_lossy().into_owned(),
            uname_override: Some("6.8.0-50-generic".into()),
            disk_override: Some((100 * names::GB, 50 * names::GB)),
        };
        AppState::new(ctx, view, true, Some(false))
    }

    #[test]
    fn test_every_view_renders_on_tiny_windows_without_panicking() {
        let Some(mut text) = TextEngine::new(None) else {
            eprintln!("no usable font: skipped");
            return;
        };
        let mut icons = IconLoader::new();
        let cache = ThemeCache::new();
        let views = [
            ActiveView::WizardWelcome,
            ActiveView::WizardList,
            ActiveView::WizardConfirm,
            ActiveView::Create,
            ActiveView::Configure,
            ActiveView::Scan,
            ActiveView::Result,
        ];
        for light in [false, true] {
            let pal = Palette::from_snapshot(cache.snapshot(), Some(light));
            for &(w, h) in &[(1u32, 1u32), (24, 18), (120, 90), (300, 160), (1240, 940)] {
                for scale in [1.0f32, 2.0] {
                    for view in views {
                        let mut st = demo_state(view);
                        st.create_focused = true;
                        let mut surf = ShmSurface::new_offscreen(w, h);
                        render_app(&mut surf, &mut text, &mut icons, &mut st, &pal, scale, true);
                        // The message box overlay (clamped height) on the same tiny surface.
                        st.overlay = OverlayModal::Message {
                            title: "System Restore".into(),
                            body: "A long body text that has to wrap over several lines.".into(),
                            detail: Some("Detail line".into()),
                            icon: RestoreIcon::History,
                            is_error: false,
                        };
                        render_app(&mut surf, &mut text, &mut icons, &mut st, &pal, scale, true);
                        st.overlay = OverlayModal::Progress {
                            title: "System Restore".into(),
                            words: "Working".into(),
                            note: "Copying".into(),
                            percent: Some(150.0),
                            token: None,
                            stopping: false,
                        };
                        render_app(&mut surf, &mut text, &mut icons, &mut st, &pal, scale, true);
                    }
                }
            }
        }
    }

    #[test]
    fn test_loop_sleeps_without_timeout_when_idle() {
        assert_eq!(loop_timeout_ms(false, None, None), -1, "idle: no wakeups at all");
        assert_eq!(loop_timeout_ms(true, None, None), 25);
        assert_eq!(loop_timeout_ms(false, Some(Duration::from_millis(400)), None), 400);
        assert_eq!(
            loop_timeout_ms(true, Some(Duration::from_millis(5)), Some(Duration::from_millis(500))),
            5,
            "earliest deadline wins"
        );
        assert_eq!(loop_timeout_ms(false, Some(Duration::ZERO), None), 1, "never a 0 ms spin");
        assert_eq!(poll_timeout_ms(Duration::from_micros(1001)), 2);
        assert_eq!(poll_timeout_ms(Duration::from_secs(u64::MAX / 4)), i32::MAX);
    }

    #[test]
    fn test_scan_display_notes_keeps_situational_warnings() {
        let notes: Vec<String> = [
            "general 1",
            "general 2",
            "restarts twice",
            "undo point first",
            "kernel not in the point",
            "package list unreadable",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            scan_display_notes(&notes),
            vec!["general 1", "general 2", "kernel not in the point", "package list unreadable"]
        );
        // The usual four notes still show only the two general ones (parity).
        assert_eq!(scan_display_notes(&notes[..4]), vec!["general 1", "general 2"]);
        assert!(scan_display_notes(&[]).is_empty());
    }

    #[test]
    fn test_grown_height_only_grows_and_caps_at_screen() {
        assert_eq!(grown_height(0, 940, 2160), None, "no requirement");
        assert_eq!(grown_height(900, 940, 2160), None, "already tall enough");
        assert_eq!(grown_height(940, 940, 2160), None);
        assert_eq!(grown_height(1060, 940, 2160), Some(1060));
        assert_eq!(grown_height(5000, 940, 2160), Some(2160), "capped at the screen");
        assert_eq!(grown_height(-5, 940, 2160), None);
    }

    #[test]
    fn test_wizard_keyboard_selection_scrolls_into_view() {
        let mut st = demo_state(ActiveView::WizardList);
        st.show_more = true;
        st.wizard_vis_rows = 3;
        st.wizard_scroll = 0;
        st.wizard_selected = Some(5);
        st.ensure_wizard_selection_visible();
        assert_eq!(st.wizard_scroll, 3, "row 5 is the last of rows 3..=5");
        st.wizard_selected = Some(1);
        st.ensure_wizard_selection_visible();
        assert_eq!(st.wizard_scroll, 1, "scrolls back up to a row above the view");
        st.wizard_selected = Some(2);
        st.ensure_wizard_selection_visible();
        assert_eq!(st.wizard_scroll, 1, "already visible: no jump");
    }

    #[test]
    fn test_wheel_scrolls_scan_tables_within_range() {
        let mut st = demo_state(ActiveView::WizardList);
        st.view = ActiveView::Scan;
        let body = Rect::new(10, 100, 300, 60);
        st.scan_tables = vec![(0, body), (1, Rect::new(10, 300, 300, 60))];
        let sb = VScrollbar::from_counts(296, 100, 14, 60, 2, 5, 0, 10, 14).expect("scrollable");
        assert_eq!(sb.max_scroll, 3);
        st.sbs = vec![(SbTarget::Scan(0), sb)];

        assert!(handle_wheel(&mut st, 50, 120, -1), "wheel down over the table scrolls it");
        assert_eq!(st.scan_scroll[0], 1);
        for _ in 0..10 {
            handle_wheel(&mut st, 50, 120, -1);
        }
        assert_eq!(st.scan_scroll[0], 3, "stops at the last row");
        assert!(handle_wheel(&mut st, 50, 120, 1));
        assert_eq!(st.scan_scroll[0], 2, "wheel up scrolls back");
        assert!(!handle_wheel(&mut st, 50, 320, -1), "table 1 fits: nothing to scroll");
        assert_eq!(st.scan_scroll[1], 0);
        assert!(!handle_wheel(&mut st, 500, 500, -1), "outside every table");
    }
}
