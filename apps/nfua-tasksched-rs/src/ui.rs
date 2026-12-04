//! Modern native X11 Rust Task Scheduler UI (`nfua-tasksched-rs`).
//!
//! Layout:
//! - Clean Top Header Bar: title + live Active/Disabled/Failed summary pills,
//!   rounded live search box, filter chips (`All` | `My Tasks` | `System Timers` | `Cron` | `At Login`),
//!   primary `+ New Task` pill button, `Refresh`, inspector toggle, and overflow menu.
//! - Main Task Card List (`62 lpx` cards) with status dot, source badge, human-readable
//!   schedule & relative next-run countdown, last-run result badge, inline `Run`/`Stop`
//!   pill button, and inline pill Enable/Disable toggle switch.
//! - Resizable Right-Hand Inspector Drawer with `Details` & `History` tabs, full command
//!   code block, schedule directives, next/last run cards, editability badge, and action bar.
//! - Preserves 100% of backend, IPC (`STATUS`/`SELECT`/`CREATE`/`ACTION`/`SET`/`DO`/`PING`/`QUIT`),
//!   Computer Management `--embed-into`, `--shot` / `--shot-create`, and `CLAUDE*` guards.

use crate::dialogs::{self, BtnKind, Rect, TaskDialogOutcome, TaskDialogState, TextField};
use crate::model::{self, Changes, HistoryRow, OverviewRun, OverviewSummary, Snapshot, Task, Tools};
use crate::sched;
use crate::theme_ts::{self, GlyphKind, Rgb, TsPalette};
use crate::units::{self, TaskSpec};
use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::config::{self, ConfigStore};
use nfua_common_rs::context_menu::{show_context_menu_with_expose, MenuItem, MenuMark};
use nfua_common_rs::dialogs::{self as common_dialogs, AboutInfo, ConfirmOpts};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, InstanceLock, LineServer};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    self, PhysicalKeys, ShmSurface, XK_DELETE, XK_DOWN, XK_ESCAPE, XK_RETURN, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::{ThemeCache, ThemeMode, ThemeTarget};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use std::env;
use std::io::{self, BufRead, Write};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    BackPixmap, ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt, CreateGCAux,
    CreateWindowAux, EventMask, Gravity, KeyButMask, PropMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

const TITLE: &str = "Task Scheduler";
const XK_F5: u32 = 0xffc2;
/// One wheel notch scrolls three 20 lpx lines (the shell's 3-lines-per-notch setting);
/// one line per notch needed ~150 notches to get through a 44-task list.
const WHEEL_STEP_LPX: i32 = 60;
const XK_KP_ENTER: u32 = 0xff8d;

#[derive(Debug, Clone)]
pub struct EmbedSpec {
    pub slot: u32,
    pub top: u32,
}

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub select: Option<String>,
    pub create: Option<TaskSpec>,
    pub embed: Option<EmbedSpec>,
    pub standalone: bool,
    pub theme_override: Option<String>,
    pub shot_path: Option<PathBuf>,
    pub shot_create_path: Option<PathBuf>,
}

pub fn build_keys() -> KeyTable {
    let mut keys = KeyTable::new();
    keys.insert(
        "theme",
        KeySpec::word(
            "follow",
            &["follow", "dark", "light"],
            "Theme: follow the shell (apps key), or pin Dark / Light",
        ),
    );
    keys.insert(
        "actions_pane",
        KeySpec::bool(true, "Inspector drawer on the right"),
    );
    keys.insert(
        "refresh",
        KeySpec::Action {
            help: "read every task again (Refresh)".to_string(),
        },
    );
    keys
}

pub fn default_settings() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("theme".to_string(), json!("follow"));
    m.insert("actions_pane".to_string(), json!(true));
    m
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NavNode {
    Root,
    Library,
    Folder(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskFilter {
    All,
    MyTasks,
    SystemTimers,
    Cron,
    AtLogin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusFilter {
    Active,
    Disabled,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragState {
    None,
    InspectorSplit,
    ListScroll { grab_off: i32 },
    InspectorScroll { grab_off: i32 },
}

#[derive(Default)]
struct LayoutHits {
    // Header Row 1
    status_pills: Vec<(StatusFilter, Rect)>,
    new_task_btn: Rect,
    refresh_btn: Rect,
    inspector_btn: Rect,
    more_btn: Rect,
    // Header Row 2
    filter_chips: Vec<(TaskFilter, Rect)>,
    search_rect: Rect,
    search_clear_btn: Rect,
    // Main list
    list_rect: Rect,
    list_vscroll: Option<VScrollbar>,
    task_cards: Vec<(String, Rect)>,
    card_toggle_btns: Vec<(String, bool, Rect)>, // (task_id, currently_enabled, rect)
    card_run_btns: Vec<(String, bool, Rect)>,    // (task_id, currently_running, rect)
    clear_filters_btn: Rect,
    // Inspector drawer
    inspector_split: Rect,
    inspector_rect: Rect,
    inspector_vscroll: Option<VScrollbar>,
    inspector_tabs: Vec<(usize, Rect)>, // 0=Details, 1=History
    inspector_actions: Vec<(String, Rect, bool)>,
    recent_run_rows: Vec<(String, Rect)>,
}

pub fn task_is_failed(t: &Task) -> bool {
    if t.running {
        return false;
    }
    if let Some(c) = t.last_code {
        if c != 0 && c != 0x41301 && c != 0x41303 {
            return true;
        }
    }
    let low = t.last_result.to_ascii_lowercase();
    low.starts_with("exit code")
        || low.starts_with("failed")
        || low.contains("terminated")
        || low.contains("ended by a signal")
        || low.contains("started too often")
}

fn format_relative_next(next_run: Option<f64>) -> Option<String> {
    let ts = next_run?;
    if ts <= 0.0 {
        return None;
    }
    let diff = ts - sched::now_epoch();
    if diff <= -60.0 {
        return Some(sched::format_datetime(Some(ts)));
    }
    if diff < 60.0 {
        return Some("in <1m".to_string());
    }
    let total_mins = (diff / 60.0).floor() as i64;
    let days = total_mins / (60 * 24);
    let hours = (total_mins / 60) % 24;
    let mins = total_mins % 60;
    if days > 30 {
        return Some(sched::format_date(ts));
    }
    if days > 0 {
        if hours > 0 {
            Some(format!("in {days}d {hours}h"))
        } else {
            Some(format!("in {days}d"))
        }
    } else if hours > 0 {
        if mins > 0 {
            Some(format!("in {hours}h {mins}m"))
        } else {
            Some(format!("in {hours}h"))
        }
    } else {
        Some(format!("in {mins}m"))
    }
}

/// Header line of a History card: `Category · time (Info #102 c133b681)`; the
/// parenthesised part only lists what is known and is left out when empty.
fn history_meta(row: &HistoryRow) -> String {
    let mut extra: Vec<String> = Vec::new();
    if !row.op.is_empty() {
        extra.push(row.op.clone());
    }
    if row.event_id > 0 {
        extra.push(format!("#{}", row.event_id));
    }
    if !row.correlation.is_empty() {
        extra.push(row.correlation.clone());
    }
    let when = sched::format_datetime(Some(row.time));
    if extra.is_empty() {
        format!("{} · {when}", row.category)
    } else {
        format!("{} · {when} ({})", row.category, extra.join(" "))
    }
}

fn source_badge(t: &Task, pal: &TsPalette) -> (&'static str, Rgb, Rgb) {
    if t.owned {
        ("My Task", pal.accent_soft, pal.accent)
    } else if t.kind == "timer" && t.scope == "user" {
        ("User Timer", pal.cyan_bg, pal.cyan_fg)
    } else if t.kind == "timer" {
        ("Systemd", pal.muted_bg, pal.text_dim)
    } else if t.kind == "cron" {
        ("Cron", pal.amber_bg, pal.amber_fg)
    } else {
        ("Login", pal.violet_bg, pal.violet_fg)
    }
}

fn editability_badge(t: &Task, pal: &TsPalette) -> (&'static str, Rgb, Rgb) {
    if t.owned {
        ("Editable · My Task", pal.emerald_bg, pal.emerald_fg)
    } else if t.kind == "timer" && t.scope == "system" {
        if t.has_op("change") {
            ("System Timer · Drop-in (Polkit)", pal.amber_bg, pal.amber_fg)
        } else {
            ("Read-only System Timer", pal.muted_bg, pal.muted_fg)
        }
    } else if t.kind == "timer" {
        ("User Timer · Drop-in Editable", pal.cyan_bg, pal.cyan_fg)
    } else if t.kind == "cron" && t.has_op("change") {
        if t.admin {
            ("System Cron · Editable (Polkit)", pal.amber_bg, pal.amber_fg)
        } else {
            ("User Cron · Editable", pal.amber_bg, pal.amber_fg)
        }
    } else if t.kind == "cron" {
        ("Read-only Cron", pal.muted_bg, pal.muted_fg)
    } else {
        ("At Login · Managed by NFUA Startup", pal.violet_bg, pal.violet_fg)
    }
}

fn trigger_type_label(t: &Task) -> &'static str {
    if t.kind == "cron" {
        return "Cron schedule";
    }
    if t.kind == "logon" {
        return "XDG Autostart (Login)";
    }
    let has_cal = t.triggers.iter().any(|(_, r)| r.contains("OnCalendar"));
    let has_boot = t.triggers.iter().any(|(_, r)| r.contains("OnBoot"));
    let has_startup = t.triggers.iter().any(|(_, r)| r.contains("OnStartup"));
    match (has_cal, has_boot, has_startup) {
        (true, false, false) => "Calendar timer (OnCalendar)",
        (false, true, false) => "Boot monotonic timer (OnBootSec)",
        (false, false, true) => "Login monotonic timer (OnStartupSec)",
        (true, _, _) => "Calendar + Monotonic timer",
        _ => "Systemd timer",
    }
}

fn filter_for_task(t: &Task) -> TaskFilter {
    if t.owned || t.folder.is_empty() {
        TaskFilter::MyTasks
    } else if t.kind == "timer" {
        TaskFilter::SystemTimers
    } else if t.kind == "cron" || t.folder == "Cron" {
        TaskFilter::Cron
    } else {
        TaskFilter::AtLogin
    }
}

pub struct AppState {
    pub tools: Tools,
    pub changes: Changes,
    pub cfg: ConfigStore,
    pub theme_cache: ThemeCache,
    pub theme_override: Option<String>,
    pub scale: f32,
    pub width: i32,
    pub height: i32,
    pub embedded: bool,
    pub show_actions: bool,
    pub nav: NavNode,
    pub filter: TaskFilter,
    pub status_filter: Option<StatusFilter>,
    pub search: TextField,
    pub search_focused: bool,
    pub selected_task_id: Option<String>,
    pub inspector_tab: usize, // 0=Details, 1=History
    pub inspector_w: i32,
    /// Height of the card list as last rendered (0 before the first frame).
    pub list_view_h: i32,
    pub list_scroll_y: i32,
    pub inspector_scroll_y: i32,
    pub snap: Snapshot,
    pub runs: Vec<OverviewRun>,
    pub summary: OverviewSummary,
    pub history_for: Option<String>,
    pub history_rows: Option<Vec<HistoryRow>>,
    pub scans: usize,
    pub events: usize,
    pub hover_pt: Option<(i32, i32)>,
    pub drag: DragState,
    pub last_click: Option<(String, Instant)>,
    pub next_wake: Option<Instant>,
    pub pending_rescan_at: Option<Instant>,
    pub quit: bool,
}

impl AppState {
    pub fn new(opts: &RunOptions, scale: f32, width: i32, height: i32) -> Self {
        let tools = Tools::new();
        let changes = Changes::new(tools.clone());
        let cfg = ConfigStore::new(model::settings_path(), default_settings());
        let theme_cache = ThemeCache::new();
        let show_actions = cfg
            .data
            .get("actions_pane")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        let st_disk = config::read(&model::state_path());
        let mut inspector_w = theme_ts::px(350, scale);
        if let Some(w) = st_disk.get("inspector_w").and_then(Value::as_i64) {
            if (220..2000).contains(&w) {
                inspector_w = w as i32;
            }
        }

        let snap = model::scan(&tools);
        let (runs, summary) = model::overview(&tools, &snap, 24 * 3600);
        let next_wake = compute_next_wake(&snap);

        let mut app = Self {
            tools,
            changes,
            cfg,
            theme_cache,
            theme_override: opts.theme_override.clone(),
            scale,
            width,
            height,
            embedded: opts.embed.is_some(),
            show_actions,
            nav: NavNode::Root,
            filter: TaskFilter::All,
            status_filter: None,
            search: TextField::new("", false),
            search_focused: false,
            selected_task_id: None,
            inspector_tab: 0,
            inspector_w,
            list_view_h: 0,
            list_scroll_y: 0,
            inspector_scroll_y: 0,
            snap,
            runs,
            summary,
            history_for: None,
            history_rows: None,
            scans: 1,
            events: 0,
            hover_pt: None,
            drag: DragState::None,
            last_click: None,
            next_wake,
            pending_rescan_at: None,
            quit: false,
        };
        let list = app.visible_tasks();
        app.selected_task_id = list.first().map(|t| t.id.clone());
        app
    }

    pub fn effective_mode(&self) -> ThemeMode {
        if let Some(ref ov) = self.theme_override {
            if let Some(m) = ThemeMode::from_str_opt(ov) {
                return m;
            }
        }
        let pin = self
            .cfg
            .data
            .get("theme")
            .and_then(Value::as_str)
            .unwrap_or("follow");
        match pin {
            "dark" => ThemeMode::Dark,
            "light" => ThemeMode::Light,
            _ => self.theme_cache.snapshot().mode(ThemeTarget::Apps),
        }
    }

    pub fn palette(&self) -> TsPalette {
        TsPalette::for_mode(self.effective_mode(), &self.theme_cache.snapshot().accent)
    }

    pub fn summary_counts(&self) -> (usize, usize, usize) {
        let mut active = 0usize;
        let mut disabled = 0usize;
        let mut failed = 0usize;
        for t in &self.snap.tasks {
            if task_is_failed(t) {
                failed += 1;
            }
            if t.enabled {
                active += 1;
            } else {
                disabled += 1;
            }
        }
        (active, disabled, failed)
    }

    pub fn rescan(&mut self) {
        let keep = self.selected_task_id.clone();
        self.snap = model::scan(&self.tools);
        let (runs, summ) = model::overview(&self.tools, &self.snap, 24 * 3600);
        self.runs = runs;
        self.summary = summ;
        self.scans += 1;
        self.next_wake = compute_next_wake(&self.snap);
        self.history_for = None;
        self.history_rows = None;

        let list = self.visible_tasks();
        if let Some(ref k) = keep {
            if list.iter().any(|t| &t.id == k) {
                self.selected_task_id = Some(k.clone());
            } else {
                self.selected_task_id = list.first().map(|t| t.id.clone());
            }
        } else {
            self.selected_task_id = list.first().map(|t| t.id.clone());
        }
        self.ensure_history_if_needed();
    }

    pub fn current_task(&self) -> Option<&Task> {
        let id = self.selected_task_id.as_deref()?;
        self.snap.get(id)
    }

    pub fn visible_tasks(&self) -> Vec<&Task> {
        let q = self.search.value.trim().to_ascii_lowercase();
        let matches_filter = |t: &&Task| -> bool {
            let cat_ok = match self.filter {
                TaskFilter::All => true,
                TaskFilter::MyTasks => t.owned || t.folder.is_empty(),
                TaskFilter::SystemTimers => t.kind == "timer" && !t.owned,
                TaskFilter::Cron => t.kind == "cron" || t.folder == "Cron",
                TaskFilter::AtLogin => t.kind == "logon" || t.folder == "At log on",
            };
            if !cat_ok {
                return false;
            }
            if let Some(sf) = self.status_filter {
                let st_ok = match sf {
                    StatusFilter::Active => t.enabled && !task_is_failed(t),
                    StatusFilter::Disabled => !t.enabled,
                    StatusFilter::Failed => task_is_failed(t),
                };
                if !st_ok {
                    return false;
                }
            }
            if !q.is_empty() {
                let in_name = t.name.to_ascii_lowercase().contains(&q);
                let in_unit = t.unit.to_ascii_lowercase().contains(&q);
                let in_desc = t.description.to_ascii_lowercase().contains(&q);
                let in_trig = t.trigger_text().to_ascii_lowercase().contains(&q);
                let in_raw = t.raw.to_ascii_lowercase().contains(&q);
                let in_act = t
                    .actions
                    .iter()
                    .any(|a| units::action_text(a).to_ascii_lowercase().contains(&q));
                if !(in_name || in_unit || in_desc || in_trig || in_raw || in_act) {
                    return false;
                }
            }
            true
        };

        let filtered: Vec<&Task> = self.snap.tasks.iter().filter(matches_filter).collect();
        // Order: running -> failed -> enabled timers via model::active_order -> other enabled -> disabled
        let mut running: Vec<&Task> = Vec::new();
        let mut failed: Vec<&Task> = Vec::new();
        let mut active_timers: Vec<&Task> = Vec::new();
        let mut other_enabled: Vec<&Task> = Vec::new();
        let mut disabled: Vec<&Task> = Vec::new();

        for t in filtered {
            if t.running {
                running.push(t);
            } else if task_is_failed(t) {
                failed.push(t);
            } else if t.enabled && t.kind == "timer" {
                active_timers.push(t);
            } else if t.enabled {
                other_enabled.push(t);
            } else {
                disabled.push(t);
            }
        }
        let sort_alpha = |v: &mut Vec<&Task>| {
            v.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        };
        sort_alpha(&mut running);
        sort_alpha(&mut failed);
        let ordered_timers = model::active_order(active_timers);
        sort_alpha(&mut other_enabled);
        sort_alpha(&mut disabled);

        let mut out = Vec::with_capacity(
            running.len() + failed.len() + ordered_timers.len() + other_enabled.len() + disabled.len(),
        );
        out.extend(running);
        out.extend(failed);
        out.extend(ordered_timers);
        out.extend(other_enabled);
        out.extend(disabled);
        out
    }

    pub fn select_filter(&mut self, filter: TaskFilter) {
        self.filter = filter;
        self.nav = match filter {
            TaskFilter::All => NavNode::Root,
            TaskFilter::MyTasks => NavNode::Library,
            TaskFilter::SystemTimers => NavNode::Folder("System timers".to_string()),
            TaskFilter::Cron => NavNode::Folder("Cron".to_string()),
            TaskFilter::AtLogin => NavNode::Folder("At log on".to_string()),
        };
        self.list_scroll_y = 0;
        self.inspector_scroll_y = 0;
        self.history_for = None;
        let list = self.visible_tasks();
        if !list
            .iter()
            .any(|t| Some(t.id.as_str()) == self.selected_task_id.as_deref())
        {
            self.selected_task_id = list.first().map(|t| t.id.clone());
        }
        self.ensure_history_if_needed();
    }

    pub fn select_nav(&mut self, node: NavNode) {
        self.nav = node.clone();
        self.filter = match &node {
            NavNode::Root => TaskFilter::All,
            NavNode::Library => TaskFilter::MyTasks,
            NavNode::Folder(f) => match f.as_str() {
                "Cron" => TaskFilter::Cron,
                "At log on" => TaskFilter::AtLogin,
                _ => TaskFilter::SystemTimers,
            },
        };
        self.list_scroll_y = 0;
        self.inspector_scroll_y = 0;
        self.history_for = None;
        let list = self.visible_tasks();
        self.selected_task_id = list.first().map(|t| t.id.clone());
        self.ensure_history_if_needed();
    }

    pub fn select_task_by_id(&mut self, tid: &str) -> bool {
        let Some(t) = self.snap.get(tid).cloned() else {
            return false;
        };
        self.nav = if t.folder.is_empty() {
            NavNode::Library
        } else {
            NavNode::Folder(t.folder.clone())
        };
        let target_filter = filter_for_task(&t);
        if self.filter != TaskFilter::All && self.filter != target_filter {
            self.filter = target_filter;
        }
        self.status_filter = None;
        self.selected_task_id = Some(t.id.clone());
        self.inspector_scroll_y = 0;
        self.history_for = None;
        self.ensure_history_if_needed();
        self.scroll_selected_into_view();
        true
    }

    fn scroll_selected_into_view(&mut self) {
        let Some(ref sel) = self.selected_task_id else {
            return;
        };
        let list = self.visible_tasks();
        let Some(idx) = list.iter().position(|t| &t.id == sel) else {
            return;
        };
        // Same geometry as `render_task_cards` (pad 12, card 62, gap 8 lpx).
        let pad = theme_ts::px(12, self.scale);
        let card_h = theme_ts::px(62, self.scale);
        let stride = card_h + theme_ts::px(8, self.scale);
        let view_h = if self.list_view_h > 0 {
            self.list_view_h
        } else {
            (self.height - theme_ts::px(140, self.scale)).max(stride)
        };
        self.list_scroll_y = scroll_to_show(self.list_scroll_y, idx, pad, card_h, stride, view_h);
    }

    pub fn ensure_history_if_needed(&mut self) {
        if self.inspector_tab != 1 {
            return;
        }
        let Some(t) = self.current_task().cloned() else {
            self.history_for = None;
            self.history_rows = None;
            return;
        };
        if self.history_for.as_deref() == Some(&t.id) {
            return;
        }
        self.history_for = Some(t.id.clone());
        self.history_rows = model::history(&self.tools, &t, 300);
    }

    pub fn allowed(&self, key: &str, t: Option<&Task>) -> bool {
        if matches!(key, "basic" | "create" | "refresh" | "help") {
            return true;
        }
        let Some(task) = t else {
            return false;
        };
        match key {
            "properties" => true,
            "run" => task.has_op("run") && !task.running,
            "end" => task.has_op("end") && task.running,
            "enable" => task.has_op("enable") && !task.enabled,
            "disable" => task.has_op("disable") && task.enabled,
            other => task.has_op(other),
        }
    }

    pub fn status_json(&self) -> Map<String, Value> {
        let mut st = Map::new();
        st.insert("visible".into(), json!(true));
        st.insert("scans".into(), json!(self.scans));
        st.insert("events".into(), json!(self.events));
        st.insert(
            "folder".into(),
            match &self.nav {
                NavNode::Root => Value::Null,
                NavNode::Library => json!("Task Scheduler Library"),
                NavNode::Folder(f) => json!(f),
            },
        );
        st.insert(
            "selected".into(),
            match &self.selected_task_id {
                Some(id) => json!(id),
                None => Value::Null,
            },
        );
        st.insert("counts".into(), Value::Object(self.snap.counts()));
        st.insert("errors".into(), json!(self.snap.errors));
        st.insert("dialogs".into(), json!([]));
        st.insert("actions_pane".into(), json!(self.show_actions));
        let mut tf = nfua_common_rs::theme::status_fields(ThemeTarget::Apps);
        let eff = self.effective_mode();
        tf.insert("theme".into(), json!(eff.as_str()));
        tf.insert("mode".into(), json!(eff.as_str()));
        tf.insert("has_light".into(), json!(true));
        for (k, v) in tf {
            st.insert(k, v);
        }
        st
    }

    pub fn set_theme(&mut self, which: &str) {
        self.theme_override = None;
        let mut m = Map::new();
        m.insert("theme".into(), json!(which));
        let _ = self.cfg.change(&m);
    }

    pub fn set_actions_pane(&mut self, on: bool, save: bool) {
        self.show_actions = on;
        if save && !self.embedded {
            let mut m = Map::new();
            m.insert("actions_pane".into(), json!(on));
            let _ = self.cfg.change(&m);
        }
    }

    fn save_splitters(&self) {
        if self.embedded {
            return;
        }
        let mut patch = Map::new();
        patch.insert("inspector_w".into(), json!(self.inspector_w));
        let _ = config::merge_write(&model::state_path(), &patch, &[], false);
    }
}

/// List scroll offset that shows card `idx` fully (with its outer padding), moving as
/// little as possible. The old estimate ignored the top padding and guessed the list
/// height from the window, so Down to the last card could leave it cut off.
fn scroll_to_show(cur: i32, idx: usize, pad: i32, card_h: i32, stride: i32, view_h: i32) -> i32 {
    let top = pad + idx as i32 * stride;
    let bottom = top + card_h;
    if top - pad < cur {
        (top - pad).max(0)
    } else if bottom + pad > cur + view_h {
        (bottom + pad - view_h).max(0)
    } else {
        cur
    }
}

/// Shortest gap between two automatic "a timer just elapsed" rescans. A full scan costs
/// about a second on the UI thread, so a timer that fires every few seconds must not
/// turn the idle window into a rescan loop; the D-Bus watcher still reports real changes.
const MIN_AUTO_RESCAN_S: f64 = 15.0;

fn next_wake_delay(next_epoch: f64, now_epoch: f64) -> f64 {
    let d = next_epoch - now_epoch + 1.5;
    if d.is_nan() {
        return 86400.0;
    }
    d.clamp(MIN_AUTO_RESCAN_S, 86400.0)
}

fn compute_next_wake(snap: &Snapshot) -> Option<Instant> {
    let nw = snap.next_wake()?;
    let delta = next_wake_delay(nw, sched::now_epoch());
    Some(Instant::now() + Duration::from_secs_f64(delta))
}

// ---------------------------------------------------------------------------
// Modern Rendering Engine
// ---------------------------------------------------------------------------

fn render_window(surf: &mut ShmSurface, text: &mut TextEngine, app: &AppState) -> LayoutHits {
    let mut hits = LayoutHits::default();
    let pal = app.palette();
    let s = app.scale;
    let wi = surf.width() as i32;
    let hi = surf.height() as i32;
    let bdr = theme_ts::px(1, s).max(1);
    let hover = |r: Rect| app.hover_pt.map(|(x, y)| r.contains(x, y)).unwrap_or(false);

    surf.clear(pal.canvas);

    // -----------------------------------------------------------------------
    // 1. Clean Top Header Bar (Row 1: Title + Summary Pills + Action Buttons,
    //    Row 2: Filter Chips + Rounded Live Search Input)
    // -----------------------------------------------------------------------
    let row1_h = theme_ts::px(52, s);
    let row2_h = theme_ts::px(46, s);
    let header_h = row1_h + row2_h;
    let pad_x = theme_ts::px(16, s);

    surf.fill_rect(0, 0, wi, header_h, pal.sidebar);
    surf.fill_rect(0, header_h - bdr, wi, bdr, pal.hairline);

    // Row 1 Right controls (laid out right-to-left first so summary pills know available width)
    let btn_h = theme_ts::px(30, s);
    let btn_y = (row1_h - btn_h) / 2;
    let gap = theme_ts::px(8, s);
    let mut rx = wi - pad_x;

    // Overflow `⋯` menu pill
    let icon_btn_w = theme_ts::px(32, s);
    rx -= icon_btn_w;
    hits.more_btn = Rect::new(rx, btn_y, icon_btn_w, btn_h);
    {
        let hov = hover(hits.more_btn);
        theme_ts::fill_rounded_rect(
            surf,
            hits.more_btn.x,
            hits.more_btn.y,
            hits.more_btn.w,
            hits.more_btn.h,
            btn_h / 2,
            if hov { pal.btn_hover } else { pal.btn_bg },
        );
        theme_ts::stroke_rounded_rect(
            surf,
            hits.more_btn.x,
            hits.more_btn.y,
            hits.more_btn.w,
            hits.more_btn.h,
            btn_h / 2,
            bdr,
            if hov { pal.hairline_strong } else { pal.hairline },
        );
        let gsz = theme_ts::px(15, s);
        theme_ts::draw_glyph(
            surf,
            GlyphKind::MoreDots,
            hits.more_btn.x + (hits.more_btn.w - gsz) / 2,
            hits.more_btn.y + (hits.more_btn.h - gsz) / 2,
            gsz,
            pal.text_dim,
            &pal,
        );
    }

    // Inspector toggle button
    rx -= gap + icon_btn_w;
    hits.inspector_btn = Rect::new(rx, btn_y, icon_btn_w, btn_h);
    {
        let hov = hover(hits.inspector_btn);
        let bg = if app.show_actions {
            pal.accent_soft
        } else if hov {
            pal.btn_hover
        } else {
            pal.btn_bg
        };
        let bc = if app.show_actions {
            pal.accent
        } else if hov {
            pal.hairline_strong
        } else {
            pal.hairline
        };
        theme_ts::fill_rounded_rect(
            surf,
            hits.inspector_btn.x,
            hits.inspector_btn.y,
            hits.inspector_btn.w,
            hits.inspector_btn.h,
            btn_h / 2,
            bg,
        );
        theme_ts::stroke_rounded_rect(
            surf,
            hits.inspector_btn.x,
            hits.inspector_btn.y,
            hits.inspector_btn.w,
            hits.inspector_btn.h,
            btn_h / 2,
            bdr,
            bc,
        );
        let gsz = theme_ts::px(15, s);
        theme_ts::draw_glyph(
            surf,
            GlyphKind::Inspector,
            hits.inspector_btn.x + (hits.inspector_btn.w - gsz) / 2,
            hits.inspector_btn.y + (hits.inspector_btn.h - gsz) / 2,
            gsz,
            if app.show_actions { pal.accent } else { pal.text_dim },
            &pal,
        );
    }

    // Refresh pill button
    let show_ref_label = wi >= theme_ts::px(820, s);
    let ref_w = if show_ref_label {
        theme_ts::px(88, s)
    } else {
        icon_btn_w
    };
    rx -= gap + ref_w;
    hits.refresh_btn = Rect::new(rx, btn_y, ref_w, btn_h);
    {
        let hov = hover(hits.refresh_btn);
        theme_ts::fill_rounded_rect(
            surf,
            hits.refresh_btn.x,
            hits.refresh_btn.y,
            hits.refresh_btn.w,
            hits.refresh_btn.h,
            btn_h / 2,
            if hov { pal.btn_hover } else { pal.btn_bg },
        );
        theme_ts::stroke_rounded_rect(
            surf,
            hits.refresh_btn.x,
            hits.refresh_btn.y,
            hits.refresh_btn.w,
            hits.refresh_btn.h,
            btn_h / 2,
            bdr,
            if hov { pal.hairline_strong } else { pal.hairline },
        );
        let gsz = theme_ts::px(14, s);
        if show_ref_label {
            let ix = hits.refresh_btn.x + theme_ts::px(11, s);
            theme_ts::draw_glyph(
                surf,
                GlyphKind::Refresh,
                ix,
                hits.refresh_btn.y + (btn_h - gsz) / 2,
                gsz,
                pal.text_dim,
                &pal,
            );
            let lh = theme_ts::text_line_h(text, FontRole::UiRegular, 11.5, s);
            theme_ts::draw_text_top(
                surf,
                text,
                "Refresh",
                ix + gsz + theme_ts::px(6, s),
                hits.refresh_btn.y + (btn_h - lh) / 2,
                FontRole::UiRegular,
                11.5,
                s,
                pal.text,
            );
        } else {
            theme_ts::draw_glyph(
                surf,
                GlyphKind::Refresh,
                hits.refresh_btn.x + (hits.refresh_btn.w - gsz) / 2,
                hits.refresh_btn.y + (btn_h - gsz) / 2,
                gsz,
                pal.text_dim,
                &pal,
            );
        }
    }

    // Bright Accent `+ New Task` Primary Pill Button
    let new_w = theme_ts::px(112, s);
    rx -= gap + new_w;
    hits.new_task_btn = Rect::new(rx, btn_y, new_w, btn_h);
    {
        let hov = hover(hits.new_task_btn);
        theme_ts::fill_rounded_rect(
            surf,
            hits.new_task_btn.x,
            hits.new_task_btn.y,
            hits.new_task_btn.w,
            hits.new_task_btn.h,
            btn_h / 2,
            if hov { pal.accent_hover } else { pal.accent },
        );
        let gsz = theme_ts::px(13, s);
        let ix = hits.new_task_btn.x + theme_ts::px(13, s);
        theme_ts::draw_glyph(
            surf,
            GlyphKind::Plus,
            ix,
            hits.new_task_btn.y + (btn_h - gsz) / 2,
            gsz,
            pal.on_accent,
            &pal,
        );
        let lh = theme_ts::text_line_h(text, FontRole::UiBold, 12.0, s);
        theme_ts::draw_text_top(
            surf,
            text,
            "New Task",
            ix + gsz + theme_ts::px(6, s),
            hits.new_task_btn.y + (btn_h - lh) / 2,
            FontRole::UiBold,
            12.0,
            s,
            pal.on_accent,
        );
    }

    // Row 1 Left: Logo + Title + Live Summary Pills (`Active`, `Disabled`, `Failed`)
    let logo_sz = theme_ts::px(22, s);
    theme_ts::draw_glyph(
        surf,
        GlyphKind::ClockLogo,
        pad_x,
        (row1_h - logo_sz) / 2,
        logo_sz,
        pal.accent,
        &pal,
    );
    let title_x = pad_x + logo_sz + theme_ts::px(10, s);
    let title_lh = theme_ts::text_line_h(text, FontRole::UiBold, 15.5, s);
    theme_ts::draw_text_top(
        surf,
        text,
        TITLE,
        title_x,
        (row1_h - title_lh) / 2,
        FontRole::UiBold,
        15.5,
        s,
        pal.text,
    );
    let title_w = theme_ts::measure_text(text, TITLE, FontRole::UiBold, 15.5, s);

    let (cnt_active, cnt_disabled, cnt_failed) = app.summary_counts();
    let pill_h = theme_ts::px(24, s);
    let pill_y = (row1_h - pill_h) / 2;
    let mut px_cur = title_x + title_w + theme_ts::px(16, s);
    let pills_max_x = rx - theme_ts::px(12, s);

    let pill_specs = [
        (
            StatusFilter::Active,
            format!("{cnt_active} Active"),
            pal.emerald_bg,
            pal.emerald_fg,
            pal.emerald,
        ),
        (
            StatusFilter::Disabled,
            format!("{cnt_disabled} Disabled"),
            pal.muted_bg,
            pal.muted_fg,
            pal.text_muted,
        ),
        (
            StatusFilter::Failed,
            format!("{cnt_failed} Failed"),
            if cnt_failed > 0 { pal.crimson_bg } else { pal.muted_bg },
            if cnt_failed > 0 { pal.crimson_fg } else { pal.text_muted },
            if cnt_failed > 0 { pal.crimson } else { pal.text_muted },
        ),
    ];
    for (sf, lbl, bg, fg, dot) in pill_specs {
        let est_w = theme_ts::measure_text(text, &lbl, FontRole::UiBold, 11.0, s)
            + theme_ts::px(28, s);
        if px_cur + est_w > pills_max_x {
            break;
        }
        let active_sf = app.status_filter == Some(sf);
        let bdr_col = if active_sf { Some(dot) } else { None };
        let w = theme_ts::draw_pill_badge(
            surf,
            text,
            px_cur,
            pill_y,
            pill_h,
            &lbl,
            bg,
            fg,
            Some(dot),
            bdr_col,
            11.0,
            s,
        );
        hits.status_pills.push((sf, Rect::new(px_cur, pill_y, w, pill_h)));
        px_cur += w + theme_ts::px(7, s);
    }

    // Row 2 Left: Filter Chips (`All` | `My Tasks` | `System Timers` | `Cron` | `At Login`)
    let chip_h = theme_ts::px(28, s);
    let chip_y = row1_h + (row2_h - chip_h) / 2;
    let chip_gap = theme_ts::px(6, s);
    let chips = [
        (TaskFilter::All, "All", 56),
        (TaskFilter::MyTasks, "My Tasks", 88),
        (TaskFilter::SystemTimers, "System Timers", 120),
        (TaskFilter::Cron, "Cron", 64),
        (TaskFilter::AtLogin, "At Login", 84),
    ];
    let mut cx = pad_x;
    for (flt, lbl, min_lpx) in chips {
        let tw = theme_ts::measure_text(text, lbl, FontRole::UiBold, 11.5, s);
        let cw = theme_ts::px(min_lpx, s).max(tw + theme_ts::px(20, s));
        let cr = Rect::new(cx, chip_y, cw, chip_h);
        let active = app.filter == flt;
        let hov = hover(cr);
        let (bg, fg, stroke) = if active {
            (pal.accent, pal.on_accent, None)
        } else if hov {
            (pal.card_hover, pal.text, Some(pal.hairline_strong))
        } else {
            (pal.card, pal.text_dim, Some(pal.hairline))
        };
        theme_ts::fill_rounded_rect(surf, cr.x, cr.y, cr.w, cr.h, chip_h / 2, bg);
        if let Some(bc) = stroke {
            theme_ts::stroke_rounded_rect(surf, cr.x, cr.y, cr.w, cr.h, chip_h / 2, bdr, bc);
        }
        let role = if active {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let ltw = theme_ts::measure_text(text, lbl, role, 11.5, s);
        let lh = theme_ts::text_line_h(text, role, 11.5, s);
        theme_ts::draw_text_top(
            surf,
            text,
            lbl,
            cr.x + (cr.w - ltw) / 2,
            cr.y + (cr.h - lh) / 2,
            role,
            11.5,
            s,
            fg,
        );
        hits.filter_chips.push((flt, cr));
        cx += cw + chip_gap;
    }

    // Row 2 Right: Rounded Live Search Input
    let avail_search = (wi - pad_x - cx - theme_ts::px(14, s)).max(theme_ts::px(140, s));
    let search_w = avail_search.clamp(theme_ts::px(140, s), theme_ts::px(310, s));
    let sr = Rect::new(wi - pad_x - search_w, chip_y, search_w, chip_h);
    hits.search_rect = sr;
    {
        let rad = chip_h / 2;
        theme_ts::fill_rounded_rect(surf, sr.x, sr.y, sr.w, sr.h, rad, pal.input_bg);
        let sb = if app.search_focused {
            (bdr * 2).max(2)
        } else {
            bdr
        };
        let sc = if app.search_focused {
            pal.accent
        } else if hover(sr) {
            pal.hairline_strong
        } else {
            pal.input_border
        };
        theme_ts::stroke_rounded_rect(surf, sr.x, sr.y, sr.w, sr.h, rad, sb, sc);

        let gsz = theme_ts::px(13, s);
        let gx = sr.x + theme_ts::px(10, s);
        theme_ts::draw_glyph(
            surf,
            GlyphKind::Search,
            gx,
            sr.y + (sr.h - gsz) / 2,
            gsz,
            if app.search_focused { pal.accent } else { pal.text_muted },
            &pal,
        );

        let clear_space = if !app.search.value.is_empty() {
            let clr_r = Rect::new(sr.x + sr.w - chip_h, sr.y, chip_h, chip_h);
            hits.search_clear_btn = clr_r;
            let xsz = theme_ts::px(12, s);
            theme_ts::draw_glyph(
                surf,
                GlyphKind::ClearX,
                clr_r.x + (clr_r.w - xsz) / 2,
                clr_r.y + (clr_r.h - xsz) / 2,
                xsz,
                if hover(clr_r) { pal.text } else { pal.text_muted },
                &pal,
            );
            chip_h
        } else {
            theme_ts::px(10, s)
        };

        let tx = gx + gsz + theme_ts::px(7, s);
        let tw_avail = (sr.x + sr.w - clear_space - tx).max(20);
        let lh = theme_ts::text_line_h(text, FontRole::UiRegular, 11.5, s);
        let ty = sr.y + (sr.h - lh) / 2;
        if app.search.value.is_empty() {
            dialogs::draw_clipped_text(
                surf,
                text,
                "Search tasks, commands, timers...",
                tx,
                ty,
                tw_avail,
                FontRole::UiRegular,
                11.5,
                s,
                pal.text_muted,
            );
            if app.search_focused {
                surf.fill_rect(tx, ty, bdr, lh, pal.accent);
            }
        } else {
            dialogs::draw_clipped_text(
                surf,
                text,
                &app.search.value,
                tx,
                ty,
                tw_avail,
                FontRole::UiRegular,
                11.5,
                s,
                pal.text,
            );
            if app.search_focused {
                let before = &app.search.value[..app.search.cursor.min(app.search.value.len())];
                let caret_x =
                    tx + theme_ts::measure_text(text, before, FontRole::UiRegular, 11.5, s);
                if caret_x < sr.x + sr.w - clear_space {
                    surf.fill_rect(caret_x, ty, bdr, lh, pal.accent);
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // 2. Body Geometry (Main Task Card List + Optional Right Inspector Drawer)
    // -----------------------------------------------------------------------
    let footer_h = theme_ts::px(26, s);
    let body_y = header_h;
    let body_h = (hi - header_h - footer_h).max(120);

    let insp_w = if app.show_actions {
        app.inspector_w
            .clamp(theme_ts::px(270, s), ((wi * 46) / 100).max(theme_ts::px(270, s)))
    } else {
        0
    };
    let list_w = (wi - if app.show_actions { insp_w + bdr } else { 0 }).max(theme_ts::px(300, s));
    let list_r = Rect::new(0, body_y, list_w, body_h);
    hits.list_rect = list_r;

    let visible = app.visible_tasks();
    render_task_cards(surf, text, app, &visible, list_r, &pal, &mut hits);

    if app.show_actions {
        let insp_x = list_w + bdr;
        surf.fill_rect(list_w, body_y, bdr, body_h, pal.hairline);
        hits.inspector_split = Rect::new(
            list_w - theme_ts::px(3, s),
            body_y,
            theme_ts::px(7, s),
            body_h,
        );
        let insp_r = Rect::new(insp_x, body_y, (wi - insp_x).max(100), body_h);
        hits.inspector_rect = insp_r;
        render_inspector(surf, text, app, insp_r, &pal, &mut hits);
    }

    // -----------------------------------------------------------------------
    // 3. Slim Bottom Status Strip (uses 24h overview summary cleanly)
    // -----------------------------------------------------------------------
    let fy = hi - footer_h;
    surf.fill_rect(0, fy, wi, footer_h, pal.sidebar);
    surf.fill_rect(0, fy, wi, bdr, pal.hairline);
    let flh = theme_ts::text_line_h(text, FontRole::UiRegular, 10.5, s);
    let fty = fy + (footer_h - flh) / 2;

    let mut left_status = format!(
        "{} of {} tasks",
        sched::format_num(visible.len() as i64),
        sched::format_num(app.snap.tasks.len() as i64)
    );
    if let Some(sf) = app.status_filter {
        let tag = match sf {
            StatusFilter::Active => "Active only",
            StatusFilter::Disabled => "Disabled only",
            StatusFilter::Failed => "Failed only",
        };
        left_status.push_str(&format!("  ·  Filter: {tag}"));
    }
    if !app.snap.errors.is_empty() {
        left_status.push_str(&format!("  ·  {} read warning(s)", app.snap.errors.len()));
    }
    let summ = &app.summary;
    let right_status = format!(
        "Last 24h: {} runs ({} ok · {} running · {} stopped · {} failed)  ·  Refreshed {}",
        sched::format_num(summ.total as i64),
        sched::format_num(summ.succeeded as i64),
        sched::format_num(summ.running as i64),
        sched::format_num(summ.stopped as i64),
        sched::format_num(summ.failed as i64),
        sched::format_time(app.snap.at, false),
    );
    let rw = theme_ts::measure_text(text, &right_status, FontRole::UiRegular, 10.5, s);
    let left_avail = (wi - pad_x * 2 - rw - theme_ts::px(16, s)).max(theme_ts::px(140, s));
    dialogs::draw_clipped_text(
        surf,
        text,
        &left_status,
        pad_x,
        fty,
        left_avail,
        FontRole::UiRegular,
        10.5,
        s,
        if !app.snap.errors.is_empty() {
            pal.amber_fg
        } else {
            pal.text_dim
        },
    );
    if rw + pad_x * 2 + theme_ts::px(160, s) <= wi {
        theme_ts::draw_text_top(
            surf,
            text,
            &right_status,
            wi - pad_x - rw,
            fty,
            FontRole::UiRegular,
            10.5,
            s,
            pal.text_muted,
        );
    }

    hits
}

/// The part of `rect` that lies between `bounds`' top and bottom edges (None if nothing).
fn clip_rows(rect: Rect, bounds: Rect) -> Option<Rect> {
    let y0 = rect.y.max(bounds.y);
    let y1 = (rect.y + rect.h).min(bounds.y + bounds.h);
    (y1 > y0).then(|| Rect::new(rect.x, y0, rect.w, y1 - y0))
}

/// A saved horizontal band of surface pixels: (x, y, w, h, BGRA bytes row by row).
type SavedBand = (i32, i32, i32, i32, Vec<u8>);

fn save_band(surf: &ShmSurface, x: i32, w: i32, y0: i32, y1: i32) -> SavedBand {
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let x0 = x.clamp(0, sw);
    let x1 = (x + w).clamp(0, sw);
    let (y0, y1) = (y0.clamp(0, sh), y1.clamp(0, sh));
    if x1 <= x0 || y1 <= y0 {
        return (0, 0, 0, 0, Vec::new());
    }
    let px = surf.pixels();
    let row = (x1 - x0) as usize * 4;
    let mut out = Vec::with_capacity(row * (y1 - y0) as usize);
    for yy in y0..y1 {
        let off = (yy as usize * sw as usize + x0 as usize) * 4;
        if let Some(src) = px.get(off..off + row) {
            out.extend_from_slice(src);
        }
    }
    (x0, y0, x1 - x0, y1 - y0, out)
}

fn restore_band(surf: &mut ShmSurface, band: &SavedBand) {
    let (x, y, w, h, ref data) = *band;
    if w <= 0 || h <= 0 {
        return;
    }
    let sw = surf.width() as usize;
    let row = w as usize * 4;
    if data.len() != row * h as usize {
        return;
    }
    let px = surf.pixels_mut();
    for i in 0..h as usize {
        let off = ((y as usize + i) * sw + x as usize) * 4;
        if let Some(dst) = px.get_mut(off..off + row) {
            dst.copy_from_slice(&data[i * row..(i + 1) * row]);
        }
    }
}

fn render_task_cards(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    app: &AppState,
    tasks: &[&Task],
    r: Rect,
    pal: &TsPalette,
    hits: &mut LayoutHits,
) {
    let s = app.scale;
    let bdr = theme_ts::px(1, s).max(1);
    let pad_x = theme_ts::px(14, s);
    let pad_y = theme_ts::px(12, s);
    let sb_w = theme_ts::px(6, s);
    let card_w = (r.w - pad_x * 2 - sb_w - theme_ts::px(4, s)).max(theme_ts::px(220, s));
    let card_h = theme_ts::px(62, s);
    let card_gap = theme_ts::px(8, s);
    let stride = card_h + card_gap;
    let rad = theme_ts::px(10, s);
    let hover = |rect: Rect| app.hover_pt.map(|(x, y)| rect.contains(x, y)).unwrap_or(false);

    if tasks.is_empty() {
        let msg = if !app.search.value.trim().is_empty() || app.status_filter.is_some() {
            "No scheduled tasks match your current search or filter."
        } else {
            "No tasks in this category yet."
        };
        let mw = theme_ts::measure_text(text, msg, FontRole::UiRegular, 13.0, s);
        let cy = r.y + r.h / 2 - theme_ts::px(22, s);
        theme_ts::draw_text_top(
            surf,
            text,
            msg,
            r.x + (r.w - mw) / 2,
            cy,
            FontRole::UiRegular,
            13.0,
            s,
            pal.text_dim,
        );
        if !app.search.value.trim().is_empty()
            || app.status_filter.is_some()
            || app.filter != TaskFilter::All
        {
            let bw = theme_ts::px(114, s);
            let bh = theme_ts::px(30, s);
            let br = Rect::new(r.x + (r.w - bw) / 2, cy + theme_ts::px(28, s), bw, bh);
            dialogs::draw_pill_button(
                surf,
                text,
                br,
                "Show All Tasks",
                BtnKind::Secondary,
                hover(br),
                true,
                s,
                pal,
            );
            hits.clear_filters_btn = br;
        }
        return;
    }

    let total_h = pad_y * 2 + tasks.len() as i32 * stride - card_gap;
    let max_scroll = (total_h - r.h).max(0);
    let sy = app.list_scroll_y.clamp(0, max_scroll);
    let lh_name = theme_ts::text_line_h(text, FontRole::UiBold, 13.0, s);
    let lh_sub = theme_ts::text_line_h(text, FontRole::UiRegular, 11.5, s);

    // Cards cut by the top / bottom edge are drawn too (clipped), so scrolling moves the
    // list smoothly instead of leaving card-sized gaps. The drawing helpers do not clip,
    // so keep the pixels just outside the list (header, status bar) and put them back.
    let guard_top = (r.y - card_h).max(0);
    let guard_bot = (r.y + r.h + card_h).min(surf.height() as i32);
    let saved_above = save_band(surf, r.x, r.w, guard_top, r.y);
    let saved_below = save_band(surf, r.x, r.w, r.y + r.h, guard_bot);
    let inside = |rect: Rect| rect.y >= r.y && rect.y + rect.h <= r.y + r.h;

    for (idx, t) in tasks.iter().enumerate() {
        let cy = r.y + pad_y + idx as i32 * stride - sy;
        if cy + card_h <= r.y {
            continue;
        }
        if cy >= r.y + r.h {
            break;
        }

        let cr = Rect::new(r.x + pad_x, cy, card_w, card_h);
        let selected = app.selected_task_id.as_deref() == Some(t.id.as_str());
        let hov = hover(cr);
        let bg = if selected {
            pal.card_selected
        } else if hov {
            pal.card_hover
        } else {
            pal.card
        };
        theme_ts::fill_rounded_rect(surf, cr.x, cr.y, cr.w, cr.h, rad, bg);
        if selected {
            theme_ts::stroke_rounded_rect(surf, cr.x, cr.y, cr.w, cr.h, rad, (bdr * 2).max(2), pal.accent);
        } else {
            theme_ts::stroke_rounded_rect(
                surf,
                cr.x,
                cr.y,
                cr.w,
                cr.h,
                rad,
                bdr,
                if hov { pal.hairline_strong } else { pal.hairline },
            );
        }

        // Left colored status dot
        let failed = task_is_failed(t);
        let dot_col = if failed {
            pal.crimson
        } else if t.running {
            pal.cyan
        } else if t.enabled {
            pal.emerald
        } else {
            pal.text_muted
        };
        theme_ts::fill_circle(
            surf,
            (cr.x + theme_ts::px(18, s)) as f32,
            cr.y as f32 + cr.h as f32 * 0.5,
            (4.5 * s).max(3.5),
            Some(dot_col),
            None,
        );

        // Right-side inline controls (right-aligned so left text never collides)
        let mut right_edge = cr.x + cr.w - theme_ts::px(12, s);
        let can_toggle = t.has_op("enable") || t.has_op("disable");
        if can_toggle {
            let tw = theme_ts::px(38, s);
            let th = theme_ts::px(20, s);
            let tr = Rect::new(right_edge - tw, cr.y + (cr.h - th) / 2, tw, th);
            theme_ts::draw_toggle_switch(
                surf,
                tr.x,
                tr.y,
                tr.w,
                tr.h,
                t.enabled,
                true,
                hover(tr),
                pal,
            );
            if inside(tr) {
                hits.card_toggle_btns.push((t.id.clone(), t.enabled, tr));
            }
            right_edge = tr.x - theme_ts::px(10, s);
        }

        let can_run = t.has_op("run") && !t.running;
        let can_end = t.has_op("end") && t.running;
        if can_run || can_end {
            let bw = theme_ts::px(70, s);
            let bh = theme_ts::px(26, s);
            let br = Rect::new(right_edge - bw, cr.y + (cr.h - bh) / 2, bw, bh);
            let bhov = hover(br);
            let (bbg, bfg, bbc, glyph, lbl) = if can_end {
                (
                    if bhov { pal.crimson } else { pal.crimson_bg },
                    if bhov { (255, 255, 255) } else { pal.crimson_fg },
                    pal.crimson,
                    GlyphKind::Stop,
                    "Stop",
                )
            } else {
                (
                    if bhov { pal.accent } else { pal.btn_bg },
                    if bhov { pal.on_accent } else { pal.text },
                    if bhov { pal.accent } else { pal.hairline },
                    GlyphKind::Play,
                    "Run",
                )
            };
            theme_ts::fill_rounded_rect(surf, br.x, br.y, br.w, br.h, bh / 2, bbg);
            theme_ts::stroke_rounded_rect(surf, br.x, br.y, br.w, br.h, bh / 2, bdr, bbc);
            let gsz = theme_ts::px(11, s);
            let gx = br.x + theme_ts::px(10, s);
            theme_ts::draw_glyph(
                surf,
                glyph,
                gx,
                br.y + (bh - gsz) / 2,
                gsz,
                if can_end || bhov { bfg } else { pal.emerald },
                pal,
            );
            let lbh = theme_ts::text_line_h(text, FontRole::UiBold, 11.0, s);
            theme_ts::draw_text_top(
                surf,
                text,
                lbl,
                gx + gsz + theme_ts::px(5, s),
                br.y + (bh - lbh) / 2,
                FontRole::UiBold,
                11.0,
                s,
                bfg,
            );
            if inside(br) {
                hits.card_run_btns.push((t.id.clone(), t.running, br));
            }
            right_edge = br.x - theme_ts::px(10, s);
        }

        // Left-Center 2-line info stack
        let tx = cr.x + theme_ts::px(34, s);
        let text_max_w = (right_edge - tx).max(theme_ts::px(80, s));

        // Line 1: Bold task name + source badge pill + optional Running/Failed pill
        let y1 = cr.y + theme_ts::px(10, s);
        let (src_lbl, src_bg, src_fg) = source_badge(t, pal);
        let badge_h = theme_ts::px(18, s);
        let src_w = theme_ts::measure_text(text, src_lbl, FontRole::UiBold, 10.0, s)
            + theme_ts::px(16, s);
        let extra_pill: Option<(&str, Rgb, Rgb)> = if t.running {
            Some(("Running", pal.cyan_bg, pal.cyan_fg))
        } else if failed {
            Some(("Failed", pal.crimson_bg, pal.crimson_fg))
        } else {
            None
        };
        let extra_w = extra_pill
            .map(|(l, _, _)| {
                theme_ts::measure_text(text, l, FontRole::UiBold, 10.0, s) + theme_ts::px(22, s)
            })
            .unwrap_or(0);
        let name_budget = (text_max_w - src_w - extra_w - theme_ts::px(10, s))
            .max(theme_ts::px(60, s));
        let name_col = if t.enabled { pal.text } else { pal.text_dim };
        dialogs::draw_clipped_text(
            surf,
            text,
            &t.name,
            tx,
            y1,
            name_budget,
            FontRole::UiBold,
            13.0,
            s,
            name_col,
        );
        let actual_name_w = theme_ts::measure_text(text, &t.name, FontRole::UiBold, 13.0, s)
            .min(name_budget);
        let mut bx = tx + actual_name_w + theme_ts::px(8, s);
        if bx + src_w <= right_edge {
            let bw = theme_ts::draw_pill_badge(
                surf,
                text,
                bx,
                y1 + (lh_name - badge_h) / 2,
                badge_h,
                src_lbl,
                src_bg,
                src_fg,
                None,
                None,
                10.0,
                s,
            );
            bx += bw + theme_ts::px(6, s);
        }
        if let Some((el, ebg, efg)) = extra_pill {
            if bx + extra_w <= right_edge {
                theme_ts::draw_pill_badge(
                    surf,
                    text,
                    bx,
                    y1 + (lh_name - badge_h) / 2,
                    badge_h,
                    el,
                    ebg,
                    efg,
                    None,
                    None,
                    10.0,
                    s,
                );
            }
        }

        // Line 2: Human-readable schedule + Next run countdown + compact last result badge
        let y2 = cr.y + theme_ts::px(35, s);
        let mut sched_line = t.trigger_text();
        if sched_line.is_empty() {
            sched_line = "No trigger configured".to_string();
        }
        if !t.enabled {
            sched_line.push_str("  ·  Disabled");
        } else if let Some(rel) = format_relative_next(t.next_run) {
            sched_line.push_str(&format!("  ·  Next: {rel}"));
        }

        let res_tag: Option<(String, Rgb, Rgb)> = if failed {
            let short = if let Some(c) = t.last_code {
                format!("Exit {c}")
            } else {
                "Failed".to_string()
            };
            Some((short, pal.crimson_bg, pal.crimson_fg))
        } else if t.last_result == model::HRESULT_OK {
            Some(("OK".to_string(), pal.emerald_bg, pal.emerald_fg))
        } else if t.last_result == model::HRESULT_NEVER && t.kind == "timer" {
            Some(("Never run".to_string(), pal.muted_bg, pal.text_muted))
        } else {
            None
        };

        let res_w = res_tag
            .as_ref()
            .map(|(l, _, _)| {
                theme_ts::measure_text(text, l, FontRole::UiBold, 9.5, s) + theme_ts::px(18, s)
            })
            .unwrap_or(0);
        let sched_budget = if res_w > 0 && text_max_w > res_w + theme_ts::px(100, s) {
            text_max_w - res_w - theme_ts::px(8, s)
        } else {
            text_max_w
        };
        dialogs::draw_clipped_text(
            surf,
            text,
            &sched_line,
            tx,
            y2,
            sched_budget,
            FontRole::UiRegular,
            11.5,
            s,
            pal.text_dim,
        );
        if let Some((rlbl, rbg, rfg)) = res_tag {
            if text_max_w > res_w + theme_ts::px(100, s) {
                let rh = theme_ts::px(17, s);
                let rw_act = theme_ts::measure_text(text, &rlbl, FontRole::UiBold, 9.5, s)
                    + theme_ts::px(16, s);
                theme_ts::draw_pill_badge(
                    surf,
                    text,
                    right_edge - rw_act,
                    y2 + (lh_sub - rh) / 2,
                    rh,
                    &rlbl,
                    rbg,
                    rfg,
                    None,
                    None,
                    9.5,
                    s,
                );
            }
        }

        if let Some(vis) = clip_rows(cr, r) {
            hits.task_cards.push((t.id.clone(), vis));
        }
    }
    restore_band(surf, &saved_above);
    restore_band(surf, &saved_below);

    // Slim rounded scrollbar thumb
    if max_scroll > 0 {
        let track_x = r.x + r.w - sb_w - theme_ts::px(4, s);
        let track_y = r.y + theme_ts::px(8, s);
        let track_h = (r.h - theme_ts::px(16, s)).max(24);
        let min_hit_w = (14.0 * s).round() as i32;
        if let Some(sb) = VScrollbar::compute(
            track_x,
            track_y,
            sb_w,
            track_h,
            r.h,
            total_h,
            sy,
            theme_ts::px(28, s),
            min_hit_w,
        ) {
            hits.list_vscroll = Some(sb);
            surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
            let active = matches!(app.drag, DragState::ListScroll { .. })
                || app.hover_pt.is_some_and(|(mx, my)| sb.hit_track(mx, my));
            let col = if active {
                if pal.light {
                    (0x92, 0x9c, 0xad)
                } else {
                    (0x6e, 0x7e, 0x9c)
                }
            } else {
                pal.scroll_thumb
            };
            theme_ts::fill_rounded_rect(
                surf,
                sb.track_x,
                sb.thumb_y,
                sb.track_w,
                sb.thumb_h,
                sb.track_w / 2,
                col,
            );
        }
    }
}

fn render_inspector(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    app: &AppState,
    r: Rect,
    pal: &TsPalette,
    hits: &mut LayoutHits,
) {
    let s = app.scale;
    let bdr = theme_ts::px(1, s).max(1);
    let pad = theme_ts::px(16, s);
    let iw = (r.w - pad * 2).max(120);
    let hover = |rect: Rect| app.hover_pt.map(|(x, y)| rect.contains(x, y)).unwrap_or(false);

    surf.fill_rect(r.x, r.y, r.w, r.h, pal.sidebar);

    let Some(t) = app.current_task() else {
        // Empty selection: show Recent 24h Activity (cleanly uses OverviewRun!)
        let mut y = r.y + pad;
        theme_ts::draw_text_top(
            surf,
            text,
            "Recent Activity (24h)",
            r.x + pad,
            y,
            FontRole::UiBold,
            13.5,
            s,
            pal.text,
        );
        y += theme_ts::text_line_h(text, FontRole::UiBold, 13.5, s) + theme_ts::px(10, s);
        if app.runs.is_empty() {
            let lh_e = theme_ts::text_line_h(text, FontRole::UiRegular, 11.5, s);
            for l in dialogs::wrap_lines(
                text,
                "Select a task on the left to inspect its schedule, command, and run history.",
                iw,
                FontRole::UiRegular,
                11.5,
                s,
            ) {
                theme_ts::draw_text_top(surf, text, &l, r.x + pad, y, FontRole::UiRegular, 11.5, s, pal.text_dim);
                y += lh_e + theme_ts::px(3, s);
            }
        } else {
            let row_h = theme_ts::px(48, s);
            for run in app.runs.iter().take(20) {
                if y + row_h > r.y + r.h - pad {
                    break;
                }
                let rr = Rect::new(r.x + pad, y, iw, row_h);
                theme_ts::fill_rounded_rect(
                    surf,
                    rr.x,
                    rr.y,
                    rr.w,
                    rr.h,
                    theme_ts::px(8, s),
                    if hover(rr) { pal.card_hover } else { pal.card },
                );
                theme_ts::stroke_rounded_rect(
                    surf,
                    rr.x,
                    rr.y,
                    rr.w,
                    rr.h,
                    theme_ts::px(8, s),
                    bdr,
                    pal.hairline,
                );
                let head = format!("{}  ({})", run.name, run.location);
                dialogs::draw_clipped_text(
                    surf,
                    text,
                    &head,
                    rr.x + theme_ts::px(10, s),
                    rr.y + theme_ts::px(7, s),
                    rr.w - theme_ts::px(20, s),
                    FontRole::UiBold,
                    11.5,
                    s,
                    pal.text,
                );
                let when = format!(
                    "{} → {} · {}",
                    sched::format_datetime(run.start),
                    if run.end.is_some() {
                        sched::format_datetime(run.end)
                    } else {
                        "running".to_string()
                    },
                    run.result
                );
                dialogs::draw_clipped_text(
                    surf,
                    text,
                    &when,
                    rr.x + theme_ts::px(10, s),
                    rr.y + theme_ts::px(25, s),
                    rr.w - theme_ts::px(20, s),
                    FontRole::UiRegular,
                    10.5,
                    s,
                    pal.text_dim,
                );
                hits.recent_run_rows.push((run.task_id.clone(), rr));
                y += row_h + theme_ts::px(6, s);
            }
        }
        return;
    };

    // 1. Pinned Inspector Footer (Action Buttons)
    let has_extra_row = t.has_op("export") || t.has_op("revert") || t.has_op("autoruns");
    let footer_h = if has_extra_row {
        theme_ts::px(124, s)
    } else {
        theme_ts::px(88, s)
    };
    let footer_y = r.y + r.h - footer_h;

    // 2. Inspector Header (Task Name + Editability Badge + Segmented Details/History tabs)
    let mut y = r.y + pad;
    let lh_title = theme_ts::text_line_h(text, FontRole::UiBold, 14.5, s);
    let name_lines = dialogs::wrap_lines(text, &t.name, iw, FontRole::UiBold, 14.5, s);
    for l in name_lines.iter().take(2) {
        theme_ts::draw_text_top(surf, text, l, r.x + pad, y, FontRole::UiBold, 14.5, s, pal.text);
        y += lh_title + theme_ts::px(2, s);
    }
    y += theme_ts::px(5, s);

    // Editability & Status badge pills
    let (eb_lbl, eb_bg, eb_fg) = editability_badge(t, pal);
    let bh_pill = theme_ts::px(20, s);
    let ew = theme_ts::draw_pill_badge(
        surf,
        text,
        r.x + pad,
        y,
        bh_pill,
        eb_lbl,
        eb_bg,
        eb_fg,
        None,
        None,
        10.0,
        s,
    );
    let (st_lbl, st_bg, st_fg, st_dot) = if task_is_failed(t) {
        ("Failed", pal.crimson_bg, pal.crimson_fg, pal.crimson)
    } else if t.running {
        ("Running", pal.cyan_bg, pal.cyan_fg, pal.cyan)
    } else if t.enabled {
        ("Active", pal.emerald_bg, pal.emerald_fg, pal.emerald)
    } else {
        ("Disabled", pal.muted_bg, pal.muted_fg, pal.text_muted)
    };
    let st_est = theme_ts::measure_text(text, st_lbl, FontRole::UiBold, 10.0, s) + theme_ts::px(26, s);
    if pad + ew + theme_ts::px(6, s) + st_est <= r.w - pad {
        theme_ts::draw_pill_badge(
            surf,
            text,
            r.x + pad + ew + theme_ts::px(6, s),
            y,
            bh_pill,
            st_lbl,
            st_bg,
            st_fg,
            Some(st_dot),
            None,
            10.0,
            s,
        );
    }
    y += bh_pill + theme_ts::px(12, s);

    // Segmented Tabs: Details | History
    let seg_h = theme_ts::px(28, s);
    let seg_r = Rect::new(r.x + pad, y, iw, seg_h);
    theme_ts::fill_rounded_rect(surf, seg_r.x, seg_r.y, seg_r.w, seg_r.h, theme_ts::px(8, s), pal.canvas);
    theme_ts::stroke_rounded_rect(surf, seg_r.x, seg_r.y, seg_r.w, seg_r.h, theme_ts::px(8, s), bdr, pal.hairline);
    let half_w = (seg_r.w - theme_ts::px(4, s)) / 2;
    let tab_labels = ["Details", "History"];
    for (ti, &tlbl) in tab_labels.iter().enumerate() {
        let tr = Rect::new(
            seg_r.x + theme_ts::px(2, s) + ti as i32 * half_w,
            seg_r.y + theme_ts::px(2, s),
            half_w,
            seg_h - theme_ts::px(4, s),
        );
        let active = app.inspector_tab == ti;
        if active {
            theme_ts::fill_rounded_rect(surf, tr.x, tr.y, tr.w, tr.h, theme_ts::px(6, s), pal.card);
            theme_ts::stroke_rounded_rect(surf, tr.x, tr.y, tr.w, tr.h, theme_ts::px(6, s), bdr, pal.hairline);
        }
        let role = if active { FontRole::UiBold } else { FontRole::UiRegular };
        let tw = theme_ts::measure_text(text, tlbl, role, 11.5, s);
        let tlh = theme_ts::text_line_h(text, role, 11.5, s);
        theme_ts::draw_text_top(
            surf,
            text,
            tlbl,
            tr.x + (tr.w - tw) / 2,
            tr.y + (tr.h - tlh) / 2,
            role,
            11.5,
            s,
            if active { pal.text } else { pal.text_dim },
        );
        hits.inspector_tabs.push((ti, tr));
    }
    let content_top = seg_r.y + seg_r.h + theme_ts::px(12, s);
    let content_bot = footer_y - theme_ts::px(8, s);

    // 3. Scrollable Inspector Body
    let mut cy = content_top - app.inspector_scroll_y;
    let lh_sec = theme_ts::text_line_h(text, FontRole::UiBold, 10.0, s);
    let lh_body = theme_ts::text_line_h(text, FontRole::UiRegular, 11.5, s);
    let lh_mono = theme_ts::text_line_h(text, FontRole::Mono, 11.0, s);
    let can_draw = |yy: i32, hh: i32| yy >= content_top && yy + hh <= content_bot;

    if app.inspector_tab == 0 {
        // COMMAND / EXECSTART
        if can_draw(cy, lh_sec) {
            theme_ts::draw_text_top(surf, text, "COMMAND", r.x + pad, cy, FontRole::UiBold, 10.0, s, pal.text_muted);
        }
        cy += lh_sec + theme_ts::px(5, s);
        let cmd_str = if t.actions.is_empty() {
            "(no command recorded)".to_string()
        } else {
            t.actions
                .iter()
                .map(|a| {
                    let mut s_act = units::action_text(a);
                    if !a.start_in.is_empty() {
                        s_act.push_str(&format!("  [cwd: {}]", a.start_in));
                    }
                    s_act
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let cmd_lines = dialogs::wrap_lines(text, &cmd_str, iw - theme_ts::px(20, s), FontRole::Mono, 11.0, s);
        let cmd_box_h = (cmd_lines.len().min(4) as i32) * (lh_mono + theme_ts::px(3, s)) + theme_ts::px(14, s);
        if can_draw(cy, cmd_box_h) {
            theme_ts::fill_rounded_rect(surf, r.x + pad, cy, iw, cmd_box_h, theme_ts::px(8, s), pal.code_bg);
            theme_ts::stroke_rounded_rect(surf, r.x + pad, cy, iw, cmd_box_h, theme_ts::px(8, s), bdr, pal.hairline);
            let mut ly = cy + theme_ts::px(7, s);
            for l in cmd_lines.iter().take(4) {
                dialogs::draw_clipped_text(surf, text, l, r.x + pad + theme_ts::px(10, s), ly, iw - theme_ts::px(20, s), FontRole::Mono, 11.0, s, pal.text);
                ly += lh_mono + theme_ts::px(3, s);
            }
        }
        cy += cmd_box_h + theme_ts::px(14, s);

        // SCHEDULE & EXPRESSION
        if can_draw(cy, lh_sec) {
            theme_ts::draw_text_top(surf, text, "SCHEDULE", r.x + pad, cy, FontRole::UiBold, 10.0, s, pal.text_muted);
        }
        cy += lh_sec + theme_ts::px(5, s);
        let trig_summary = t.trigger_text();
        let trig_lines = dialogs::wrap_lines(
            text,
            if trig_summary.is_empty() { "No triggers" } else { &trig_summary },
            iw,
            FontRole::UiRegular,
            11.5,
            s,
        );
        for l in trig_lines.iter().take(3) {
            if can_draw(cy, lh_body) {
                theme_ts::draw_text_top(surf, text, l, r.x + pad, cy, FontRole::UiRegular, 11.5, s, pal.text);
            }
            cy += lh_body + theme_ts::px(2, s);
        }
        let raw_expr: String = t
            .triggers
            .iter()
            .map(|(_, raw)| raw.as_str())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("  ·  ");
        if !raw_expr.is_empty() {
            cy += theme_ts::px(4, s);
            let raw_h = lh_mono + theme_ts::px(10, s);
            if can_draw(cy, raw_h) {
                theme_ts::fill_rounded_rect(surf, r.x + pad, cy, iw, raw_h, theme_ts::px(6, s), pal.code_bg);
                dialogs::draw_clipped_text(
                    surf,
                    text,
                    &raw_expr,
                    r.x + pad + theme_ts::px(8, s),
                    cy + theme_ts::px(5, s),
                    iw - theme_ts::px(16, s),
                    FontRole::Mono,
                    10.5,
                    s,
                    pal.text_dim,
                );
            }
            cy += raw_h;
        }
        cy += theme_ts::px(14, s);

        // TIMING CARDS (Next Run | Last Run)
        let card2_gap = theme_ts::px(8, s);
        let half_cw = (iw - card2_gap) / 2;
        let tcard_h = theme_ts::px(56, s);
        if can_draw(cy, tcard_h) {
            let next_rel = if t.enabled {
                format_relative_next(t.next_run).unwrap_or_else(|| "None".to_string())
            } else {
                "Paused".to_string()
            };
            let next_abs = if t.next_run.is_some() {
                sched::format_datetime(t.next_run)
            } else {
                "—".to_string()
            };
            let last_abs = if t.last_run.is_some() {
                sched::format_datetime(t.last_run)
            } else {
                "Never".to_string()
            };

            let cards = [
                (r.x + pad, "NEXT RUN", next_rel.as_str(), next_abs.as_str()),
                (
                    r.x + pad + half_cw + card2_gap,
                    "LAST RUN",
                    if t.last_run.is_some() {
                        "Completed"
                    } else {
                        "Never"
                    },
                    last_abs.as_str(),
                ),
            ];
            for (cx_i, title, main_v, sub_v) in cards {
                theme_ts::fill_rounded_rect(surf, cx_i, cy, half_cw, tcard_h, theme_ts::px(8, s), pal.card);
                theme_ts::stroke_rounded_rect(surf, cx_i, cy, half_cw, tcard_h, theme_ts::px(8, s), bdr, pal.hairline);
                theme_ts::draw_text_top(surf, text, title, cx_i + theme_ts::px(10, s), cy + theme_ts::px(7, s), FontRole::UiBold, 9.5, s, pal.text_muted);
                dialogs::draw_clipped_text(surf, text, main_v, cx_i + theme_ts::px(10, s), cy + theme_ts::px(21, s), half_cw - theme_ts::px(20, s), FontRole::UiBold, 11.5, s, pal.text);
                dialogs::draw_clipped_text(surf, text, sub_v, cx_i + theme_ts::px(10, s), cy + theme_ts::px(38, s), half_cw - theme_ts::px(20, s), FontRole::UiRegular, 10.0, s, pal.text_dim);
            }
        }
        cy += tcard_h + theme_ts::px(14, s);

        // METADATA ROWS
        if can_draw(cy, lh_sec) {
            theme_ts::draw_text_top(surf, text, "DETAILS", r.x + pad, cy, FontRole::UiBold, 10.0, s, pal.text_muted);
        }
        cy += lh_sec + theme_ts::px(6, s);

        let mut kv: Vec<(&str, String)> = vec![
            ("Trigger", trigger_type_label(t).to_string()),
            ("Scope", format!("{} ({})", t.scope, t.location())),
            ("Author", t.author.clone()),
        ];
        if !t.last_result.is_empty() {
            kv.push(("Result", t.last_result.clone()));
        }
        if t.kind == "timer" {
            kv.push(("Unit", format!("{} → {}", t.unit, t.service)));
            let mut opts_parts = Vec::new();
            if t.settings.persistent {
                opts_parts.push("Persistent".to_string());
            }
            if t.settings.ac_power {
                opts_parts.push("AC power only".to_string());
            }
            if t.settings.random_delay > 0.0 {
                opts_parts.push(format!("Random delay {}", sched::span_words(Some(t.settings.random_delay))));
            }
            if t.settings.timeout > 0.0 {
                opts_parts.push(format!("Timeout {}", sched::span_words(Some(t.settings.timeout))));
            }
            if !opts_parts.is_empty() {
                kv.push(("Options", opts_parts.join(" · ")));
            }
        } else if t.kind == "cron" && !t.raw.is_empty() {
            kv.push(("Source", t.raw.clone()));
        } else if let Some(fp) = t.paths.first() {
            kv.push(("File", fp.clone()));
        }
        if !t.description.is_empty() {
            kv.push(("Notes", t.description.clone()));
        }
        if !t.note.is_empty() {
            kv.push(("Info", t.note.clone()));
        }

        let kw = theme_ts::px(64, s);
        let vw = (iw - kw).max(60);
        for (k, v) in kv {
            let lines = dialogs::wrap_lines(text, &v, vw, FontRole::UiRegular, 11.0, s);
            if can_draw(cy, lh_body) {
                theme_ts::draw_text_top(surf, text, k, r.x + pad, cy, FontRole::UiBold, 11.0, s, pal.text_dim);
            }
            for l in lines.iter().take(2) {
                if can_draw(cy, lh_body) {
                    dialogs::draw_clipped_text(surf, text, l, r.x + pad + kw, cy, vw, FontRole::UiRegular, 11.0, s, pal.text);
                }
                cy += lh_body + theme_ts::px(3, s);
            }
            cy += theme_ts::px(2, s);
        }
    } else {
        // HISTORY TAB
        if let Some(ref rows) = app.history_rows {
            let hdr = format!("{} events", sched::format_num(rows.len() as i64));
            if can_draw(cy, lh_sec) {
                theme_ts::draw_text_top(surf, text, &hdr, r.x + pad, cy, FontRole::UiBold, 11.0, s, pal.text_dim);
            }
            cy += lh_sec + theme_ts::px(8, s);
            let rh = theme_ts::px(54, s);
            for row in rows {
                if cy + rh < content_top {
                    cy += rh + theme_ts::px(6, s);
                    continue;
                }
                if cy + rh > content_bot {
                    break;
                }
                let hr = Rect::new(r.x + pad, cy, iw, rh);
                theme_ts::fill_rounded_rect(surf, hr.x, hr.y, hr.w, hr.h, theme_ts::px(8, s), pal.card);
                theme_ts::stroke_rounded_rect(surf, hr.x, hr.y, hr.w, hr.h, theme_ts::px(8, s), bdr, pal.hairline);
                let lvl_col = if row.level.eq_ignore_ascii_case("error") {
                    pal.crimson
                } else if row.level.eq_ignore_ascii_case("warning") {
                    pal.amber
                } else {
                    pal.emerald
                };
                theme_ts::fill_circle(
                    surf,
                    (hr.x + theme_ts::px(12, s)) as f32,
                    (hr.y + theme_ts::px(14, s)) as f32,
                    (3.5 * s).max(2.5),
                    Some(lvl_col),
                    None,
                );
                let meta = history_meta(row);
                dialogs::draw_clipped_text(
                    surf,
                    text,
                    &meta,
                    hr.x + theme_ts::px(22, s),
                    hr.y + theme_ts::px(7, s),
                    hr.w - theme_ts::px(30, s),
                    FontRole::UiBold,
                    10.5,
                    s,
                    pal.text_dim,
                );
                dialogs::draw_clipped_text(
                    surf,
                    text,
                    &row.message,
                    hr.x + theme_ts::px(10, s),
                    hr.y + theme_ts::px(28, s),
                    hr.w - theme_ts::px(20, s),
                    FontRole::UiRegular,
                    11.0,
                    s,
                    pal.text,
                );
                cy += rh + theme_ts::px(6, s);
            }
        } else if can_draw(cy, lh_body) {
            theme_ts::draw_text_top(
                surf,
                text,
                "Journal history is only available for systemd timers.",
                r.x + pad,
                cy,
                FontRole::UiRegular,
                11.5,
                s,
                pal.text_dim,
            );
        }
    }

    // Slim scrollbar for inspector body when content overflows
    let insp_view_h = (content_bot - content_top).max(1);
    let insp_content_h = (cy + app.inspector_scroll_y - content_top).max(0);
    if insp_content_h > insp_view_h && insp_view_h >= theme_ts::px(32, s) {
        let sb_w = theme_ts::px(6, s).max(4);
        let track_x = r.x + r.w - sb_w - theme_ts::px(4, s);
        let track_y = content_top + theme_ts::px(2, s);
        let track_h = (insp_view_h - theme_ts::px(4, s)).max(16);
        let min_hit_w = (14.0 * s).round() as i32;
        if let Some(sb) = VScrollbar::compute(
            track_x,
            track_y,
            sb_w,
            track_h,
            insp_view_h,
            insp_content_h,
            app.inspector_scroll_y,
            theme_ts::px(24, s),
            min_hit_w,
        ) {
            hits.inspector_vscroll = Some(sb);
            surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
            let active = matches!(app.drag, DragState::InspectorScroll { .. })
                || app.hover_pt.is_some_and(|(mx, my)| sb.hit_track(mx, my));
            let col = if active {
                if pal.light {
                    (0x92, 0x9c, 0xad)
                } else {
                    (0x6e, 0x7e, 0x9c)
                }
            } else {
                pal.scroll_thumb
            };
            theme_ts::fill_rounded_rect(
                surf,
                sb.track_x,
                sb.thumb_y,
                sb.track_w,
                sb.thumb_h,
                sb.track_w / 2,
                col,
            );
        }
    }

    // 4. Pinned Action Footer
    surf.fill_rect(r.x, footer_y, r.w, footer_h, pal.sidebar);
    surf.fill_rect(r.x, footer_y, r.w, bdr, pal.hairline);

    let bgap = theme_ts::px(8, s);
    let bh = theme_ts::px(30, s);
    let mut fy = footer_y + theme_ts::px(10, s);

    // Row 1: Run/Stop + Enable/Disable
    let half_bw = (iw - bgap) / 2;
    let (r1_key, r1_lbl, r1_kind, r1_en) = if t.running {
        ("end", "Stop Task", BtnKind::Danger, app.allowed("end", Some(t)))
    } else {
        ("run", "Run Now", BtnKind::Primary, app.allowed("run", Some(t)))
    };
    let r1 = Rect::new(r.x + pad, fy, half_bw, bh);
    dialogs::draw_pill_button(surf, text, r1, r1_lbl, r1_kind, hover(r1), r1_en, s, pal);
    hits.inspector_actions.push((r1_key.to_string(), r1, r1_en));

    let (r2_key, r2_lbl, r2_en) = if t.enabled {
        ("disable", "Disable", app.allowed("disable", Some(t)))
    } else {
        ("enable", "Enable", app.allowed("enable", Some(t)))
    };
    let r2 = Rect::new(r.x + pad + half_bw + bgap, fy, half_bw, bh);
    dialogs::draw_pill_button(surf, text, r2, r2_lbl, BtnKind::Secondary, hover(r2), r2_en, s, pal);
    hits.inspector_actions.push((r2_key.to_string(), r2, r2_en));
    fy += bh + theme_ts::px(8, s);

    // Row 2: Edit + Properties + Delete
    let third_w = (iw - bgap * 2) / 3;
    let (edit_key, edit_en) = if t.owned && t.has_op("edit") {
        ("properties", true)
    } else if t.has_op("change") {
        ("change", true)
    } else {
        ("change", false)
    };
    let eb = Rect::new(r.x + pad, fy, third_w, bh);
    dialogs::draw_pill_button(surf, text, eb, "Edit", BtnKind::Secondary, hover(eb), edit_en, s, pal);
    hits.inspector_actions.push((edit_key.to_string(), eb, edit_en));

    let pb = Rect::new(r.x + pad + third_w + bgap, fy, third_w, bh);
    dialogs::draw_pill_button(surf, text, pb, "Properties", BtnKind::Secondary, hover(pb), true, s, pal);
    hits.inspector_actions.push(("properties".to_string(), pb, true));

    let del_en = app.allowed("delete", Some(t));
    let db = Rect::new(r.x + pad + (third_w + bgap) * 2, fy, iw - (third_w + bgap) * 2, bh);
    dialogs::draw_pill_button(surf, text, db, "Delete", BtnKind::Danger, hover(db), del_en, s, pal);
    hits.inspector_actions.push(("delete".to_string(), db, del_en));

    // Optional Row 3: Export / Revert / NFUA Startup
    if has_extra_row {
        fy += bh + theme_ts::px(8, s);
        let mut extras: Vec<(&str, &str)> = Vec::new();
        if t.has_op("export") {
            extras.push(("export", "Export"));
        }
        if t.has_op("revert") {
            extras.push(("revert", "Revert Schedule"));
        }
        if t.has_op("autoruns") {
            extras.push(("autoruns", "Open NFUA Startup"));
        }
        let n = extras.len() as i32;
        if n > 0 {
            let ew = (iw - bgap * (n - 1)) / n;
            for (i, (ek, el)) in extras.into_iter().enumerate() {
                let er = Rect::new(r.x + pad + i as i32 * (ew + bgap), fy, ew, bh);
                dialogs::draw_pill_button(surf, text, er, el, BtnKind::Secondary, hover(er), true, s, pal);
                hits.inspector_actions.push((ek.to_string(), er, true));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Context & Overflow Menu Builders
// ---------------------------------------------------------------------------

fn build_overflow_menu_items(app: &AppState) -> Vec<MenuItem> {
    let cur_theme = app
        .cfg
        .data
        .get("theme")
        .and_then(Value::as_str)
        .unwrap_or("follow");
    vec![
        MenuItem::action("create", "New Task...").with_shortcut("Ctrl+N"),
        MenuItem::action("basic", "Guided Basic Task Wizard..."),
        MenuItem::Separator,
        MenuItem::action("toggle_pane", "Show Inspector Drawer").with_mark(if app.show_actions {
            MenuMark::Check
        } else {
            MenuMark::None
        }),
        MenuItem::submenu(
            "Theme",
            vec![
                MenuItem::action("theme_follow", "Follow Shell").with_mark(if cur_theme == "follow" {
                    MenuMark::Radio
                } else {
                    MenuMark::None
                }),
                MenuItem::action("theme_dark", "Dark").with_mark(if cur_theme == "dark" {
                    MenuMark::Radio
                } else {
                    MenuMark::None
                }),
                MenuItem::action("theme_light", "Light").with_mark(if cur_theme == "light" {
                    MenuMark::Radio
                } else {
                    MenuMark::None
                }),
            ],
        ),
        MenuItem::action("refresh", "Refresh").with_shortcut("F5"),
        MenuItem::Separator,
        MenuItem::action("about", "About Task Scheduler"),
        MenuItem::action("exit", "Exit").with_shortcut("Alt+F4"),
    ]
}

fn build_task_menu_items(app: &AppState, t: &Task) -> Vec<MenuItem> {
    let mut items = vec![
        MenuItem::action("run", "Run Now").with_enabled(app.allowed("run", Some(t))),
        MenuItem::action("end", "Stop").with_enabled(app.allowed("end", Some(t))),
    ];
    if t.enabled {
        items.push(MenuItem::action("disable", "Disable").with_enabled(app.allowed("disable", Some(t))));
    } else {
        items.push(MenuItem::action("enable", "Enable").with_enabled(app.allowed("enable", Some(t))));
    }
    if t.has_op("change") {
        items.push(MenuItem::action("change", "Edit Schedule / Command..."));
    }
    if t.has_op("revert") {
        items.push(MenuItem::action("revert", "Use unit file's default schedule"));
    }
    if t.has_op("export") {
        items.push(MenuItem::action("export", "Export..."));
    }
    items.push(MenuItem::Separator);
    items.push(MenuItem::action("properties", "Properties").with_shortcut("Enter"));
    items.push(
        MenuItem::action("delete", "Delete")
            .with_shortcut("Del")
            .with_enabled(app.allowed("delete", Some(t)))
            .with_danger(),
    );
    if t.has_op("autoruns") {
        items.push(MenuItem::Separator);
        items.push(MenuItem::action("autoruns", "Open NFUA Startup"));
    }
    items
}

// ---------------------------------------------------------------------------
// Action Execution (Preserves 100% of Guards, Warnings, Polkit, and Dialogs)
// ---------------------------------------------------------------------------

fn delete_question(t: &Task) -> String {
    if t.kind == "cron" {
        let line = t.cron.as_ref().map(|c| c.line).unwrap_or(0);
        return format!(
            "Are you sure you want to delete this task?\n\nLine {line} of your crontab is removed; a copy of the crontab is kept first."
        );
    }
    if t.owned {
        return "Are you sure you want to delete this task?".to_string();
    }
    let ud = model::unit_dir();
    if std::path::Path::new(&t.fragment).parent() == Some(ud.as_path()) {
        return format!(
            "Are you sure you want to delete this task?\n\n{} is moved to {} (its service file stays).",
            t.unit,
            model::app_data().join("deleted").display()
        );
    }
    format!(
        "Are you sure you want to delete this task?\n\n{} comes from a package: it is masked (systemd refuses to start it) until you unmask it.",
        t.unit
    )
}

#[allow(clippy::too_many_arguments)]
fn confirm_delete(
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    scale: f32,
    light: bool,
    q: &str,
    on_expose: &mut dyn FnMut(),
) -> bool {
    if let Ok(env_c) = env::var("NFUA_TASKSCHED_CONFIRM") {
        if env_c == "yes" {
            return true;
        }
        if env_c == "no" {
            return false;
        }
    }
    common_dialogs::show_confirm_dialog(
        conn,
        screen_num,
        parent,
        text,
        scale,
        light,
        &ConfirmOpts {
            title: TITLE,
            heading: "Delete Task",
            body: q,
            confirm_label: "Yes",
            cancel_label: "No",
            danger: true,
        },
        on_expose,
    )
}

/// Start a helper program (file opener, NFUA Startup) and reap it in the background,
/// so it does not stay behind as a zombie child for as long as Task Scheduler runs.
/// Returns the child's pid.
fn spawn_reaped(cmd: &mut Command) -> io::Result<u32> {
    let mut child = cmd.spawn()?;
    let pid = child.id();
    let _ = std::thread::Builder::new()
        .name("reap-helper".to_string())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(pid)
}

fn open_unit_file_external(t: &Task) -> Result<(), String> {
    let path = t.paths.first().map(String::as_str).unwrap_or("");
    if path.is_empty() || !std::path::Path::new(path).exists() {
        return Err(format!("The unit file of {} was not found.", t.name));
    }
    let opener = env::var("NFUA_TASKSCHED_OPENER")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "xdg-open".to_string());
    let mut cmd = Command::new(&opener);
    cmd.arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (k, _) in env::vars() {
        if k.starts_with("NFUA_TASKSCHED_") {
            cmd.env_remove(&k);
        }
    }
    spawn_reaped(&mut cmd)
        .map(|_| ())
        .map_err(|e| format!("The unit file could not be opened: {e}"))
}

fn open_autoruns_external() -> Result<(), String> {
    let cand = units::find_in_path("nfua-startup")
        .ok_or_else(|| "NFUA Startup is not installed.".to_string())?;
    let mut cmd = Command::new(cand);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (k, _) in env::vars() {
        if k.starts_with("NFUA_TASKSCHED_") {
            cmd.env_remove(&k);
        }
    }
    spawn_reaped(&mut cmd)
        .map(|_| ())
        .map_err(|e| format!("NFUA Startup could not be started: {e}"))
}

#[allow(clippy::too_many_arguments)]
fn execute_action(
    key: &str,
    app: &mut AppState,
    conn: &RustConnection,
    screen_num: usize,
    parent: Window,
    text: &mut TextEngine,
    clip: &mut ClipboardManager,
    on_expose: &mut dyn FnMut(),
) {
    let pal = app.palette();
    let scale = app.scale;

    match key {
        "exit" => {
            app.quit = true;
            return;
        }
        "pane" | "toggle_pane" => {
            app.set_actions_pane(!app.show_actions, true);
            return;
        }
        "theme_follow" => {
            app.set_theme("follow");
            return;
        }
        "theme_dark" => {
            app.set_theme("dark");
            return;
        }
        "theme_light" => {
            app.set_theme("light");
            return;
        }
        "refresh" => {
            app.rescan();
            return;
        }
        "help" | "about" => {
            let footer = format!(
                "Tasks created here are user timers named {}*; changes are logged to {}.",
                units::PREFIX,
                model::log_path().display()
            );
            common_dialogs::show_about_dialog(
                conn,
                screen_num,
                parent,
                text,
                scale,
                pal.light,
                &AboutInfo {
                    app_name: "Task Scheduler",
                    version: env!("CARGO_PKG_VERSION"),
                    summary: "Modern schedule & automation manager for systemd user timers, system timers, cron jobs, and login tasks.",
                    bullets: &[
                        "Filter tasks by category, live status, or instant full-text search",
                        "Toggle tasks on/off or trigger Run Now directly from each task card",
                        "Inspect commands, raw directives, timestamps, and journal history",
                        "System timers and cron jobs require confirmation and polkit authentication",
                    ],
                    shortcuts: &[
                        ("Ctrl+F / /", "Focus live search"),
                        ("Ctrl+N", "Create a new task"),
                        ("F5", "Refresh task list"),
                        ("Enter", "Open selected task properties"),
                        ("Delete", "Delete selected task"),
                    ],
                    footer: &footer,
                },
                on_expose,
            );
            return;
        }
        "basic" => {
            if let Some(res) = dialogs::show_basic_wizard(
                conn,
                screen_num,
                parent,
                text,
                clip,
                scale,
                &pal,
                on_expose,
            ) {
                match app.changes.create(&res.spec) {
                    Ok(tname) => {
                        app.rescan();
                        app.select_task_by_id(&format!("user:{tname}"));
                        if res.open_props {
                            execute_action(
                                "properties",
                                app,
                                conn,
                                screen_num,
                                parent,
                                text,
                                clip,
                                on_expose,
                            );
                        }
                    }
                    Err(e) => {
                        dialogs::show_info_box(
                            conn,
                            screen_num,
                            parent,
                            text,
                            scale,
                            &pal,
                            TITLE,
                            &e,
                            on_expose,
                        );
                    }
                }
            }
            return;
        }
        "create" => {
            let st = TaskDialogState::for_create(None);
            if let TaskDialogOutcome::Accepted(spec) = dialogs::show_task_dialog(
                conn,
                screen_num,
                parent,
                text,
                clip,
                scale,
                &pal,
                st,
                None,
                on_expose,
            ) {
                match app.changes.create(&spec) {
                    Ok(tname) => {
                        app.rescan();
                        app.select_task_by_id(&format!("user:{tname}"));
                    }
                    Err(e) => {
                        dialogs::show_info_box(
                            conn,
                            screen_num,
                            parent,
                            text,
                            scale,
                            &pal,
                            TITLE,
                            &e,
                            on_expose,
                        );
                    }
                }
            }
            return;
        }
        _ => {}
    }

    let Some(task) = app.current_task().cloned() else {
        return;
    };
    if !app.allowed(key, Some(&task)) {
        return;
    }

    match key {
        "properties" => {
            let editable = task.owned && task.has_op("edit");
            let mut reason = if editable {
                String::new()
            } else {
                let mut r = "This task was not created in Task Scheduler: these pages are read-only. ".to_string();
                if task.kind == "logon" {
                    r.push_str("Use NFUA Startup to change login programs.");
                } else if task.has_op("change") && task.kind == "cron" {
                    r.push_str("Use Edit in the Inspector to modify this cron line.");
                } else if task.has_op("change") {
                    r.push_str("Use Edit in the Inspector to override triggers or command via a drop-in.");
                } else {
                    r.push_str("This cron file is read-only.");
                }
                if task.admin {
                    r.push_str(" System tasks require confirmation and polkit authentication.");
                }
                r
            };
            let hist = if task.kind == "timer" {
                model::history(&app.tools, &task, 300)
            } else {
                None
            };
            let st =
                TaskDialogState::for_properties(&task, editable, std::mem::take(&mut reason), hist);
            match dialogs::show_task_dialog(
                conn,
                screen_num,
                parent,
                text,
                clip,
                scale,
                &pal,
                st,
                Some(&task),
                on_expose,
            ) {
                TaskDialogOutcome::Accepted(spec) if editable => {
                    if let Err(e) = app.changes.update(&task, &spec) {
                        dialogs::show_info_box(
                            conn, screen_num, parent, text, scale, &pal, TITLE, &e, on_expose,
                        );
                    }
                    app.rescan();
                }
                TaskDialogOutcome::OpenUnitFile => {
                    if let Err(e) = open_unit_file_external(&task) {
                        dialogs::show_info_box(
                            conn, screen_num, parent, text, scale, &pal, TITLE, &e, on_expose,
                        );
                    }
                }
                _ => {}
            }
        }
        "autoruns" => {
            if let Err(e) = open_autoruns_external() {
                dialogs::show_info_box(
                    conn, screen_num, parent, text, scale, &pal, TITLE, &e, on_expose,
                );
            }
        }
        "export" => {
            let Some(dest) = dialogs::pick_export_folder(
                conn,
                screen_num,
                parent,
                text,
                clip,
                scale,
                &pal,
                &model::home_dir(),
                on_expose,
            ) else {
                return;
            };
            match app.changes.export(&task, &dest) {
                Ok(files) => {
                    let names: Vec<String> =
                        files.iter().map(|p| p.display().to_string()).collect();
                    dialogs::show_info_box(
                        conn,
                        screen_num,
                        parent,
                        text,
                        scale,
                        &pal,
                        TITLE,
                        &format!("Exported task files:\n{}", names.join("\n")),
                        on_expose,
                    );
                }
                Err(e) => {
                    dialogs::show_info_box(
                        conn, screen_num, parent, text, scale, &pal, TITLE, &e, on_expose,
                    );
                }
            }
        }
        "change" => {
            if task.kind == "cron" {
                let Some(val) = dialogs::show_cron_edit_dialog(
                    conn, screen_num, parent, text, clip, scale, &pal, &task, on_expose,
                ) else {
                    return;
                };
                let confirmed = if let Some(w) = model::warning(&task, "change", &app.tools) {
                    if !dialogs::show_warning_box(
                        conn, screen_num, parent, text, scale, &pal, &w.head, &w.text, on_expose,
                    ) {
                        return;
                    }
                    true
                } else {
                    false
                };
                if let Err(e) = app.changes.change_cron(&task, &val, confirmed) {
                    dialogs::show_info_box(
                        conn,
                        screen_num,
                        parent,
                        text,
                        scale,
                        &pal,
                        TITLE,
                        &format!("{e}\n\nNothing else was changed."),
                        on_expose,
                    );
                }
                app.rescan();
            } else {
                let Some(val) = dialogs::show_timer_edit_dialog(
                    conn, screen_num, parent, text, clip, scale, &pal, &task, on_expose,
                ) else {
                    return;
                };
                let confirmed = if let Some(w) = model::warning(&task, "change", &app.tools) {
                    if !dialogs::show_warning_box(
                        conn, screen_num, parent, text, scale, &pal, &w.head, &w.text, on_expose,
                    ) {
                        return;
                    }
                    true
                } else {
                    false
                };
                if let Err(e) = app.changes.change_timer(&task, &val, confirmed) {
                    dialogs::show_info_box(
                        conn,
                        screen_num,
                        parent,
                        text,
                        scale,
                        &pal,
                        TITLE,
                        &format!("{e}\n\nNothing else was changed."),
                        on_expose,
                    );
                }
                app.rescan();
            }
        }
        "run" | "end" | "enable" | "disable" | "delete" | "revert" => {
            let confirmed = if let Some(w) = model::warning(&task, key, &app.tools) {
                if !dialogs::show_warning_box(
                    conn, screen_num, parent, text, scale, &pal, &w.head, &w.text, on_expose,
                ) {
                    return;
                }
                true
            } else {
                if key == "delete" {
                    let q = delete_question(&task);
                    if !confirm_delete(
                        conn, screen_num, parent, text, scale, pal.light, &q, on_expose,
                    ) {
                        return;
                    }
                }
                false
            };
            let res = match key {
                "run" => app.changes.run(&task, confirmed),
                "end" => app.changes.end(&task, confirmed),
                "enable" => app.changes.enable(&task, confirmed),
                "disable" => app.changes.disable(&task, confirmed),
                "delete" => app.changes.delete(&task, confirmed),
                "revert" => app.changes.revert(&task, confirmed),
                _ => Ok(String::new()),
            };
            if let Err(e) = res {
                dialogs::show_info_box(
                    conn,
                    screen_num,
                    parent,
                    text,
                    scale,
                    &pal,
                    TITLE,
                    &format!("{e}\n\nNothing else was changed."),
                    on_expose,
                );
            }
            app.rescan();
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Computer Management XEmbed wire helper (optional when --embed-into is set)
// ---------------------------------------------------------------------------

struct EmbedWire {
    out: std::fs::File,
    rx: Receiver<Option<String>>,
}

impl EmbedWire {
    fn start(wid: Window, has_pane: bool) -> io::Result<Self> {
        let dup_fd = unsafe { libc::dup(1) };
        if dup_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        unsafe {
            libc::dup2(2, 1);
        }
        use std::os::fd::FromRawFd;
        let mut out = unsafe { std::fs::File::from_raw_fd(dup_fd) };
        let hello = json!({
            "proto": 1,
            "wid": wid,
            "pid": std::process::id(),
            "app": units::APP,
            "pane": has_pane,
            "tree": true,
            "toolbar": true,
        });
        let _ = writeln!(out, "EMBED {}", hello);
        let _ = out.flush();

        let (tx, rx) = mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("embed-stdin".to_string())
            .spawn(move || {
                let stdin = io::stdin();
                for line in stdin.lock().lines() {
                    match line {
                        Ok(l) => {
                            if tx.send(Some(l)).is_err() {
                                break;
                            }
                            crate::wake::notify();
                        }
                        Err(_) => break,
                    }
                }
                let _ = tx.send(None);
                crate::wake::notify();
            });
        Ok(Self { out, rx })
    }

    fn send_line(&mut self, line: &str) {
        let _ = writeln!(self.out, "{line}");
        let _ = self.out.flush();
    }
}

// ---------------------------------------------------------------------------
// Main GUI Entry Point
// ---------------------------------------------------------------------------

pub fn run_gui(opts: RunOptions) -> i32 {
    let sock_path = ipc::socket_path(units::APP, false);
    let _lock = if opts.embed.is_none()
        && !opts.standalone
        && opts.shot_path.is_none()
        && opts.shot_create_path.is_none()
    {
        match InstanceLock::acquire_app(units::APP) {
            Ok(Some(l)) => Some(l),
            Ok(None) => {
                let msg = if let Some(ref sel) = opts.select {
                    format!("SELECT\t{sel}")
                } else if let Some(ref cr) = opts.create {
                    format!("CREATE\t{}", serde_json::to_string(cr).unwrap_or_default())
                } else {
                    "SHOW".to_string()
                };
                return if ipc::hand_over(
                    &sock_path,
                    &msg,
                    Duration::from_secs(8),
                    Duration::from_secs(5),
                )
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

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            if opts.embed.is_some() {
                eprintln!("{}: cannot embed: {e}", units::APP);
            } else {
                eprintln!("{}: cannot connect to X11 display: {e}", units::APP);
            }
            return 1;
        }
    };

    let scale = shm_surface::detect_scale_strict(Some(&conn), screen_num);
    let geom_store = WindowGeomStore::for_app(units::APP).ok();
    let default_w = theme_ts::px(1060, scale) as u32;
    let default_h = theme_ts::px(650, scale) as u32;

    let (win_x, win_y, win_w, win_h) = if opts.embed.is_some() {
        (0, 0, default_w, default_h)
    } else if opts.standalone || opts.shot_path.is_some() || opts.shot_create_path.is_some() {
        window_geom::clamp_to_workarea(&conn, screen_num, 60, 40, default_w, default_h, 640, 420)
    } else {
        let g = geom_store
            .as_ref()
            .and_then(|s| s.load("main", scale))
            .unwrap_or(SavedGeom::new(100, 80, default_w, default_h, false, scale));
        window_geom::clamp_to_workarea(&conn, screen_num, g.x, g.y, g.w, g.h, 640, 420)
    };

    let root = conn.setup().roots[screen_num].root;
    let depth = conn.setup().roots[screen_num].root_depth;
    let event_mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW;

    let (win, gc, wm_delete_atom, wm_protocols_atom, transient_parent) =
        if let Some(ref emb) = opts.embed {
            let Ok(wid) = conn.generate_id() else {
                eprintln!("{}: cannot embed: X11 id exhausted", units::APP);
                return 1;
            };
            let aux = CreateWindowAux::new()
                .background_pixmap(BackPixmap::NONE)
                .bit_gravity(Gravity::NORTH_WEST)
                .event_mask(event_mask);
            if let Err(e) = conn.create_window(
                depth,
                wid,
                emb.slot,
                0,
                0,
                win_w.min(u16::MAX as u32) as u16,
                win_h.min(u16::MAX as u32) as u16,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &aux,
            ) {
                eprintln!("{}: cannot embed: {e}", units::APP);
                return 1;
            }
            if let Some(a) = conn
                .intern_atom(false, b"_XEMBED_INFO")
                .ok()
                .and_then(|c| c.reply().ok())
            {
                let _ = conn.change_property32(PropMode::REPLACE, wid, a.atom, a.atom, &[0, 1]);
            }
            let Ok(gc) = conn.generate_id() else {
                return 1;
            };
            let _ = conn.create_gc(gc, wid, &CreateGCAux::new().graphics_exposures(0));
            (wid, gc, 0, 0, if emb.top != 0 { emb.top } else { wid })
        } else {
            let Ok(mwin) = window_geom::create_zero_flicker_window(
                &conn,
                screen_num,
                win_x,
                win_y,
                win_w,
                win_h,
                640,
                420,
                None,
                event_mask,
            ) else {
                eprintln!("{}: failed to create X11 window", units::APP);
                return 1;
            };
            window_geom::set_window_title(&conn, mwin.window, TITLE);
            window_geom::set_wm_class(&conn, mwin.window, units::APP, "TaskScheduler");
            (
                mwin.window,
                mwin.gc,
                mwin.wm_delete_window,
                mwin.wm_protocols,
                mwin.window,
            )
        };

    let mut app = AppState::new(&opts, scale, win_w as i32, win_h as i32);
    if let Some(ref sel) = opts.select {
        if let Some(t) = app.snap.find_task(sel).cloned() {
            app.select_task_by_id(&t.id);
        }
    }

    let Some(mut text) = TextEngine::new(None) else {
        eprintln!("{}: failed to initialize FreeType/Fontconfig text engine", units::APP);
        return 1;
    };
    text.set_mode(TextMode::from(app.theme_cache.snapshot().font_smoothing));
    let mut icons = IconLoader::new();
    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, win_w, win_h);
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut clip = match ClipboardManager::new(&conn) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}: clipboard init failed: {e}", units::APP);
            return 1;
        }
    };
    let pkeys = PhysicalKeys::from_connection(&conn);

    // Deterministic screenshot capture modes
    if let Some(ref path) = opts.shot_path {
        let _ = render_window(&mut surf, &mut text, &app);
        if let Some(parent_dir) = path.parent() {
            let _ = std::fs::create_dir_all(parent_dir);
        }
        let rc = match surf.save_png(path) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("{}: save_png failed: {e}", units::APP);
                1
            }
        };
        surf.release(&conn);
        cursors.release(&conn);
        let _ = conn.destroy_window(win);
        let _ = conn.flush();
        return rc;
    }
    if let Some(ref path) = opts.shot_create_path {
        let dw = theme_ts::px(600, scale) as u32;
        let dh = theme_ts::px(540, scale) as u32;
        let mut dsurf = ShmSurface::new(&conn);
        dsurf.ensure_size(&conn, dw, dh);
        let st = TaskDialogState::for_create(opts.create.as_ref());
        let pal = app.palette();
        let _ = dialogs::render_task_dialog_into(&mut dsurf, &mut text, &st, scale, &pal, None);
        if let Some(parent_dir) = path.parent() {
            let _ = std::fs::create_dir_all(parent_dir);
        }
        let rc = match dsurf.save_png(path) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("{}: save_png failed: {e}", units::APP);
                1
            }
        };
        dsurf.release(&conn);
        surf.release(&conn);
        cursors.release(&conn);
        let _ = conn.destroy_window(win);
        let _ = conn.flush();
        return rc;
    }

    // Paint initial frame BEFORE map_window (zero flash)
    let mut hits = render_window(&mut surf, &mut text, &app);
    let _ = conn.change_window_attributes(
        win,
        &ChangeWindowAttributesAux::new().background_pixmap(BackPixmap::NONE),
    );
    let _ = conn.map_window(win);
    let _ = surf.present(&conn, win, gc, depth);
    if opts.embed.is_none() {
        window_geom::raise_and_activate(&conn, root, win);
    }
    let _ = conn.flush();

    let mut embed_wire = if opts.embed.is_some() {
        EmbedWire::start(win, app.show_actions).ok()
    } else {
        None
    };

    let mut server = if opts.embed.is_none() && !opts.standalone {
        LineServer::bind(&sock_path).ok().flatten()
    } else {
        None
    };

    let (user_auto, sys_auto) = model::autostart_dirs();
    let etc = model::etc_root();
    let mut watch_paths = vec![
        model::unit_dir(),
        user_auto,
        etc.join("cron.d"),
        etc.join("crontab"),
        nfua_common_rs::theme::theme_file(),
        nfua_common_rs::theme::fonts_file(),
    ];
    watch_paths.extend(sys_auto);
    let mut fswatch = FileWatcher::new(&watch_paths).ok();

    let dbus_dirty = Arc::new(AtomicBool::new(false));
    let dbus_stop = Arc::new(AtomicBool::new(false));
    let watched_units: model::SharedWatchedUnits = Arc::new(std::sync::RwLock::new(
        model::WatchedUnits::from_snapshot(&app.snap),
    ));
    model::spawn_bus_watcher(
        Arc::clone(&dbus_dirty),
        Arc::clone(&dbus_stop),
        Arc::clone(&watched_units),
    );
    let mut watched_scan = app.scans;

    let debounce_ms: u64 = env::var("NFUA_TASKSCHED_DEBOUNCE_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(400);

    // Pre-filled `--create ...` modal on startup
    if let Some(ref pre_spec) = opts.create {
        let pal = app.palette();
        let st = TaskDialogState::for_create(Some(pre_spec));
        let mut on_expose = || {
            let _ = surf.present(&conn, win, gc, depth);
            let _ = conn.flush();
        };
        if let TaskDialogOutcome::Accepted(spec) = dialogs::show_task_dialog(
            &conn,
            screen_num,
            transient_parent,
            &mut text,
            &mut clip,
            scale,
            &pal,
            st,
            None,
            &mut on_expose,
        ) {
            match app.changes.create(&spec) {
                Ok(tname) => {
                    app.rescan();
                    app.select_task_by_id(&format!("user:{tname}"));
                }
                Err(e) => {
                    dialogs::show_info_box(
                        &conn,
                        screen_num,
                        transient_parent,
                        &mut text,
                        scale,
                        &pal,
                        TITLE,
                        &e,
                        &mut on_expose,
                    );
                }
            }
            hits = render_window(&mut surf, &mut text, &app);
            let _ = surf.present(&conn, win, gc, depth);
            let _ = conn.flush();
        }
    }

    let keys = build_keys();

    crate::wake::install_signals();
    let mut x_dead = false;
    while !app.quit {
        let mut dirty = false;
        crate::wake::drain();
        app.list_view_h = hits.list_rect.h;
        if crate::wake::stop_requested() {
            app.quit = true;
            break;
        }

        // A lost X connection makes the socket readable forever: stop instead of
        // spinning `poll` at 100 % CPU.
        while let Some(ev) = next_x_event(&conn, &mut x_dead) {
            match ev {
                Event::Expose(e) if e.window == win => {
                    let _ = surf.present(&conn, win, gc, depth);
                    let _ = conn.flush();
                }
                Event::ConfigureNotify(e) if e.window == win => {
                    let nw = (e.width as u32).max(200);
                    let nh = (e.height as u32).max(160);
                    if nw as i32 != app.width || nh as i32 != app.height {
                        app.width = nw as i32;
                        app.height = nh as i32;
                        surf.ensure_size(&conn, nw, nh);
                        dirty = true;
                    }
                }
                Event::ClientMessage(cm)
                    if cm.window == win
                        && wm_protocols_atom != 0
                        && cm.type_ == wm_protocols_atom
                        && cm.data.as_data32()[0] == wm_delete_atom =>
                {
                    app.quit = true;
                }
                Event::SelectionRequest(req) => {
                    clip.handle_selection_request(&conn, &req);
                }
                Event::SelectionClear(ev) => {
                    clip.handle_selection_clear(&ev);
                }
                Event::LeaveNotify(_) => {
                    if app.hover_pt.is_some() {
                        app.hover_pt = None;
                        dirty = true;
                    }
                }
                Event::MotionNotify(m) if m.event == win => {
                    let (mx, my) = (m.event_x as i32, m.event_y as i32);
                    app.hover_pt = Some((mx, my));
                    match app.drag {
                        DragState::InspectorSplit => {
                            app.inspector_w = (app.width - mx).clamp(
                                theme_ts::px(270, scale),
                                ((app.width * 46) / 100).max(theme_ts::px(270, scale)),
                            );
                            dirty = true;
                        }
                        DragState::ListScroll { grab_off } => {
                            if let Some(sb) = hits.list_vscroll {
                                app.list_scroll_y = sb.drag_scroll(my, grab_off);
                                dirty = true;
                            }
                        }
                        DragState::InspectorScroll { grab_off } => {
                            if let Some(sb) = hits.inspector_vscroll {
                                app.inspector_scroll_y = sb.drag_scroll(my, grab_off);
                                dirty = true;
                            }
                        }
                        DragState::None => {
                            let ck = if hits.inspector_split.contains(mx, my) {
                                CursorKind::ResizeEW
                            } else if hits.search_rect.contains(mx, my)
                                && !hits.search_clear_btn.contains(mx, my)
                            {
                                CursorKind::Text
                            } else if hits.new_task_btn.contains(mx, my)
                                || hits.refresh_btn.contains(mx, my)
                                || hits.inspector_btn.contains(mx, my)
                                || hits.more_btn.contains(mx, my)
                                || hits.search_clear_btn.contains(mx, my)
                                || hits.clear_filters_btn.contains(mx, my)
                                || hits.status_pills.iter().any(|(_, r)| r.contains(mx, my))
                                || hits.filter_chips.iter().any(|(_, r)| r.contains(mx, my))
                                || hits.card_toggle_btns.iter().any(|(_, _, r)| r.contains(mx, my))
                                || hits.card_run_btns.iter().any(|(_, _, r)| r.contains(mx, my))
                                || hits.inspector_tabs.iter().any(|(_, r)| r.contains(mx, my))
                                || hits
                                    .inspector_actions
                                    .iter()
                                    .any(|(_, r, en)| *en && r.contains(mx, my))
                                || hits.task_cards.iter().any(|(_, r)| r.contains(mx, my))
                            {
                                CursorKind::Pointer
                            } else {
                                CursorKind::Arrow
                            };
                            cursors.set(&conn, win, ck);
                            dirty = true;
                        }
                    }
                }
                Event::ButtonRelease(b) if b.event == win && b.detail == 1 => {
                    if app.drag != DragState::None {
                        let was_split = app.drag == DragState::InspectorSplit;
                        app.drag = DragState::None;
                        if was_split {
                            app.save_splitters();
                        }
                        dirty = true;
                    }
                }
                Event::ButtonPress(b) if b.event == win => {
                    let (mx, my) = (b.event_x as i32, b.event_y as i32);
                    // Wheel scrolling
                    if WheelCoalescer::dir_from_button(b.detail).is_some() {
                        let step = theme_ts::px(WHEEL_STEP_LPX, scale);
                        let delta = if matches!(b.detail, 4 | 6) { -step } else { step };
                        if hits.list_rect.contains(mx, my) {
                            // Same limit the renderer and the scrollbar use (the old local
                            // estimate overshot by one card gap, so the first notch back up
                            // after reaching the end did nothing).
                            let max_y = hits.list_vscroll.map_or(0, |sb| sb.max_scroll.max(0));
                            app.list_scroll_y = (app.list_scroll_y + delta).clamp(0, max_y);
                        } else if hits.inspector_rect.contains(mx, my) {
                            let max_y = hits.inspector_vscroll.map_or(0, |sb| sb.max_scroll);
                            app.inspector_scroll_y = (app.inspector_scroll_y + delta).clamp(0, max_y);
                        }
                        dirty = true;
                        continue;
                    }

                    // Right-click task context menu
                    if b.detail == 3 {
                        if hits.list_rect.contains(mx, my) {
                            for (tid, cr) in &hits.task_cards {
                                if cr.contains(mx, my) {
                                    app.selected_task_id = Some(tid.clone());
                                    app.history_for = None;
                                    app.ensure_history_if_needed();
                                    hits = render_window(&mut surf, &mut text, &app);
                                    let _ = surf.present(&conn, win, gc, depth);
                                    let _ = conn.flush();
                                    break;
                                }
                            }
                            if let Some(t) = app.current_task().cloned() {
                                let items = build_task_menu_items(&app, &t);
                                let pal = app.palette();
                                let mut on_exp = || {
                                    let _ = surf.present(&conn, win, gc, depth);
                                    let _ = conn.flush();
                                };
                                if let Some(picked) = show_context_menu_with_expose(
                                    &conn,
                                    screen_num,
                                    &mut text,
                                    &mut icons,
                                    &items,
                                    b.root_x as i32,
                                    b.root_y as i32,
                                    scale,
                                    None,
                                    Some(pal.light),
                                    Some(&mut on_exp),
                                ) {
                                    execute_action(
                                        &picked,
                                        &mut app,
                                        &conn,
                                        screen_num,
                                        transient_parent,
                                        &mut text,
                                        &mut clip,
                                        &mut on_exp,
                                    );
                                    dirty = true;
                                }
                            }
                        }
                        continue;
                    }

                    if b.detail != 1 {
                        continue;
                    }

                    // Scrollbar drag & track click-jump
                    if let Some(sb) = hits.list_vscroll {
                        if let Some((grab_off, jumped)) = sb.on_press(mx, my) {
                            if let Some(ns) = jumped {
                                app.list_scroll_y = ns;
                            }
                            app.drag = DragState::ListScroll { grab_off };
                            dirty = true;
                            continue;
                        }
                    }
                    if let Some(sb) = hits.inspector_vscroll {
                        if let Some((grab_off, jumped)) = sb.on_press(mx, my) {
                            if let Some(ns) = jumped {
                                app.inspector_scroll_y = ns;
                            }
                            app.drag = DragState::InspectorScroll { grab_off };
                            dirty = true;
                            continue;
                        }
                    }

                    // Search focus / clear
                    if !app.search.value.is_empty() && hits.search_clear_btn.contains(mx, my) {
                        app.search = TextField::new("", false);
                        app.list_scroll_y = 0;
                        app.search_focused = true;
                        dirty = true;
                        continue;
                    }
                    if hits.search_rect.contains(mx, my) {
                        app.search_focused = true;
                        dirty = true;
                        continue;
                    }
                    if app.search_focused {
                        app.search_focused = false;
                        dirty = true;
                    }

                    // Header Row 1 buttons
                    if hits.new_task_btn.contains(mx, my) {
                        let mut on_exp = || {
                            let _ = surf.present(&conn, win, gc, depth);
                            let _ = conn.flush();
                        };
                        execute_action(
                            "create",
                            &mut app,
                            &conn,
                            screen_num,
                            transient_parent,
                            &mut text,
                            &mut clip,
                            &mut on_exp,
                        );
                        dirty = true;
                        continue;
                    }
                    if hits.refresh_btn.contains(mx, my) {
                        app.rescan();
                        dirty = true;
                        continue;
                    }
                    if hits.inspector_btn.contains(mx, my) {
                        app.set_actions_pane(!app.show_actions, true);
                        dirty = true;
                        continue;
                    }
                    if hits.more_btn.contains(mx, my) {
                        let items = build_overflow_menu_items(&app);
                        let pal = app.palette();
                        let mut on_exp = || {
                            let _ = surf.present(&conn, win, gc, depth);
                            let _ = conn.flush();
                        };
                        if let Some(picked) = show_context_menu_with_expose(
                            &conn,
                            screen_num,
                            &mut text,
                            &mut icons,
                            &items,
                            b.root_x as i32,
                            b.root_y as i32 + theme_ts::px(14, scale),
                            scale,
                            None,
                            Some(pal.light),
                            Some(&mut on_exp),
                        ) {
                            execute_action(
                                &picked,
                                &mut app,
                                &conn,
                                screen_num,
                                transient_parent,
                                &mut text,
                                &mut clip,
                                &mut on_exp,
                            );
                            dirty = true;
                        }
                        continue;
                    }

                    // Status summary pill toggle
                    let mut hit_pill = false;
                    for &(sf, pr) in &hits.status_pills {
                        if pr.contains(mx, my) {
                            app.status_filter = if app.status_filter == Some(sf) {
                                None
                            } else {
                                Some(sf)
                            };
                            app.list_scroll_y = 0;
                            let list = app.visible_tasks();
                            if !list
                                .iter()
                                .any(|t| Some(t.id.as_str()) == app.selected_task_id.as_deref())
                            {
                                app.selected_task_id = list.first().map(|t| t.id.clone());
                            }
                            hit_pill = true;
                            dirty = true;
                            break;
                        }
                    }
                    if hit_pill {
                        continue;
                    }

                    // Filter chips (`All`, `My Tasks`, `System Timers`, `Cron`, `At Login`)
                    let mut hit_chip = false;
                    for &(flt, cr) in &hits.filter_chips {
                        if cr.contains(mx, my) {
                            app.select_filter(flt);
                            hit_chip = true;
                            dirty = true;
                            break;
                        }
                    }
                    if hit_chip {
                        continue;
                    }

                    // Empty-state Clear Filters button
                    if hits.clear_filters_btn.contains(mx, my) {
                        app.search = TextField::new("", false);
                        app.status_filter = None;
                        app.select_filter(TaskFilter::All);
                        dirty = true;
                        continue;
                    }

                    // Inspector splitter drag
                    if hits.inspector_split.contains(mx, my) {
                        app.drag = DragState::InspectorSplit;
                        continue;
                    }

                    // Inline Card Toggle Switch
                    let mut card_action: Option<(String, &'static str)> = None;
                    for (tid, cur_en, tr) in &hits.card_toggle_btns {
                        if tr.contains(mx, my) {
                            card_action =
                                Some((tid.clone(), if *cur_en { "disable" } else { "enable" }));
                            break;
                        }
                    }
                    if card_action.is_none() {
                        for (tid, cur_run, br) in &hits.card_run_btns {
                            if br.contains(mx, my) {
                                card_action =
                                    Some((tid.clone(), if *cur_run { "end" } else { "run" }));
                                break;
                            }
                        }
                    }
                    if let Some((tid, act_key)) = card_action {
                        app.selected_task_id = Some(tid);
                        hits = render_window(&mut surf, &mut text, &app);
                        let _ = surf.present(&conn, win, gc, depth);
                        let _ = conn.flush();
                        let mut on_exp = || {
                            let _ = surf.present(&conn, win, gc, depth);
                            let _ = conn.flush();
                        };
                        execute_action(
                            act_key,
                            &mut app,
                            &conn,
                            screen_num,
                            transient_parent,
                            &mut text,
                            &mut clip,
                            &mut on_exp,
                        );
                        dirty = true;
                        continue;
                    }

                    // Task card click (select) & double-click (Properties)
                    let mut dbl_props = false;
                    let mut hit_card = false;
                    for (tid, cr) in &hits.task_cards {
                        if cr.contains(mx, my) {
                            let now = Instant::now();
                            if let Some((ref prev_id, prev_t)) = app.last_click {
                                if prev_id == tid
                                    && now.duration_since(prev_t) < Duration::from_millis(400)
                                {
                                    dbl_props = true;
                                }
                            }
                            app.last_click = Some((tid.clone(), now));
                            app.selected_task_id = Some(tid.clone());
                            app.inspector_scroll_y = 0;
                            app.history_for = None;
                            app.ensure_history_if_needed();
                            hit_card = true;
                            dirty = true;
                            break;
                        }
                    }
                    if dbl_props {
                        hits = render_window(&mut surf, &mut text, &app);
                        let _ = surf.present(&conn, win, gc, depth);
                        let _ = conn.flush();
                        let mut on_exp = || {
                            let _ = surf.present(&conn, win, gc, depth);
                            let _ = conn.flush();
                        };
                        execute_action(
                            "properties",
                            &mut app,
                            &conn,
                            screen_num,
                            transient_parent,
                            &mut text,
                            &mut clip,
                            &mut on_exp,
                        );
                        dirty = true;
                        continue;
                    }
                    if hit_card {
                        continue;
                    }

                    // Inspector tabs (`Details` | `History`)
                    let mut hit_tab = false;
                    for &(ti, tr) in &hits.inspector_tabs {
                        if tr.contains(mx, my) {
                            app.inspector_tab = ti;
                            app.inspector_scroll_y = 0;
                            app.ensure_history_if_needed();
                            hit_tab = true;
                            dirty = true;
                            break;
                        }
                    }
                    if hit_tab {
                        continue;
                    }

                    // Inspector Recent Activity jump
                    for (tid, rr) in &hits.recent_run_rows {
                        if rr.contains(mx, my) {
                            app.select_task_by_id(tid);
                            dirty = true;
                            break;
                        }
                    }

                    // Inspector footer action buttons
                    let mut insp_act = None;
                    for (k, ar, en) in &hits.inspector_actions {
                        if *en && ar.contains(mx, my) {
                            insp_act = Some(k.clone());
                            break;
                        }
                    }
                    if let Some(k) = insp_act {
                        let mut on_exp = || {
                            let _ = surf.present(&conn, win, gc, depth);
                            let _ = conn.flush();
                        };
                        execute_action(
                            &k,
                            &mut app,
                            &conn,
                            screen_num,
                            transient_parent,
                            &mut text,
                            &mut clip,
                            &mut on_exp,
                        );
                        dirty = true;
                    }
                }
                Event::KeyPress(k) if k.event == win => {
                    let shift = k.state.contains(KeyButMask::SHIFT);
                    let ctrl = k.state.contains(KeyButMask::CONTROL);
                    let ks_base = pkeys.group0_keysym(k.detail);
                    let ks = pkeys.shifted_keysym(k.detail, shift);

                    if app.search_focused {
                        if ks_base == XK_ESCAPE {
                            if !app.search.value.is_empty() {
                                app.search = TextField::new("", false);
                                app.list_scroll_y = 0;
                            } else {
                                app.search_focused = false;
                            }
                            dirty = true;
                        } else if matches!(ks_base, XK_RETURN | XK_KP_ENTER | XK_DOWN) {
                            app.search_focused = false;
                            dirty = true;
                        } else if app.search.handle_key(ks, ctrl, &mut clip, &conn, win) {
                            app.list_scroll_y = 0;
                            let list = app.visible_tasks();
                            if !list
                                .iter()
                                .any(|t| Some(t.id.as_str()) == app.selected_task_id.as_deref())
                            {
                                app.selected_task_id = list.first().map(|t| t.id.clone());
                            }
                            dirty = true;
                        }
                        continue;
                    }

                    match ks_base {
                        XK_F5 => {
                            app.rescan();
                            dirty = true;
                        }
                        0x0066 | 0x0046 if ctrl => {
                            app.search_focused = true;
                            dirty = true;
                        }
                        0x002f if !ctrl => {
                            app.search_focused = true;
                            dirty = true;
                        }
                        0x006e | 0x004e if ctrl => {
                            let mut on_exp = || {
                                let _ = surf.present(&conn, win, gc, depth);
                                let _ = conn.flush();
                            };
                            execute_action(
                                "create",
                                &mut app,
                                &conn,
                                screen_num,
                                transient_parent,
                                &mut text,
                                &mut clip,
                                &mut on_exp,
                            );
                            dirty = true;
                        }
                        XK_UP => {
                            let list = app.visible_tasks();
                            if let Some(cur) = app.selected_task_id.as_deref() {
                                if let Some(pos) = list.iter().position(|t| t.id == cur) {
                                    if pos > 0 {
                                        app.selected_task_id = Some(list[pos - 1].id.clone());
                                        app.inspector_scroll_y = 0;
                                        app.history_for = None;
                                        app.ensure_history_if_needed();
                                        app.scroll_selected_into_view();
                                        dirty = true;
                                    }
                                }
                            }
                        }
                        XK_DOWN => {
                            let list = app.visible_tasks();
                            if let Some(cur) = app.selected_task_id.as_deref() {
                                if let Some(pos) = list.iter().position(|t| t.id == cur) {
                                    if pos + 1 < list.len() {
                                        app.selected_task_id = Some(list[pos + 1].id.clone());
                                        app.inspector_scroll_y = 0;
                                        app.history_for = None;
                                        app.ensure_history_if_needed();
                                        app.scroll_selected_into_view();
                                        dirty = true;
                                    }
                                }
                            }
                        }
                        XK_RETURN | XK_KP_ENTER => {
                            let mut on_exp = || {
                                let _ = surf.present(&conn, win, gc, depth);
                                let _ = conn.flush();
                            };
                            execute_action(
                                "properties",
                                &mut app,
                                &conn,
                                screen_num,
                                transient_parent,
                                &mut text,
                                &mut clip,
                                &mut on_exp,
                            );
                            dirty = true;
                        }
                        XK_DELETE => {
                            let mut on_exp = || {
                                let _ = surf.present(&conn, win, gc, depth);
                                let _ = conn.flush();
                            };
                            execute_action(
                                "delete",
                                &mut app,
                                &conn,
                                screen_num,
                                transient_parent,
                                &mut text,
                                &mut clip,
                                &mut on_exp,
                            );
                            dirty = true;
                        }
                        0x0063 | 0x0043 if ctrl => {
                            if let Some(t) = app.current_task() {
                                let summary = format!(
                                    "{}\t{}\t{}\t{}",
                                    t.name,
                                    t.status,
                                    t.trigger_text(),
                                    t.last_result
                                );
                                clip.set_text(&conn, win, summary);
                            }
                        }
                        XK_ESCAPE => {
                            if app.drag != DragState::None {
                                app.drag = DragState::None;
                            } else if !app.search.value.is_empty() || app.status_filter.is_some() {
                                app.search = TextField::new("", false);
                                app.status_filter = None;
                                dirty = true;
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }

        // Poll IPC Unix socket server
        if let Some(ref mut srv) = server {
            let mut pending_create: Option<TaskSpec> = None;
            let mut pending_action: Option<String> = None;
            let mut pending_sets: Vec<(String, Value)> = Vec::new();
            srv.poll_once(|line, _pid| {
                if let Some(rest) = line.strip_prefix("DO ") {
                    if rest.trim() == "refresh" {
                        app.rescan();
                        dirty = true;
                        return Some("OK".to_string());
                    }
                    return Some(format!("ERR unknown action {}", rest.trim()));
                }
                let cfg_snap = std::cell::RefCell::new(app.cfg.data.clone());
                let st_snap = if line == "STATUS" {
                    Some(app.status_json())
                } else {
                    None
                };
                if let Some(r) = cli::serve_hook(
                    line,
                    &keys,
                    || cfg_snap.borrow().clone(),
                    |k, v| {
                        cfg_snap.borrow_mut().insert(k.to_string(), v.clone());
                        pending_sets.push((k.to_string(), v));
                        Ok(())
                    },
                    || st_snap.clone().unwrap_or_default(),
                ) {
                    return Some(r);
                }
                if line == "SHOW" {
                    window_geom::raise_and_activate(&conn, root, win);
                    let _ = conn.flush();
                    return Some("OK".to_string());
                }
                if let Some(q) = line.strip_prefix("SELECT\t") {
                    window_geom::raise_and_activate(&conn, root, win);
                    if let Some(t) = app.snap.find_task(q).cloned() {
                        app.select_task_by_id(&t.id);
                        dirty = true;
                        return Some(format!("OK {}", t.id));
                    }
                    return Some(format!("ERR no task matches {q}"));
                }
                if let Some(raw_json) = line.strip_prefix("CREATE\t") {
                    window_geom::raise_and_activate(&conn, root, win);
                    match serde_json::from_str::<TaskSpec>(raw_json) {
                        Ok(sp) => {
                            pending_create = Some(sp);
                            return Some("OK".to_string());
                        }
                        Err(_) => return Some("ERR bad task".to_string()),
                    }
                }
                if let Some(ak) = line.strip_prefix("ACTION\t") {
                    if app.allowed(ak, app.current_task()) {
                        pending_action = Some(ak.to_string());
                        return Some("OK".to_string());
                    }
                    return Some("ERR not available".to_string());
                }
                if line == "PING" {
                    return Some("OK".to_string());
                }
                if line == "QUIT" {
                    app.quit = true;
                    return Some("OK".to_string());
                }
                None
            });
            for (k, v) in pending_sets {
                if k == "theme" {
                    if let Some(s_val) = v.as_str() {
                        app.set_theme(s_val);
                        dirty = true;
                    }
                } else if k == "actions_pane" {
                    if let Some(b_val) = v.as_bool() {
                        app.set_actions_pane(b_val, true);
                        dirty = true;
                    }
                }
            }
            if let Some(sp) = pending_create {
                let pal = app.palette();
                let st = TaskDialogState::for_create(Some(&sp));
                let mut on_exp = || {
                    let _ = surf.present(&conn, win, gc, depth);
                    let _ = conn.flush();
                };
                if let TaskDialogOutcome::Accepted(spec) = dialogs::show_task_dialog(
                    &conn,
                    screen_num,
                    transient_parent,
                    &mut text,
                    &mut clip,
                    scale,
                    &pal,
                    st,
                    None,
                    &mut on_exp,
                ) {
                    if let Ok(tname) = app.changes.create(&spec) {
                        app.rescan();
                        app.select_task_by_id(&format!("user:{tname}"));
                    }
                    dirty = true;
                }
            }
            if let Some(ak) = pending_action {
                let mut on_exp = || {
                    let _ = surf.present(&conn, win, gc, depth);
                    let _ = conn.flush();
                };
                execute_action(
                    &ak,
                    &mut app,
                    &conn,
                    screen_num,
                    transient_parent,
                    &mut text,
                    &mut clip,
                    &mut on_exp,
                );
                dirty = true;
            }
        }

        // Poll Computer Management embed wire
        if let Some(ref mut ew) = embed_wire {
            while let Ok(msg) = ew.rx.try_recv() {
                match msg {
                    None => {
                        app.quit = true;
                    }
                    Some(line) => {
                        let trimmed = line.trim();
                        if trimmed == "@QUIT" || trimmed == "QUIT" {
                            app.quit = true;
                        } else if let Some(rest) = trimmed.strip_prefix("@PANE ") {
                            app.set_actions_pane(rest.trim() == "1", false);
                            ew.send_line("R OK");
                            dirty = true;
                        } else if trimmed == "@MENUS" || trimmed.starts_with("@MENUS ") {
                            ew.send_line("MENUS []");
                        } else if trimmed == "@TOOLBAR" || trimmed.starts_with("@TOOLBAR ") {
                            ew.send_line("TOOLBAR []");
                        } else if trimmed == "@TREE" || trimmed.starts_with("@TREE ") {
                            let tree = json!({
                                "t": "Task Scheduler (Local)", "p": "0", "x": true, "on": true,
                                "k": [{
                                    "t": "Task Scheduler Library", "p": "0/0", "x": true, "on": true,
                                    "k": model::FOLDERS[1..].iter().enumerate().map(|(i, f)| {
                                        json!({"t": f, "p": format!("0/0/{i}"), "x": false, "on": true, "k": []})
                                    }).collect::<Vec<_>>()
                                }]
                            });
                            ew.send_line(&format!("TREE {tree}"));
                        } else if let Some(path) = trimmed.strip_prefix("@TREESEL ") {
                            let p = path.trim();
                            if p == "0" {
                                app.select_nav(NavNode::Root);
                            } else if p == "0/0" {
                                app.select_nav(NavNode::Library);
                            } else if let Some(idx_s) = p.strip_prefix("0/0/") {
                                if let Ok(i) = idx_s.parse::<usize>() {
                                    if let Some(&f) = model::FOLDERS.get(i + 1) {
                                        app.select_nav(NavNode::Folder(f.to_string()));
                                    }
                                }
                            }
                            ew.send_line("R OK");
                            dirty = true;
                        } else if let Some(act_id) = trimmed.strip_prefix("@TRIGGER ") {
                            let mut on_exp = || {
                                let _ = surf.present(&conn, win, gc, depth);
                                let _ = conn.flush();
                            };
                            execute_action(
                                act_id.trim(),
                                &mut app,
                                &conn,
                                screen_num,
                                transient_parent,
                                &mut text,
                                &mut clip,
                                &mut on_exp,
                            );
                            ew.send_line("R OK");
                            dirty = true;
                        } else if trimmed == "PING" {
                            ew.send_line("R OK");
                        } else if trimmed == "STATUS" {
                            ew.send_line(&format!("R {}", Value::Object(app.status_json())));
                        } else {
                            ew.send_line("R OK");
                        }
                    }
                }
            }
        }

        // Watch inotify & D-Bus changes
        if let Some(ref mut fw) = fswatch {
            let changed = fw.drain_changes();
            if !changed.is_empty() {
                app.events += changed.len();
                if app.theme_cache.refresh() {
                    text.set_mode(TextMode::from(app.theme_cache.snapshot().font_smoothing));
                    dirty = true;
                }
                let non_theme = changed.iter().any(|p| {
                    p != &nfua_common_rs::theme::theme_file()
                        && p != &nfua_common_rs::theme::fonts_file()
                });
                if non_theme {
                    app.pending_rescan_at = Some(Instant::now() + Duration::from_millis(debounce_ms));
                }
            }
        }
        if dbus_dirty.swap(false, Ordering::Relaxed) {
            app.events += 1;
            app.pending_rescan_at = Some(Instant::now() + Duration::from_millis(debounce_ms));
        }

        let now = Instant::now();
        if app.pending_rescan_at.map(|t| now >= t).unwrap_or(false) {
            app.pending_rescan_at = None;
            app.rescan();
            dirty = true;
        } else if app.next_wake.map(|t| now >= t).unwrap_or(false) {
            app.rescan();
            dirty = true;
        }

        if app.scans != watched_scan {
            watched_scan = app.scans;
            if let Ok(mut w) = watched_units.write() {
                *w = model::WatchedUnits::from_snapshot(&app.snap);
            }
        }

        if dirty && !app.quit {
            hits = render_window(&mut surf, &mut text, &app);
            let _ = surf.present(&conn, win, gc, depth);
            let _ = conn.flush();
        }

        if app.quit {
            break;
        }

        let mut pfds = vec![libc::pollfd {
            fd: conn.stream().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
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
        if let Some(ref fw) = fswatch {
            pfds.push(libc::pollfd {
                fd: fw.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if x_dead {
            app.quit = true;
        }
        if crate::wake::read_fd() >= 0 {
            pfds.push(libc::pollfd {
                fd: crate::wake::read_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        // Idle = no timeout (0 wakeups/s): X events, IPC, inotify, D-Bus and the embed
        // wire all wake the loop through their fds / the wake pipe. Only a scheduled
        // rescan sets a deadline. Without the wake pipe fall back to a slow tick.
        let mut timeout_ms: i32 = if crate::wake::read_fd() >= 0 { -1 } else { 500 };
        if let Some(at) = app.pending_rescan_at {
            let rem = at.saturating_duration_since(Instant::now()).as_millis() as i32;
            timeout_ms = min_timeout(timeout_ms, rem.max(5));
        }
        if let Some(nw) = app.next_wake {
            let rem = nw
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(60_000) as i32;
            timeout_ms = min_timeout(timeout_ms, rem.max(20));
        }
        if app.quit {
            break;
        }
        unsafe {
            libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
        }
    }

    dbus_stop.store(true, Ordering::Relaxed);

    if opts.embed.is_none() && !opts.standalone {
        if let Some(ref store) = geom_store {
            if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, root, win) {
                let _ = store.save("main", SavedGeom::new(ox, oy, ow, oh, false, scale));
            }
        }
        app.save_splitters();
    }

    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    0
}

/// Next queued X event; marks `dead` (and returns `None`) when the connection is gone.
fn next_x_event(conn: &RustConnection, dead: &mut bool) -> Option<Event> {
    match conn.poll_for_event() {
        Ok(ev) => ev,
        Err(_) => {
            *dead = true;
            None
        }
    }
}

/// `min` for poll timeouts where a negative value means "no timeout".
fn min_timeout(cur: i32, other: i32) -> i32 {
    if cur < 0 {
        other
    } else {
        cur.min(other)
    }
}

#[allow(dead_code)]
pub fn _touch_configure_aux() -> ConfigureWindowAux {
    ConfigureWindowAux::new()
}

#[cfg(test)]
mod qa_tests {
    use super::*;

    fn row(op: &str, id: u32, corr: &str) -> HistoryRow {
        HistoryRow {
            level: "Information".to_string(),
            time: 0.0,
            event_id: id,
            category: "Trigger".to_string(),
            op: op.to_string(),
            correlation: corr.to_string(),
            message: String::new(),
        }
    }

    #[test]
    fn history_meta_has_no_stray_space_or_empty_parens() {
        let m = history_meta(&row("", 0, "aa36d9e7"));
        assert!(m.ends_with(" (aa36d9e7)"), "{m}");
        assert!(!m.contains("( "), "{m}");
        let m = history_meta(&row("Info", 102, "c133b681"));
        assert!(m.ends_with(" (Info #102 c133b681)"), "{m}");
        let m = history_meta(&row("", 0, ""));
        assert!(!m.contains('('), "{m}");
        assert!(m.starts_with("Trigger · "), "{m}");
    }

    #[test]
    fn cards_cut_by_the_list_edge_stay_clickable_only_where_visible() {
        let list = Rect::new(0, 100, 500, 300);
        // Half above the top edge: only the visible lower part is clickable.
        let r = clip_rows(Rect::new(10, 70, 480, 62), list).expect("partly visible");
        assert_eq!((r.y, r.h), (100, 32));
        // Cut by the bottom edge.
        let r = clip_rows(Rect::new(10, 370, 480, 62), list).expect("partly visible");
        assert_eq!((r.y, r.h), (370, 30));
        // Fully outside.
        assert!(clip_rows(Rect::new(10, 20, 480, 62), list).is_none());
        assert!(clip_rows(Rect::new(10, 400, 480, 62), list).is_none());
    }

    #[test]
    fn wheel_notch_moves_about_one_card() {
        // A card plus its gap is 70 lpx: one notch must move most of a card, not a third.
        assert!((50..=80).contains(&WHEEL_STEP_LPX));
    }

    #[test]
    fn helper_programs_are_reaped_not_left_as_zombies() {
        let pid = spawn_reaped(Command::new("true").stdin(Stdio::null())).expect("spawn true");
        let proc_dir = std::path::PathBuf::from(format!("/proc/{pid}"));
        let deadline = Instant::now() + Duration::from_secs(5);
        while proc_dir.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let state = std::fs::read_to_string(proc_dir.join("stat")).unwrap_or_default();
        assert!(!proc_dir.exists(), "child {pid} was not reaped: {state}");
    }

    #[test]
    fn auto_rescan_is_rate_limited_and_nan_safe() {
        assert_eq!(next_wake_delay(100.0, 100.0), MIN_AUTO_RESCAN_S);
        assert_eq!(next_wake_delay(90.0, 100.0), MIN_AUTO_RESCAN_S);
        assert_eq!(next_wake_delay(1.0e12, 0.0), 86400.0);
        assert_eq!(next_wake_delay(f64::INFINITY, 0.0), 86400.0);
        assert_eq!(next_wake_delay(f64::NAN, 0.0), 86400.0);
        assert!((next_wake_delay(160.0, 100.0) - 61.5).abs() < 1e-9);
        // Must be accepted by Duration (panics on NaN / negative).
        let _ = Duration::from_secs_f64(next_wake_delay(f64::NAN, f64::NAN));
    }

    #[test]
    fn poll_timeout_min_treats_negative_as_infinite() {
        assert_eq!(min_timeout(-1, 250), 250);
        assert_eq!(min_timeout(500, 20), 20);
        assert_eq!(min_timeout(20, 500), 20);
    }

    #[test]
    fn idle_main_loop_has_no_periodic_timeout() {
        let src = include_str!("ui.rs");
        let old = concat!("if opts.embed.is_some() { 50 } else { ", "500 }");
        assert!(!src.contains(old), "idle loop must sleep until an fd / the wake pipe fires");
        let bare = concat!("while let Ok(Some(ev)) = conn.", "poll_for_event()");
        assert!(!src.contains(bare), "X errors must end the loop (next_x_event)");
    }

    #[test]
    fn keyboard_scroll_shows_the_whole_selected_card() {
        let (pad, card, stride, view) = (24, 124, 140, 600);
        // Already visible: no move.
        assert_eq!(scroll_to_show(0, 1, pad, card, stride, view), 0);
        // Below the fold: card bottom + pad lands exactly on the view bottom.
        let sy = scroll_to_show(0, 5, pad, card, stride, view);
        assert_eq!(pad + 5 * stride + card + pad - sy, view);
        // Above: scroll up so the card top (with its padding) is visible.
        assert_eq!(scroll_to_show(2000, 3, pad, card, stride, view), 3 * stride);
        assert_eq!(scroll_to_show(50, 0, pad, card, stride, view), 0);
        // Tiny view never goes negative.
        assert!(scroll_to_show(0, 0, pad, card, stride, 1) >= 0);
    }
}
