//! Full 5-tab Resource Monitor UI engine matching `nfua_resmon/ui/{app,tabs,table,graph,look}.py`
//! 1:1 at 100%–200% HiDPI in both Dark and Light themes.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use nfua_common_rs::context_menu::{
    show_context_menu_with_expose, show_menubar_menu_with_expose, MenuItem, MenuMark, MenuOutcome,
};
use nfua_common_rs::dialogs::{self, AboutInfo, ConfirmOpts};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::ThemeMode;
use nfua_common_rs::window_geom;
use nfua_common_rs::xcursor::CursorKind;
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, Window};
use x11rb::rust_connection::RustConnection;

use crate::actions;
use crate::details;
use crate::firewall;
use crate::format::{self, bits, bps_text, kb, mb, n0, n2, pct0};
use crate::graph::{
    draw_text_clipped_vcenter, fmt_bits_top, fmt_bytes_top, fmt_faults_top, fmt_n0_top,
    fmt_n2_top, fmt_pct_top, render_graph, ClipRect, GraphSeries, GraphSize, GraphSpec,
};
use crate::palette::{ColorKey, Palette};
use crate::sampler::{MemStats, Proc, Sampler, StorageRow, Want};
use crate::table::{
    render_section_header, ColDef, HeaderPart, Rect, RowDim, SortVal, TableRow, TableState,
};
use crate::waitchain;

pub const APP_NAME: &str = "nfua-resmon";
pub const DISPLAY_NAME: &str = "Resource Monitor";
pub const VERSION: &str = "0.1.0";
pub const TAB_IDS: [&str; 5] = ["overview", "cpu", "memory", "disk", "network"];
pub const TAB_TITLES: [&str; 5] = ["Overview", "CPU", "Memory", "Disk", "Network"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeSetting {
    Follow,
    Light,
    Dark,
}

impl ThemeSetting {
    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "follow" => Some(Self::Follow),
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Follow => "follow",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

pub struct AccordionSection {
    pub id: &'static str,
    pub title: &'static str,
    pub open: bool,
    pub parts: Vec<HeaderPart>,
    pub table: Option<TableState>,
    pub weight: f32,
    pub header_rect: Rect,
    pub body_rect: Rect,
}

impl AccordionSection {
    fn with_table(
        id: &'static str,
        title: &'static str,
        cols: Vec<ColDef>,
        checkable: bool,
        open: bool,
        sort_col: usize,
        sort_desc: bool,
    ) -> Self {
        Self {
            id,
            title,
            open,
            parts: Vec::new(),
            table: Some(TableState::new(cols, checkable, sort_col, sort_desc)),
            weight: 1.0,
            header_rect: Rect::default(),
            body_rect: Rect::default(),
        }
    }

    fn custom(id: &'static str, title: &'static str, open: bool, weight: f32) -> Self {
        Self {
            id,
            title,
            open,
            parts: Vec::new(),
            table: None,
            weight,
            header_rect: Rect::default(),
            body_rect: Rect::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragMode {
    None,
    HSplit,
    VSplit { tab: usize, upper_idx: usize, lower_idx: usize, start_y: i32, start_h0: i32, start_h1: i32 },
    ColResize { tab: usize, sec: usize, col: usize, start_x: i32, start_w: i32 },
    TableVScroll { tab: usize, sec: usize, grab_off: i32 },
    TableHScroll { tab: usize, sec: usize, grab_off: i32 },
    GraphVScroll { grab_off: i32 },
}

pub struct PendingKill {
    pub due: Instant,
    pub targets: Vec<(u32, u64)>,
}

pub struct ResMonApp {
    pub sampler: Sampler,
    pub tab: usize,
    pub sections: [Vec<AccordionSection>; 5],
    pub ticked: HashSet<(u32, u64)>,
    pub monitoring: bool,
    pub have_want: Want,
    pub ticks: u64,
    pub last_tick_ms: f64,
    pub painted: bool,
    pub minimized: bool,
    pub visible: bool,
    pub window_focused: bool,
    pub graph_size: GraphSize,
    pub theme_setting: ThemeSetting,
    pub effective_mode: ThemeMode,
    pub accent_hex: String,
    pub pal: Palette,
    pub scale: f32,
    pub width: u32,
    pub height: u32,
    pub h_split_ratio: f32,
    pub graph_scroll: [i32; 5],
    pub graph_content_h: [i32; 5],
    pub focused_sec: [usize; 5],
    // Handles search (CPU tab)
    pub search_text: String,
    pub search_focused: bool,
    pub search_active: bool,
    pub search_note: String,
    pub search_rect: Rect,
    pub search_clear_rect: Rect,
    pub detail_for: Option<Vec<u32>>,
    // Cached storage & firewall
    pub storage_at: Option<Instant>,
    pub storage_rows: Vec<StorageRow>,
    pub fw_value: Option<Value>,
    pub fw_at: Option<Instant>,
    pub fw_rx: Option<Receiver<Value>>,
    // Delayed SIGKILL queue after SIGTERM
    pub pending_kills: Vec<PendingKill>,
    // Cached layout rects
    pub menubar_rects: [Rect; 4],
    pub tab_rects: [Rect; 5],
    pub hsplit_rect: Rect,
    pub vsplit_rects: Vec<(usize, usize, Rect)>,
    pub views_btn_rect: Rect,
    pub graph_vp_rect: Rect,
    pub graph_vscroll: Option<VScrollbar>,
    pub graph_vscroll_rect: Rect,
    pub graph_vthumb_rect: Rect,
    pub hover_pos: (i32, i32),
    pub drag: DragMode,
    pub gate_text: Option<String>,
    pub quit_requested: bool,
    pub config_dirty: bool,
}

fn cpu_cols() -> Vec<ColDef> {
    vec![
        ColDef::new("Image", false, 150),
        ColDef::new("PID", true, 60),
        ColDef::new("Description", false, 170),
        ColDef::new("Status", false, 80),
        ColDef::new("Threads", true, 62),
        ColDef::new("CPU", true, 48),
        ColDef::new("Average CPU", true, 86),
    ]
}

fn mem_cols() -> Vec<ColDef> {
    vec![
        ColDef::new("Image", false, 150),
        ColDef::new("PID", true, 60),
        ColDef::new("Hard Faults/sec", true, 104),
        ColDef::new("Commit (KB)", true, 90),
        ColDef::new("Working Set (KB)", true, 112),
        ColDef::new("Shareable (KB)", true, 100),
        ColDef::new("Private (KB)", true, 90),
    ]
}

fn disk_rate_cols() -> Vec<ColDef> {
    vec![
        ColDef::new("Image", false, 150),
        ColDef::new("PID", true, 60),
        ColDef::new("Read (B/sec)", true, 96),
        ColDef::new("Write (B/sec)", true, 96),
        ColDef::new("Total (B/sec)", true, 96),
    ]
}

fn net_rate_cols(with_addr: bool, addr_w: i32) -> Vec<ColDef> {
    let mut cols = vec![
        ColDef::new("Image", false, 150),
        ColDef::new("PID", true, 60),
    ];
    if with_addr {
        cols.push(ColDef::new("Address", false, addr_w));
    }
    cols.push(ColDef::new("Send (B/sec)", true, 96));
    cols.push(ColDef::new("Receive (B/sec)", true, 96));
    cols.push(ColDef::new("Total (B/sec)", true, 96));
    cols
}

fn build_sections() -> [Vec<AccordionSection>; 5] {
    // 0: Overview
    let overview = vec![
        AccordionSection::with_table("cpu", "CPU", cpu_cols(), true, true, 6, true),
        AccordionSection::with_table("disk", "Disk", disk_rate_cols(), false, true, 4, true),
        AccordionSection::with_table("network", "Network", net_rate_cols(true, 130), false, true, 5, true),
        AccordionSection::with_table("memory", "Memory", mem_cols(), false, true, 4, true),
    ];
    // 1: CPU
    let cpu = vec![
        AccordionSection::with_table("processes", "Processes", cpu_cols(), true, true, 6, true),
        AccordionSection::with_table(
            "services",
            "Services",
            vec![
                ColDef::new("Name", false, 160),
                ColDef::new("PID", true, 60),
                ColDef::new("Description", false, 220),
                ColDef::new("Status", false, 70),
                ColDef::new("Group", false, 60),
                ColDef::new("CPU", true, 48),
                ColDef::new("Average CPU", true, 86),
            ],
            false,
            true,
            6,
            true,
        ),
        AccordionSection::with_table(
            "handles",
            "Associated Handles",
            vec![
                ColDef::new("Image", false, 150),
                ColDef::new("PID", true, 60),
                ColDef::new("Type", false, 80),
                ColDef::new("Handle Name", false, 420),
            ],
            false,
            false,
            1,
            false,
        ),
        AccordionSection::with_table(
            "modules",
            "Associated Modules",
            vec![
                ColDef::new("Image", false, 150),
                ColDef::new("PID", true, 60),
                ColDef::new("Module Name", false, 180),
                ColDef::new("Version", false, 80),
                ColDef::new("Full Path", false, 360),
            ],
            false,
            false,
            2,
            false,
        ),
    ];
    // 2: Memory
    let mut mem_procs = AccordionSection::with_table("processes", "Processes", mem_cols(), true, true, 4, true);
    mem_procs.weight = 0.42;
    let memory = vec![
        mem_procs,
        AccordionSection::custom("physical", "Physical Memory", true, 0.58),
    ];
    // 3: Disk
    let disk = vec![
        AccordionSection::with_table(
            "processes",
            "Processes with Disk Activity",
            disk_rate_cols(),
            true,
            true,
            4,
            true,
        ),
        AccordionSection::with_table(
            "files",
            "Disk Activity",
            vec![
                ColDef::new("Image", false, 150),
                ColDef::new("PID", true, 60),
                ColDef::new("File", false, 330),
                ColDef::new("Read (B/sec)", true, 96),
                ColDef::new("Write (B/sec)", true, 96),
                ColDef::new("Total (B/sec)", true, 96),
            ],
            false,
            true,
            5,
            true,
        ),
        AccordionSection::with_table(
            "storage",
            "Storage",
            vec![
                ColDef::new("Logical Disk", false, 200),
                ColDef::new("Physical Disk", false, 100),
                ColDef::new("Active Time (%)", true, 104),
                ColDef::new("Available Space (MB)", true, 136),
                ColDef::new("Total Space (MB)", true, 120),
                ColDef::new("Disk Queue Length", true, 120),
            ],
            false,
            true,
            0,
            false,
        ),
    ];
    // 4: Network
    let network = vec![
        AccordionSection::with_table(
            "processes",
            "Processes with Network Activity",
            net_rate_cols(false, 0),
            true,
            true,
            4,
            true,
        ),
        AccordionSection::with_table(
            "activity",
            "Network Activity",
            net_rate_cols(true, 150),
            false,
            true,
            5,
            true,
        ),
        AccordionSection::with_table(
            "tcp",
            "TCP Connections",
            vec![
                ColDef::new("Image", false, 150),
                ColDef::new("PID", true, 60),
                ColDef::new("Local Address", false, 130),
                ColDef::new("Local Port", true, 74),
                ColDef::new("Remote Address", false, 130),
                ColDef::new("Remote Port", true, 84),
                ColDef::new("Packet Loss (%)", true, 100),
                ColDef::new("Latency (ms)", true, 86),
            ],
            false,
            true,
            0,
            false,
        ),
        AccordionSection::with_table(
            "listen",
            "Listening Ports",
            vec![
                ColDef::new("Image", false, 150),
                ColDef::new("PID", true, 60),
                ColDef::new("Address", false, 130),
                ColDef::new("Port", true, 60),
                ColDef::new("Protocol", false, 64),
                ColDef::new("Firewall Status", false, 160),
            ],
            false,
            false,
            3,
            false,
        ),
    ];
    [overview, cpu, memory, disk, network]
}

fn proc_dim(p: &Proc) -> RowDim {
    match p.status() {
        "Terminated" => RowDim::Ended,
        "Suspended" => RowDim::Suspended,
        _ => RowDim::Normal,
    }
}

fn proc_cpu_row(p: &Proc) -> TableRow {
    let status = p.status();
    let status_tr = i18n::tr(status);
    let cpu_r = p.cpu.round();
    TableRow {
        key: format!("{}:{}", p.pid, p.start),
        pid: Some(p.pid),
        start: Some(p.start),
        cells: vec![
            p.image.clone(),
            p.pid.to_string(),
            p.desc.clone(),
            status_tr.to_string(),
            n0(p.threads as f64),
            pct0(cpu_r),
            n2(p.cpu_avg),
        ],
        sort_vals: vec![
            SortVal::Text(p.image.to_lowercase()),
            SortVal::Num(p.pid as f64),
            SortVal::Text(p.desc.to_lowercase()),
            SortVal::Text(status_tr.to_lowercase()),
            SortVal::Num(p.threads as f64),
            SortVal::Num(cpu_r),
            SortVal::Num((p.cpu_avg * 100.0).round() / 100.0),
        ],
        dim: proc_dim(p),
    }
}

fn proc_mem_row(p: &Proc) -> TableRow {
    let hf = p.faults.round();
    TableRow {
        key: format!("{}:{}", p.pid, p.start),
        pid: Some(p.pid),
        start: Some(p.start),
        cells: vec![
            p.image.clone(),
            p.pid.to_string(),
            n0(hf),
            kb(p.commit),
            kb(p.ws),
            kb(p.share),
            kb(p.priv_bytes),
        ],
        sort_vals: vec![
            SortVal::Text(p.image.to_lowercase()),
            SortVal::Num(p.pid as f64),
            SortVal::Num(hf),
            SortVal::Num((p.commit / 1024) as f64),
            SortVal::Num((p.ws / 1024) as f64),
            SortVal::Num((p.share / 1024) as f64),
            SortVal::Num((p.priv_bytes / 1024) as f64),
        ],
        dim: proc_dim(p),
    }
}

fn proc_disk_row(p: &Proc) -> TableRow {
    let rd = p.rd.round();
    let wr = p.wr.round();
    let tot = rd + wr;
    TableRow {
        key: format!("{}:{}", p.pid, p.start),
        pid: Some(p.pid),
        start: Some(p.start),
        cells: vec![
            p.image.clone(),
            p.pid.to_string(),
            n0(rd),
            n0(wr),
            n0(tot),
        ],
        sort_vals: vec![
            SortVal::Text(p.image.to_lowercase()),
            SortVal::Num(p.pid as f64),
            SortVal::Num(rd),
            SortVal::Num(wr),
            SortVal::Num(tot),
        ],
        dim: proc_dim(p),
    }
}

fn proc_net_row(p: &Proc) -> TableRow {
    let s = p.net_s.round();
    let r = p.net_r.round();
    let tot = s + r;
    TableRow {
        key: format!("{}:{}", p.pid, p.start),
        pid: Some(p.pid),
        start: Some(p.start),
        cells: vec![
            p.image.clone(),
            p.pid.to_string(),
            n0(s),
            n0(r),
            n0(tot),
        ],
        sort_vals: vec![
            SortVal::Text(p.image.to_lowercase()),
            SortVal::Num(p.pid as f64),
            SortVal::Num(s),
            SortVal::Num(r),
            SortVal::Num(tot),
        ],
        dim: proc_dim(p),
    }
}

impl ResMonApp {
    pub fn new(
        scale: f32,
        width: u32,
        height: u32,
        graph_size: GraphSize,
        theme_setting: ThemeSetting,
        apps_mode: ThemeMode,
        accent_hex: String,
    ) -> Self {
        let effective_mode = match theme_setting {
            ThemeSetting::Follow => apps_mode,
            ThemeSetting::Light => ThemeMode::Light,
            ThemeSetting::Dark => ThemeMode::Dark,
        };
        let pal = Palette::for_mode(effective_mode, &accent_hex);
        Self {
            sampler: Sampler::new(None, None),
            tab: 0,
            sections: build_sections(),
            ticked: HashSet::new(),
            monitoring: true,
            have_want: Want::NONE,
            ticks: 0,
            last_tick_ms: 0.0,
            painted: false,
            minimized: false,
            visible: true,
            window_focused: true,
            graph_size,
            theme_setting,
            effective_mode,
            accent_hex,
            pal,
            scale,
            width,
            height,
            h_split_ratio: 760.0 / 1060.0,
            graph_scroll: [0; 5],
            graph_content_h: [0; 5],
            focused_sec: [0; 5],
            search_text: String::new(),
            search_focused: false,
            search_active: false,
            search_note: i18n::tr("Tick processes above to see their handles and modules, or search.").into(),
            search_rect: Rect::default(),
            search_clear_rect: Rect::default(),
            detail_for: None,
            storage_at: None,
            storage_rows: Vec::new(),
            fw_value: None,
            fw_at: None,
            fw_rx: None,
            pending_kills: Vec::new(),
            menubar_rects: [Rect::default(); 4],
            tab_rects: [Rect::default(); 5],
            hsplit_rect: Rect::default(),
            vsplit_rects: Vec::new(),
            views_btn_rect: Rect::default(),
            graph_vp_rect: Rect::default(),
            graph_vscroll: None,
            graph_vscroll_rect: Rect::default(),
            graph_vthumb_rect: Rect::default(),
            hover_pos: (-1, -1),
            drag: DragMode::None,
            gate_text: actions::gate(),
            quit_requested: false,
            config_dirty: false,
        }
    }

    pub fn px(&self, v: i32) -> i32 {
        ((v as f32) * self.scale).round() as i32
    }

    pub fn window_title(&self) -> String {
        if self.monitoring {
            i18n::tr(DISPLAY_NAME).to_string()
        } else if i18n::current_locale() == "en" {
            format!("{DISPLAY_NAME} (Monitoring Stopped)")
        } else {
            format!(
                "{} ({}: {})",
                i18n::tr(DISPLAY_NAME),
                i18n::tr("Monitoring"),
                i18n::tr("Stopped")
            )
        }
    }

    pub fn on_locale_changed(&mut self) {
        for tab_secs in &mut self.sections {
            for sec in tab_secs {
                if let Some(t) = sec.table.as_mut() {
                    t.widths_initialized = false;
                }
            }
        }
        self.detail_for = None;
        if self.search_active {
            self.run_handle_search();
        } else {
            if self.ticked.is_empty() {
                self.search_note = i18n::tr("Tick processes above to see their handles and modules, or search.").into();
            }
            self.refresh_tab_tables();
        }
    }

    pub fn current_tab_name(&self) -> &'static str {
        TAB_IDS[self.tab]
    }

    pub fn set_tab_by_name(&mut self, name: &str) -> bool {
        if let Some(idx) = TAB_IDS.iter().position(|&t| t == name) {
            if self.tab != idx {
                self.tab = idx;
                self.search_focused = false;
                self.tick_on_redraw();
            }
            return true;
        }
        false
    }

    pub fn update_theme(&mut self, apps_mode: ThemeMode, accent_hex: &str) {
        self.accent_hex = accent_hex.to_string();
        self.effective_mode = match self.theme_setting {
            ThemeSetting::Follow => apps_mode,
            ThemeSetting::Light => ThemeMode::Light,
            ThemeSetting::Dark => ThemeMode::Dark,
        };
        self.pal = Palette::for_mode(self.effective_mode, &self.accent_hex);
    }

    pub fn set_theme_setting(&mut self, setting: ThemeSetting, apps_mode: ThemeMode) {
        self.theme_setting = setting;
        self.effective_mode = match setting {
            ThemeSetting::Follow => apps_mode,
            ThemeSetting::Light => ThemeMode::Light,
            ThemeSetting::Dark => ThemeMode::Dark,
        };
        self.pal = Palette::for_mode(self.effective_mode, &self.accent_hex);
        self.config_dirty = true;
    }

    pub fn set_graph_size(&mut self, sz: GraphSize) {
        self.graph_size = sz;
        self.config_dirty = true;
    }

    pub fn restore_sections(&mut self, map: &Map<String, Value>) {
        for (ti, tab_id) in TAB_IDS.iter().enumerate() {
            for sec in &mut self.sections[ti] {
                let k = format!("{tab_id}.{}", sec.id);
                if let Some(b) = map.get(&k).and_then(Value::as_bool) {
                    sec.open = b;
                }
            }
        }
    }

    pub fn save_sections_map(&self) -> Map<String, Value> {
        let mut out = Map::new();
        for (ti, tab_id) in TAB_IDS.iter().enumerate() {
            for sec in &self.sections[ti] {
                out.insert(format!("{tab_id}.{}", sec.id), json!(sec.open));
            }
        }
        out
    }

    pub fn want_now(&self) -> Want {
        if !self.visible || self.minimized {
            Want::NONE
        } else {
            Want::for_tab(self.current_tab_name())
        }
    }

    pub fn tick_timer(&mut self) {
        if self.monitoring {
            self.do_tick(true);
        }
    }

    pub fn tick_on_redraw(&mut self) {
        if self.monitoring {
            self.do_tick(true);
        } else {
            let need = self.want_now();
            self.do_tick(need.has_missing_from(self.have_want));
        }
    }

    pub fn refresh_now(&mut self) {
        self.do_tick(true);
    }

    pub fn poll_background(&mut self) -> bool {
        let mut changed = false;
        // Poll async firewall response
        if let Some(ref rx) = self.fw_rx {
            if let Ok(val) = rx.try_recv() {
                self.fw_value = Some(val);
                self.fw_rx = None;
                changed = true;
            }
        }
        // Check delayed SIGKILL follow-ups
        let now = Instant::now();
        let mut remaining = Vec::new();
        for pk in self.pending_kills.drain(..) {
            if now >= pk.due {
                for (pid, st) in pk.targets {
                    if actions::alive(pid, st, &self.sampler.root) {
                        let _ = actions::kill(pid, Some(st), &self.sampler.root);
                    }
                }
                changed = true;
            } else {
                remaining.push(pk);
            }
        }
        self.pending_kills = remaining;
        if changed {
            self.refresh_tab_tables();
        }
        changed
    }

    fn do_tick(&mut self, sample: bool) {
        let t0 = Instant::now();
        let idle = !self.visible || self.minimized;
        if sample {
            let want = self.want_now();
            self.sampler.tick(want);
            if self.monitoring {
                self.have_want = want;
            } else {
                self.have_want = self.have_want.union(want);
            }
            self.ticks += 1;
        }
        if idle {
            self.last_tick_ms = t0.elapsed().as_secs_f64() * 1000.0;
            return;
        }
        // Drop ended PIDs from ticked set
        let alive: HashSet<(u32, u64)> = self
            .sampler
            .procs
            .values()
            .map(|p| (p.pid, p.start))
            .collect();
        self.ticked.retain(|k| alive.contains(k));
        self.refresh_tab_tables();
        self.last_tick_ms = t0.elapsed().as_secs_f64() * 1000.0;
    }

    pub fn ticked_pids(&self) -> HashSet<u32> {
        self.ticked.iter().map(|&(pid, _)| pid).collect()
    }

    pub fn ticked_names(&self) -> Vec<String> {
        let mut keys: Vec<(u32, u64)> = self.ticked.iter().copied().collect();
        keys.sort_unstable();
        let mut names = Vec::new();
        for (pid, st) in keys {
            if let Some(p) = self.sampler.procs.get(&pid) {
                if p.start == st {
                    names.push(p.image.clone());
                }
            }
        }
        names
    }

    fn filter_parts(&self) -> Vec<HeaderPart> {
        let names = self.ticked_names();
        if names.is_empty() {
            Vec::new()
        } else {
            let text = if i18n::current_locale() == "en" {
                format!("Filtered by {}", names.join(", "))
            } else {
                format!("{} {}", i18n::tr("Filter:"), names.join(", "))
            };
            vec![HeaderPart { color: None, text }]
        }
    }

    fn pid_passes_filter(&self, pid: Option<u32>) -> bool {
        if self.ticked.is_empty() {
            return true;
        }
        pid.map(|p| self.ticked.iter().any(|&(tp, _)| tp == p))
            .unwrap_or(false)
    }

    pub fn refresh_tab_tables(&mut self) {
        let fp = self.filter_parts();
        let ticked_pids = self.ticked_pids();
        let has_filter = !ticked_pids.is_empty();

        match self.tab {
            0 => {
                // Overview
                let all_procs: Vec<&Proc> = self.sampler.procs.values().collect();
                let cpu_rows: Vec<TableRow> = all_procs.iter().map(|p| proc_cpu_row(p)).collect();
                let disk_rows: Vec<TableRow> = all_procs
                    .iter()
                    .filter(|p| (!has_filter || ticked_pids.contains(&p.pid)) && (p.rd + p.wr) > 0.0)
                    .map(|p| proc_disk_row(p))
                    .collect();
                let net_rows: Vec<TableRow> = self
                    .sampler
                    .net_activity
                    .iter()
                    .filter(|a| !has_filter || ticked_pids.contains(&a.pid))
                    .map(|a| {
                        let s = a.send_bps.round();
                        let r = a.receive_bps.round();
                        let tot = a.total_bps.round();
                        let addr = i18n::tr_dyn(&a.address).into_owned();
                        TableRow {
                            key: format!("{}:{}", a.pid, a.address),
                            pid: Some(a.pid),
                            start: self.sampler.procs.get(&a.pid).map(|p| p.start),
                            cells: vec![
                                a.image.clone(),
                                a.pid.to_string(),
                                addr.clone(),
                                n0(s),
                                n0(r),
                                n0(tot),
                            ],
                            sort_vals: vec![
                                SortVal::Text(a.image.to_lowercase()),
                                SortVal::Num(a.pid as f64),
                                SortVal::Text(addr.to_lowercase()),
                                SortVal::Num(s),
                                SortVal::Num(r),
                                SortVal::Num(tot),
                            ],
                            dim: RowDim::Normal,
                        }
                    })
                    .collect();
                let mem_rows: Vec<TableRow> = all_procs
                    .iter()
                    .filter(|p| !has_filter || ticked_pids.contains(&p.pid))
                    .map(|p| proc_mem_row(p))
                    .collect();

                let freq_text = if self.sampler.freq_available {
                    if i18n::current_locale() == "en" {
                        format!("{}% Maximum Frequency", pct0(self.sampler.freq_pct))
                    } else {
                        format!("{}% {}", pct0(self.sampler.freq_pct), i18n::tr("maximum frequency"))
                    }
                } else {
                    i18n::tr("Maximum Frequency n/a").to_string()
                };
                let disk_io_sum = self.sampler.disk_total.0 + self.sampler.disk_total.1;
                let net_io_sum = self.sampler.net_total.0 + self.sampler.net_total.1;
                let net_util = self
                    .sampler
                    .adapters
                    .values()
                    .map(|a| a.util)
                    .fold(0.0f64, f64::max);

                let secs = &mut self.sections[0];
                if secs[0].open {
                    if let Some(t) = secs[0].table.as_mut() {
                        t.set_rows(cpu_rows, &self.ticked);
                    }
                }
                let en_loc = i18n::current_locale() == "en";
                secs[0].parts = vec![
                    HeaderPart {
                        color: Some(ColorKey::Cpu),
                        text: if en_loc {
                            format!("{}% CPU Usage", pct0(self.sampler.cpu_total))
                        } else {
                            format!("{}% {}", pct0(self.sampler.cpu_total), i18n::tr("CPU"))
                        },
                    },
                    HeaderPart { color: Some(ColorKey::Cpu2), text: freq_text },
                ];

                if secs[1].open {
                    if let Some(t) = secs[1].table.as_mut() {
                        t.set_rows(disk_rows, &self.ticked);
                    }
                }
                secs[1].parts = vec![
                    HeaderPart {
                        color: Some(ColorKey::Disk),
                        text: if en_loc {
                            format!("{} Disk I/O", bps_text(disk_io_sum))
                        } else {
                            format!("{} — {}", i18n::tr("Disk"), bps_text(disk_io_sum))
                        },
                    },
                    HeaderPart {
                        color: Some(ColorKey::Disk2),
                        text: if en_loc {
                            format!("{}% Highest Active Time", pct0(self.sampler.disk_busiest))
                        } else {
                            format!("{}% {}", pct0(self.sampler.disk_busiest), i18n::tr("Active time"))
                        },
                    },
                ];
                secs[1].parts.extend(fp.clone());

                if secs[2].open {
                    if let Some(t) = secs[2].table.as_mut() {
                        t.set_rows(net_rows, &self.ticked);
                    }
                }
                secs[2].parts = vec![
                    HeaderPart {
                        color: Some(ColorKey::Net),
                        text: if en_loc {
                            format!("{} Network I/O", bits(net_io_sum))
                        } else {
                            format!("{} — {}", i18n::tr("Network"), bits(net_io_sum))
                        },
                    },
                    HeaderPart {
                        color: Some(ColorKey::Net2),
                        text: if en_loc {
                            format!("{}% Network Utilization", pct0(net_util))
                        } else {
                            format!("{}% {}", pct0(net_util), i18n::tr("Utilization"))
                        },
                    },
                ];
                secs[2].parts.extend(fp.clone());

                if secs[3].open {
                    if let Some(t) = secs[3].table.as_mut() {
                        t.set_rows(mem_rows, &self.ticked);
                    }
                }
                secs[3].parts = vec![
                    HeaderPart {
                        color: Some(ColorKey::Mem),
                        text: format!("{} {}", n0(self.sampler.hard_faults), i18n::tr("Hard Faults/sec")),
                    },
                    HeaderPart {
                        color: Some(ColorKey::Mem2),
                        text: if en_loc {
                            format!("{}% Used Physical Memory", pct0(self.sampler.mem.used_pct))
                        } else {
                            format!("{}% {}", pct0(self.sampler.mem.used_pct), i18n::tr("Used Physical Memory"))
                        },
                    },
                ];
                secs[3].parts.extend(fp);
            }
            1 => {
                // CPU tab
                let all_procs: Vec<&Proc> = self.sampler.procs.values().collect();
                let proc_rows: Vec<TableRow> = all_procs.iter().map(|p| proc_cpu_row(p)).collect();
                let svc_procs: Vec<&Proc> = if has_filter {
                    all_procs
                        .iter()
                        .copied()
                        .filter(|p| ticked_pids.contains(&p.pid))
                        .collect()
                } else {
                    all_procs.clone()
                };
                let en_loc = i18n::current_locale() == "en";
                let svc_rows: Vec<TableRow> = details::services(&svc_procs)
                    .into_iter()
                    .map(|sv| {
                        let cpu_r = sv.cpu.round();
                        let status_tr = i18n::tr_dyn(&sv.status).into_owned();
                        let group_tr = if en_loc {
                            sv.group.clone()
                        } else if sv.group == "user" {
                            i18n::tr("User").to_string()
                        } else if sv.group == "system" {
                            i18n::tr("System").to_string()
                        } else {
                            i18n::tr_dyn(&sv.group).into_owned()
                        };
                        TableRow {
                            key: format!("{}:{}", sv.unit, sv.pid),
                            pid: Some(sv.pid),
                            start: self.sampler.procs.get(&sv.pid).map(|p| p.start),
                            cells: vec![
                                sv.name.clone(),
                                sv.pid.to_string(),
                                sv.description.clone(),
                                status_tr.clone(),
                                group_tr.clone(),
                                pct0(cpu_r),
                                n2(sv.cpu_avg),
                            ],
                            sort_vals: vec![
                                SortVal::Text(sv.name.to_lowercase()),
                                SortVal::Num(sv.pid as f64),
                                SortVal::Text(sv.description.to_lowercase()),
                                SortVal::Text(status_tr.to_lowercase()),
                                SortVal::Text(group_tr.to_lowercase()),
                                SortVal::Num(cpu_r),
                                SortVal::Num((sv.cpu_avg * 100.0).round() / 100.0),
                            ],
                            dim: RowDim::Normal,
                        }
                    })
                    .collect();

                let svc_cpu: f64 = all_procs
                    .iter()
                    .filter(|p| p.unit.is_some())
                    .map(|p| p.cpu)
                    .sum();
                let freq_text = if self.sampler.freq_available {
                    if en_loc {
                        format!("{}% Maximum Frequency", pct0(self.sampler.freq_pct))
                    } else {
                        format!("{}% {}", pct0(self.sampler.freq_pct), i18n::tr("maximum frequency"))
                    }
                } else {
                    i18n::tr("Maximum Frequency n/a").to_string()
                };

                let handles_open = self.sections[1][2].open;
                let modules_open = self.sections[1][3].open;

                // Update handles & modules if open and ticked set changed (and no search active)
                if !self.search_active && (handles_open || modules_open) {
                    let mut key: Vec<u32> = ticked_pids.iter().copied().collect();
                    key.sort_unstable();
                    if self.detail_for.as_ref() != Some(&key) {
                        self.detail_for = Some(key);
                        let mut hs = Vec::new();
                        let mut ms = Vec::new();
                        let mut denied = 0usize;
                        for p in self.sampler.live_procs() {
                            if ticked_pids.contains(&p.pid) {
                                let (h, d1) = details::handles(p.pid, &p.image, &self.sampler.root);
                                let (m, d2) = details::modules(p.pid, &p.image, &self.sampler.root);
                                for x in h {
                                    let kind_tr = i18n::tr_dyn(&x.kind).into_owned();
                                    hs.push(TableRow {
                                        key: format!("{}:{}", x.pid, x.fd),
                                        pid: Some(x.pid),
                                        start: Some(p.start),
                                        cells: vec![x.image.clone(), x.pid.to_string(), kind_tr.clone(), x.name.clone()],
                                        sort_vals: vec![
                                            SortVal::Text(x.image.to_lowercase()),
                                            SortVal::Num(x.pid as f64),
                                            SortVal::Text(kind_tr.to_lowercase()),
                                            SortVal::Text(x.name.to_lowercase()),
                                        ],
                                        dim: RowDim::Normal,
                                    });
                                }
                                for x in m {
                                    let disp_path = if !en_loc {
                                        if let Some(stem) = x.path.strip_suffix(" (deleted)") {
                                            format!("{stem}{}", i18n::tr(" (deleted)"))
                                        } else {
                                            x.path.clone()
                                        }
                                    } else {
                                        x.path.clone()
                                    };
                                    ms.push(TableRow {
                                        key: format!("{}:{}", x.pid, x.path),
                                        pid: Some(x.pid),
                                        start: Some(p.start),
                                        cells: vec![
                                            x.image.clone(),
                                            x.pid.to_string(),
                                            x.name.clone(),
                                            x.version.clone(),
                                            disp_path.clone(),
                                        ],
                                        sort_vals: vec![
                                            SortVal::Text(x.image.to_lowercase()),
                                            SortVal::Num(x.pid as f64),
                                            SortVal::Text(x.name.to_lowercase()),
                                            SortVal::Text(x.version.to_lowercase()),
                                            SortVal::Text(disp_path.to_lowercase()),
                                        ],
                                        dim: RowDim::Normal,
                                    });
                                }
                                if d1 || d2 {
                                    denied += 1;
                                }
                            }
                        }
                        if let Some(t) = self.sections[1][2].table.as_mut() {
                            t.set_rows(hs, &self.ticked);
                        }
                        if let Some(t) = self.sections[1][3].table.as_mut() {
                            t.set_rows(ms, &self.ticked);
                        }
                        self.search_note = if denied > 0 {
                            if en_loc {
                                format!("Access denied for {denied} ticked process(es) of other users.")
                            } else {
                                format!("{} ({denied})", i18n::tr("Access denied"))
                            }
                        } else if has_filter {
                            String::new()
                        } else {
                            i18n::tr("Tick processes above to see their handles and modules, or search.").into()
                        };
                    }
                }

                let secs = &mut self.sections[1];
                if secs[0].open {
                    if let Some(t) = secs[0].table.as_mut() {
                        t.set_rows(proc_rows, &self.ticked);
                    }
                }
                secs[0].parts = vec![
                    HeaderPart {
                        color: Some(ColorKey::Cpu),
                        text: if en_loc {
                            format!("{}% CPU Usage", pct0(self.sampler.cpu_total))
                        } else {
                            format!("{}% {}", pct0(self.sampler.cpu_total), i18n::tr("CPU"))
                        },
                    },
                    HeaderPart { color: Some(ColorKey::Cpu2), text: freq_text },
                ];

                if secs[1].open {
                    if let Some(t) = secs[1].table.as_mut() {
                        t.set_rows(svc_rows, &self.ticked);
                    }
                }
                secs[1].parts = vec![HeaderPart {
                    color: Some(ColorKey::Cpu),
                    text: if en_loc {
                        format!("{}% Service CPU Usage", pct0(svc_cpu))
                    } else {
                        format!("{}% {}", pct0(svc_cpu), i18n::tr("Service CPU Usage"))
                    },
                }];
                secs[1].parts.extend(fp.clone());

                secs[2].parts = if self.search_active {
                    vec![HeaderPart { color: None, text: i18n::tr("Search results").into() }]
                } else {
                    fp.clone()
                };
                secs[3].parts = fp;
            }
            2 => {
                // Memory tab
                let mem_rows: Vec<TableRow> =
                    self.sampler.procs.values().map(proc_mem_row).collect();
                let m = &self.sampler.mem;
                let en_loc = i18n::current_locale() == "en";
                let secs = &mut self.sections[2];
                if secs[0].open {
                    if let Some(t) = secs[0].table.as_mut() {
                        t.set_rows(mem_rows, &self.ticked);
                    }
                }
                secs[0].parts = vec![HeaderPart {
                    color: Some(ColorKey::Mem),
                    text: if en_loc {
                        format!("{}% Used Physical Memory", pct0(m.used_pct))
                    } else {
                        format!("{}% {}", pct0(m.used_pct), i18n::tr("Used Physical Memory"))
                    },
                }];
                secs[1].parts = vec![
                    HeaderPart {
                        color: None,
                        text: if en_loc {
                            format!("{} MB In Use", mb(m.in_use))
                        } else {
                            format!("{} {} {}", mb(m.in_use), i18n::tr("MB"), i18n::tr("In Use"))
                        },
                    },
                    HeaderPart {
                        color: None,
                        text: if en_loc {
                            format!("{} MB Available", mb(m.available))
                        } else {
                            format!("{} {} {}", mb(m.available), i18n::tr("MB"), i18n::tr("Available"))
                        },
                    },
                ];
            }
            3 => {
                // Disk tab
                let proc_rows: Vec<TableRow> = self
                    .sampler
                    .procs
                    .values()
                    .filter(|p| (p.rd + p.wr) > 0.0 || ticked_pids.contains(&p.pid))
                    .map(proc_disk_row)
                    .collect();
                let file_rows: Vec<TableRow> = self
                    .sampler
                    .file_activity
                    .iter()
                    .filter(|f| !has_filter || ticked_pids.contains(&f.pid))
                    .map(|f| {
                        let r = f.read_bps.round();
                        let w = f.write_bps.round();
                        let tot = f.total_bps.round();
                        TableRow {
                            key: format!("{}:{}", f.pid, f.file),
                            pid: Some(f.pid),
                            start: self.sampler.procs.get(&f.pid).map(|p| p.start),
                            cells: vec![
                                f.image.clone(),
                                f.pid.to_string(),
                                f.file.clone(),
                                n0(r),
                                n0(w),
                                n0(tot),
                            ],
                            sort_vals: vec![
                                SortVal::Text(f.image.to_lowercase()),
                                SortVal::Num(f.pid as f64),
                                SortVal::Text(f.file.to_lowercase()),
                                SortVal::Num(r),
                                SortVal::Num(w),
                                SortVal::Num(tot),
                            ],
                            dim: RowDim::Normal,
                        }
                    })
                    .collect();

                if self.sections[3][2].open
                    && self
                        .storage_at
                        .map(|t| t.elapsed() > Duration::from_secs(5))
                        .unwrap_or(true)
                {
                    self.storage_at = Some(Instant::now());
                    self.storage_rows = self.sampler.storage();
                }

                let storage_rows: Vec<TableRow> = self
                    .storage_rows
                    .iter()
                    .map(|st| {
                        let ds = self.sampler.disks.get(&st.disk);
                        let active = ds.map(|d| d.active).unwrap_or(0.0);
                        let queue = ds.map(|d| d.queue).unwrap_or(0.0);
                        TableRow {
                            key: st.mount.clone(),
                            pid: None,
                            start: None,
                            cells: vec![
                                st.mount.clone(),
                                st.disk.clone(),
                                pct0(active),
                                mb(st.free),
                                mb(st.total),
                                n2(queue),
                            ],
                            sort_vals: vec![
                                SortVal::Text(st.mount.to_lowercase()),
                                SortVal::Text(st.disk.to_lowercase()),
                                SortVal::Num(active),
                                SortVal::Num(st.free as f64),
                                SortVal::Num(st.total as f64),
                                SortVal::Num(queue),
                            ],
                            dim: RowDim::Normal,
                        }
                    })
                    .collect();

                let disk_io_sum = self.sampler.disk_total.0 + self.sampler.disk_total.1;
                let n_disks = self.sampler.disks.len();
                let en_loc = i18n::current_locale() == "en";
                let secs = &mut self.sections[3];
                if secs[0].open {
                    if let Some(t) = secs[0].table.as_mut() {
                        t.set_rows(proc_rows, &self.ticked);
                    }
                }
                secs[0].parts = vec![
                    HeaderPart {
                        color: Some(ColorKey::Disk),
                        text: if en_loc {
                            format!("{} Disk I/O", bps_text(disk_io_sum))
                        } else {
                            format!("{} — {}", i18n::tr("Disk"), bps_text(disk_io_sum))
                        },
                    },
                    HeaderPart {
                        color: Some(ColorKey::Disk2),
                        text: if en_loc {
                            format!("{}% Highest Active Time", pct0(self.sampler.disk_busiest))
                        } else {
                            format!("{}% {}", pct0(self.sampler.disk_busiest), i18n::tr("Active time"))
                        },
                    },
                ];
                if secs[1].open {
                    if let Some(t) = secs[1].table.as_mut() {
                        t.set_rows(file_rows, &self.ticked);
                    }
                }
                secs[1].parts = fp;
                if secs[2].open {
                    if let Some(t) = secs[2].table.as_mut() {
                        t.set_rows(storage_rows, &self.ticked);
                    }
                }
                secs[2].parts = vec![HeaderPart {
                    color: None,
                    text: if en_loc {
                        format!("{n_disks} disk(s)")
                    } else {
                        format!("{}: {n_disks}", i18n::tr("Disks"))
                    },
                }];
            }
            4 => {
                // Network tab
                let proc_rows: Vec<TableRow> = self
                    .sampler
                    .procs
                    .values()
                    .filter(|p| (p.net_s + p.net_r) > 0.0 || ticked_pids.contains(&p.pid))
                    .map(proc_net_row)
                    .collect();
                let act_rows: Vec<TableRow> = self
                    .sampler
                    .net_activity
                    .iter()
                    .filter(|a| !has_filter || ticked_pids.contains(&a.pid))
                    .map(|a| {
                        let s = a.send_bps.round();
                        let r = a.receive_bps.round();
                        let tot = a.total_bps.round();
                        let addr = i18n::tr_dyn(&a.address).into_owned();
                        TableRow {
                            key: format!("{}:{}", a.pid, a.address),
                            pid: Some(a.pid),
                            start: self.sampler.procs.get(&a.pid).map(|p| p.start),
                            cells: vec![
                                a.image.clone(),
                                a.pid.to_string(),
                                addr.clone(),
                                n0(s),
                                n0(r),
                                n0(tot),
                            ],
                            sort_vals: vec![
                                SortVal::Text(a.image.to_lowercase()),
                                SortVal::Num(a.pid as f64),
                                SortVal::Text(addr.to_lowercase()),
                                SortVal::Num(s),
                                SortVal::Num(r),
                                SortVal::Num(tot),
                            ],
                            dim: RowDim::Normal,
                        }
                    })
                    .collect();
                let tcp_rows: Vec<TableRow> = self
                    .sampler
                    .conns
                    .iter()
                    .filter(|c| self.pid_passes_filter(c.pid))
                    .map(|c| {
                        let pid_s = c.pid.map(|p| p.to_string()).unwrap_or_default();
                        let loss_s = c.loss.map(n0).unwrap_or_default();
                        let lat_s = c.latency_ms.map(n0).unwrap_or_default();
                        TableRow {
                            key: format!("{}:{}:{}:{}", c.inode, c.lport, c.remote, c.rport),
                            pid: c.pid,
                            start: c.pid.and_then(|p| self.sampler.procs.get(&p).map(|pr| pr.start)),
                            cells: vec![
                                c.image.clone(),
                                pid_s,
                                c.local.clone(),
                                c.lport.to_string(),
                                c.remote.clone(),
                                c.rport.to_string(),
                                loss_s,
                                lat_s,
                            ],
                            sort_vals: vec![
                                SortVal::Text(c.image.to_lowercase()),
                                c.pid.map(|p| SortVal::Num(p as f64)).unwrap_or(SortVal::None),
                                SortVal::Text(c.local.clone()),
                                SortVal::Num(c.lport as f64),
                                SortVal::Text(c.remote.clone()),
                                SortVal::Num(c.rport as f64),
                                c.loss.map(SortVal::Num).unwrap_or(SortVal::None),
                                c.latency_ms.map(SortVal::Num).unwrap_or(SortVal::None),
                            ],
                            dim: RowDim::Normal,
                        }
                    })
                    .collect();

                // Spawn async firewall read when Listening Ports is open (max once per 30s)
                if self.sections[4][3].open {
                    let due = self
                        .fw_at
                        .map(|t| t.elapsed() > Duration::from_secs(30))
                        .unwrap_or(true);
                    if due && self.fw_rx.is_none() {
                        self.fw_at = Some(Instant::now());
                        let (tx, rx) = mpsc::channel();
                        self.fw_rx = Some(rx);
                        std::thread::spawn(move || {
                            let _ = tx.send(firewall::read());
                        });
                    }
                }
                let listen_rows: Vec<TableRow> = if self.sections[4][3].open {
                    self.sampler
                        .listen
                        .iter()
                        .filter(|l| self.pid_passes_filter(l.pid))
                        .map(|l| {
                            let pid_s = l.pid.map(|p| p.to_string()).unwrap_or_default();
                            let fw_s = if self.fw_value.is_some() {
                                i18n::tr(firewall::status_of(self.fw_value.as_ref(), l.port, &l.protocol)).to_string()
                            } else {
                                String::new()
                            };
                            TableRow {
                                key: format!("{}:{}:{}:{}", l.inode, l.protocol, l.address, l.port),
                                pid: l.pid,
                                start: l.pid.and_then(|p| self.sampler.procs.get(&p).map(|pr| pr.start)),
                                cells: vec![
                                    l.image.clone(),
                                    pid_s,
                                    l.address.clone(),
                                    l.port.to_string(),
                                    l.protocol.clone(),
                                    fw_s.clone(),
                                ],
                                sort_vals: vec![
                                    SortVal::Text(l.image.to_lowercase()),
                                    l.pid.map(|p| SortVal::Num(p as f64)).unwrap_or(SortVal::None),
                                    SortVal::Text(l.address.clone()),
                                    SortVal::Num(l.port as f64),
                                    SortVal::Text(l.protocol.to_lowercase()),
                                    SortVal::Text(fw_s.to_lowercase()),
                                ],
                                dim: RowDim::Normal,
                            }
                        })
                        .collect()
                } else {
                    Vec::new()
                };

                let net_io_sum = self.sampler.net_total.0 + self.sampler.net_total.1;
                let net_util = self
                    .sampler
                    .adapters
                    .values()
                    .map(|a| a.util)
                    .fold(0.0f64, f64::max);
                let n_conns = self.sampler.conns.len();
                let en_loc = i18n::current_locale() == "en";
                let secs = &mut self.sections[4];
                if secs[0].open {
                    if let Some(t) = secs[0].table.as_mut() {
                        t.set_rows(proc_rows, &self.ticked);
                    }
                }
                secs[0].parts = vec![
                    HeaderPart {
                        color: Some(ColorKey::Net),
                        text: if en_loc {
                            format!("{} Network I/O", bits(net_io_sum))
                        } else {
                            format!("{} — {}", i18n::tr("Network"), bits(net_io_sum))
                        },
                    },
                    HeaderPart {
                        color: Some(ColorKey::Net2),
                        text: if en_loc {
                            format!("{}% Network Utilization", pct0(net_util))
                        } else {
                            format!("{}% {}", pct0(net_util), i18n::tr("Utilization"))
                        },
                    },
                ];
                if secs[1].open {
                    if let Some(t) = secs[1].table.as_mut() {
                        t.set_rows(act_rows, &self.ticked);
                    }
                }
                secs[1].parts = fp.clone();
                if secs[2].open {
                    if let Some(t) = secs[2].table.as_mut() {
                        t.set_rows(tcp_rows, &self.ticked);
                    }
                }
                secs[2].parts = vec![HeaderPart {
                    color: None,
                    text: if en_loc {
                        format!("{n_conns} Active TCP Connections")
                    } else {
                        format!("{}: {n_conns}", i18n::tr("TCP Connections"))
                    },
                }];
                secs[2].parts.extend(fp.clone());
                if secs[3].open {
                    if let Some(t) = secs[3].table.as_mut() {
                        t.set_rows(listen_rows, &self.ticked);
                    }
                }
                secs[3].parts = fp;
            }
            _ => {}
        }
    }

    pub fn run_handle_search(&mut self) {
        let q = self.search_text.trim().to_string();
        if q.is_empty() {
            self.clear_handle_search();
            return;
        }
        let live = self.sampler.live_procs();
        let (rows, denied) = details::find_handles(&q, &live, &self.sampler.root, 2000);
        let count = rows.len();
        let trows: Vec<TableRow> = rows
            .into_iter()
            .map(|x| {
                let kind_tr = i18n::tr_dyn(&x.kind).into_owned();
                TableRow {
                    key: format!("{}:{}", x.pid, x.fd),
                    pid: Some(x.pid),
                    start: self.sampler.procs.get(&x.pid).map(|p| p.start),
                    cells: vec![x.image.clone(), x.pid.to_string(), kind_tr.clone(), x.name.clone()],
                    sort_vals: vec![
                        SortVal::Text(x.image.to_lowercase()),
                        SortVal::Num(x.pid as f64),
                        SortVal::Text(kind_tr.to_lowercase()),
                        SortVal::Text(x.name.to_lowercase()),
                    ],
                    dim: RowDim::Normal,
                }
            })
            .collect();
        self.search_active = true;
        self.search_note = if i18n::current_locale() == "en" {
            if denied > 0 {
                format!("{count} handle(s) match “{q}” ({denied} processes of other users not searched: Access denied)")
            } else {
                format!("{count} handle(s) match “{q}”")
            }
        } else {
            let cnt = i18n::format_items_count(i18n::current_locale(), count);
            if denied > 0 {
                format!("{cnt} — {q} ({}: {denied})", i18n::tr("Access denied"))
            } else {
                format!("{cnt} — {q}")
            }
        };
        self.sections[1][2].open = true;
        if let Some(t) = self.sections[1][2].table.as_mut() {
            t.set_rows(trows, &self.ticked);
        }
        self.sections[1][2].parts = vec![HeaderPart {
            color: None,
            text: i18n::tr("Search results").into(),
        }];
    }

    pub fn clear_handle_search(&mut self) {
        self.search_active = false;
        self.detail_for = None;
        self.search_note.clear();
        self.refresh_tab_tables();
    }

    pub fn status_map(&self) -> Map<String, Value> {
        let mut secs_json = Map::new();
        for (ti, tid) in TAB_IDS.iter().enumerate() {
            let mut m = Map::new();
            for sec in &self.sections[ti] {
                m.insert(sec.id.to_string(), json!(sec.open));
            }
            secs_json.insert((*tid).to_string(), Value::Object(m));
        }
        let mut ticked: Vec<u32> = self.ticked_pids().into_iter().collect();
        ticked.sort_unstable();

        let mut st = Map::new();
        st.insert("visible".into(), json!(self.visible));
        st.insert("minimized".into(), json!(self.minimized));
        st.insert("tab".into(), json!(self.current_tab_name()));
        st.insert("monitoring".into(), json!(self.monitoring));
        st.insert("ticked".into(), json!(ticked));
        st.insert("graph_size".into(), json!(self.graph_size.as_str()));
        st.insert("ticks".into(), json!(self.ticks));
        st.insert("last_tick_ms".into(), json!((self.last_tick_ms * 100.0).round() / 100.0));
        st.insert(
            "costs".into(),
            json!({
                "system_ms": (self.sampler.costs.system_ms * 100.0).round() / 100.0,
                "procs_ms": (self.sampler.costs.procs_ms * 100.0).round() / 100.0,
                "net_ms": (self.sampler.costs.net_ms * 100.0).round() / 100.0,
                "files_ms": (self.sampler.costs.files_ms * 100.0).round() / 100.0,
            }),
        );
        st.insert("sections".into(), Value::Object(secs_json));
        st.insert("gate".into(), match &self.gate_text { Some(g) => json!(g), None => Value::Null });
        st.insert("painted".into(), json!(self.painted));
        st.insert("theme".into(), json!(self.effective_mode.as_str()));
        st.insert("theme_which".into(), json!("apps"));
        st.insert("theme_setting".into(), json!(self.theme_setting.as_str()));
        st.insert("has_light".into(), json!(true));
        st
    }

    pub fn settings_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("graph_size".into(), json!(self.graph_size.as_str()));
        m.insert("theme".into(), json!(self.theme_setting.as_str()));
        m
    }

    // ------------------------------------------------------------------ rendering
    pub fn render(&mut self, surf: &mut ShmSurface, text: &mut TextEngine) {
        let w = self.width as i32;
        let h = self.height as i32;
        if w < 10 || h < 10 {
            return;
        }
        surf.clear(self.pal.window);
        let b = self.px(1).max(1);
        let clip_all = Rect { x: 0, y: 0, w, h }.to_clip();

        // 1. Menubar (File, Monitor, View, Help)
        let mb_h = self.px(20);
        let mut mx = self.px(2);
        let mb_labels = ["File", "Monitor", "View", "Help"];
        let pad_x = self.px(7);
        for (i, &lbl) in mb_labels.iter().enumerate() {
            let lbl_tr = i18n::tr(lbl);
            let lw = text.measure_width(lbl_tr, 12.0, self.scale, FontRole::UiRegular);
            let r = Rect { x: mx, y: 0, w: lw + pad_x * 2, h: mb_h };
            self.menubar_rects[i] = r;
            if r.contains(self.hover_pos.0, self.hover_pos.1) {
                surf.fill_rect(r.x, r.y, r.w, r.h, self.pal.hover);
            }
            draw_text_clipped_vcenter(
                surf,
                text,
                r.x + pad_x,
                r.y,
                r.h,
                r.to_clip(),
                lbl_tr,
                12.0,
                self.scale,
                FontRole::UiRegular,
                self.pal.text,
            );
            mx += r.w;
        }

        // 2. Tab Bar (Overview, CPU, Memory, Disk, Network)
        let tab_y = mb_h + self.px(2);
        let tab_h = self.px(22);
        let tab_pad_x = self.px(12);
        let mut tx = 0;
        // Full bottom line under tab bar first
        let pane_top = tab_y + tab_h;
        surf.fill_rect(0, pane_top - b, w, b, self.pal.line);

        for (i, &title) in TAB_TITLES.iter().enumerate() {
            let title_tr = i18n::tr(title);
            let tw = text.measure_width(title_tr, 12.0, self.scale, FontRole::UiRegular);
            let r = Rect { x: tx, y: tab_y, w: tw + tab_pad_x * 2, h: tab_h };
            self.tab_rects[i] = r;
            let sel = i == self.tab;
            if sel {
                surf.fill_rect(r.x, r.y, r.w, r.h, self.pal.pane_bg);
                // Top, left, right borders (bottom open to merge into pane)
                surf.fill_rect(r.x, r.y, r.w, b, self.pal.line);
                surf.fill_rect(r.x, r.y, b, r.h, self.pal.line);
                surf.fill_rect(r.x + r.w - b, r.y, b, r.h, self.pal.line);
                // Clear bottom line under selected tab
                surf.fill_rect(r.x + b, pane_top - b, (r.w - 2 * b).max(0), b, self.pal.pane_bg);
            } else if r.contains(self.hover_pos.0, self.hover_pos.1) {
                surf.fill_rect(r.x, r.y, r.w, (r.h - b).max(0), self.pal.hover);
            }
            draw_text_clipped_vcenter(
                surf,
                text,
                r.x + tab_pad_x,
                r.y,
                r.h,
                r.to_clip(),
                title_tr,
                12.0,
                self.scale,
                FontRole::UiRegular,
                self.pal.text,
            );
            tx += r.w;
        }

        // 3. Horizontal split: left pane + right pane
        let body_y = pane_top;
        let body_h = (h - body_y).max(20);
        let split_w = self.px(5).max(4);
        let min_left = self.px(240).min(w / 2);
        let min_right = self.px(180).min(w / 3);
        let left_outer_w = ((w as f32 * self.h_split_ratio).round() as i32)
            .clamp(min_left, (w - min_right - split_w).max(min_left));
        self.hsplit_rect = Rect { x: left_outer_w, y: body_y, w: split_w, h: body_h };
        let right_outer_x = left_outer_w + split_w;
        let right_outer_w = (w - right_outer_x).max(20);

        // 4. Left pane (collapsible accordion sections)
        let pad6 = self.px(6);
        let pad3 = self.px(3);
        let left_inner = Rect {
            x: pad6,
            y: body_y + pad6,
            w: (left_outer_w - pad6 - pad3).max(20),
            h: (body_h - pad6 * 2).max(20),
        };
        self.render_left_pane(surf, text, left_inner);

        // 5. Right pane (Views ▾ + scrollable graphs)
        let right_inner = Rect {
            x: right_outer_x + pad3,
            y: body_y + pad6,
            w: (right_outer_w - pad3 - pad6).max(20),
            h: (body_h - pad6 * 2).max(20),
        };
        self.render_right_pane(surf, text, right_inner, clip_all);

        self.painted = true;
    }

    fn render_left_pane(&mut self, surf: &mut ShmSurface, text: &mut TextEngine, area: Rect) {
        let hdr_h = self.px(24).max(20);
        let gap = self.px(4).max(3);
        let n = self.sections[self.tab].len();
        self.vsplit_rects.clear();

        let total_gaps = if n > 1 { (n as i32 - 1) * gap } else { 0 };
        let closed_count = self.sections[self.tab].iter().filter(|s| !s.open).count() as i32;
        let open_indices: Vec<usize> = self.sections[self.tab]
            .iter()
            .enumerate()
            .filter(|(_, s)| s.open)
            .map(|(i, _)| i)
            .collect();

        let open_hdr_total = open_indices.len() as i32 * hdr_h;
        let closed_total = closed_count * hdr_h;
        let avail_body = (area.h - total_gaps - open_hdr_total - closed_total).max(0);

        // For Memory tab Physical Memory bar, reserve at least its natural content height if possible
        let mem_min_h = self.px(12 + 30 + 10 + 46 + 4 * 17 + 12);

        let weight_sum: f32 = open_indices
            .iter()
            .map(|&i| self.sections[self.tab][i].weight.max(0.1))
            .sum::<f32>()
            .max(1.0);

        let mut body_heights: HashMap<usize, i32> = HashMap::new();
        let mut used = 0i32;
        for (k, &i) in open_indices.iter().enumerate() {
            let bh = if k + 1 == open_indices.len() {
                (avail_body - used).max(0)
            } else {
                let mut h = ((avail_body as f32) * self.sections[self.tab][i].weight.max(0.1) / weight_sum).round() as i32;
                if self.tab == 2 && i == 1 && avail_body > mem_min_h + self.px(80) {
                    h = h.max(mem_min_h);
                }
                h.max(self.px(40).min(avail_body - used))
            };
            body_heights.insert(i, bh);
            used += bh;
        }
        // If Memory tab has both open and physical bar ended up shorter than mem_min_h, borrow from processes
        if self.tab == 2 && open_indices.len() == 2 {
            let h1 = body_heights.get(&1).copied().unwrap_or(0);
            if h1 < mem_min_h && avail_body > mem_min_h + self.px(60) {
                body_heights.insert(1, mem_min_h);
                body_heights.insert(0, avail_body - mem_min_h);
            }
        }

        let mut cur_y = area.y;
        let mut prev_open: Option<usize> = None;

        for i in 0..n {
            if i > 0 {
                let sp_rect = Rect { x: area.x, y: cur_y, w: area.w, h: gap };
                if let Some(prev_i) = prev_open {
                    if self.sections[self.tab][i].open {
                        self.vsplit_rects.push((prev_i, i, sp_rect));
                    }
                }
                cur_y += gap;
            }
            let h_rect = Rect { x: area.x, y: cur_y, w: area.w, h: hdr_h };
            let open = self.sections[self.tab][i].open;
            let title = i18n::tr(self.sections[self.tab][i].title);
            let hover = h_rect.contains(self.hover_pos.0, self.hover_pos.1);
            self.sections[self.tab][i].header_rect = h_rect;

            render_section_header(
                surf,
                text,
                &self.pal,
                self.scale,
                h_rect,
                title,
                open,
                hover,
                &self.sections[self.tab][i].parts,
            );
            cur_y += hdr_h;

            if open {
                prev_open = Some(i);
                let bh = body_heights.get(&i).copied().unwrap_or(0);
                let b_rect = Rect { x: area.x, y: cur_y, w: area.w, h: bh };
                self.sections[self.tab][i].body_rect = b_rect;
                cur_y += bh;

                if self.tab == 2 && i == 1 {
                    // Physical Memory bar
                    render_memory_bar(surf, text, &self.pal, self.scale, b_rect, &self.sampler.mem);
                } else if self.tab == 1 && i == 2 {
                    // CPU Associated Handles: top search row + table
                    let bar_h = self.px(24);
                    let sp = self.px(2);
                    let search_w = self.px(220).min(b_rect.w / 2);
                    let s_rect = Rect {
                        x: b_rect.x + b_rect.w - search_w,
                        y: b_rect.y + sp,
                        w: search_w,
                        h: bar_h - sp * 2,
                    };
                    self.search_rect = s_rect;
                    let note_w = (s_rect.x - b_rect.x - self.px(6)).max(0);
                    if !self.search_note.is_empty() && note_w > 10 {
                        let elided = text.elide_right(&self.search_note, note_w, 11.5, self.scale, FontRole::UiRegular);
                        draw_text_clipped_vcenter(
                            surf,
                            text,
                            b_rect.x + self.px(2),
                            b_rect.y,
                            bar_h,
                            Rect { x: b_rect.x, y: b_rect.y, w: note_w, h: bar_h }.to_clip(),
                            &elided,
                            11.5,
                            self.scale,
                            FontRole::UiRegular,
                            self.pal.text_dim,
                        );
                    }
                    self.render_search_box(surf, text, s_rect);
                    let tbl_rect = Rect {
                        x: b_rect.x,
                        y: b_rect.y + bar_h + sp,
                        w: b_rect.w,
                        h: (b_rect.h - bar_h - sp).max(0),
                    };
                    let focused = self.window_focused && !self.search_focused && self.focused_sec[self.tab] == i;
                    if let Some(t) = self.sections[self.tab][i].table.as_mut() {
                        t.render(surf, text, &self.pal, self.scale, tbl_rect, &self.ticked, focused, self.hover_pos);
                    }
                } else if self.tab == 3 && i == 1 {
                    // Disk Activity: table + note below
                    let note_text = i18n::tr("Per file: from the file positions of your own processes. Positioned and mapped reads / writes and other users' processes are not seen without root.");
                    let line_h = self.px(14);
                    let n_lines = wrapped_note_lines(text, b_rect.w, note_text, 11.0, self.scale);
                    let note_h = (n_lines * line_h).max(self.px(28));
                    let tbl_h = (b_rect.h - note_h - self.px(2)).max(self.px(30));
                    let tbl_rect = Rect { x: b_rect.x, y: b_rect.y, w: b_rect.w, h: tbl_h };
                    let focused = self.window_focused && self.focused_sec[self.tab] == i;
                    if let Some(t) = self.sections[self.tab][i].table.as_mut() {
                        t.render(surf, text, &self.pal, self.scale, tbl_rect, &self.ticked, focused, self.hover_pos);
                    }
                    let ny = b_rect.y + tbl_h + self.px(2);
                    let n_clip = Rect { x: b_rect.x, y: ny, w: b_rect.w, h: note_h }.to_clip();
                    render_wrapped_note(surf, text, b_rect.x, ny, b_rect.w, line_h, n_clip, note_text, 11.0, self.scale, self.pal.text_dim);
                } else {
                    let focused = self.window_focused && self.focused_sec[self.tab] == i;
                    if let Some(t) = self.sections[self.tab][i].table.as_mut() {
                        t.render(surf, text, &self.pal, self.scale, b_rect, &self.ticked, focused, self.hover_pos);
                    }
                }
            } else {
                self.sections[self.tab][i].body_rect = Rect::default();
            }
        }
    }

    fn render_search_box(&mut self, surf: &mut ShmSurface, text: &mut TextEngine, r: Rect) {
        let b = self.px(1).max(1);
        surf.fill_rect(r.x, r.y, r.w, r.h, self.pal.field);
        let border_col = if self.search_focused {
            self.pal.field_border_focus
        } else {
            self.pal.field_border
        };
        surf.stroke_rect(r.x, r.y, r.w, r.h, b, border_col);

        let pad = self.px(5);
        let clear_w = if !self.search_text.is_empty() { self.px(18) } else { 0 };
        if clear_w > 0 {
            self.search_clear_rect = Rect {
                x: r.x + r.w - clear_w - b,
                y: r.y + b,
                w: clear_w,
                h: r.h - 2 * b,
            };
            surf.draw_x_mark(
                self.search_clear_rect.x,
                self.search_clear_rect.y,
                self.search_clear_rect.w,
                self.search_clear_rect.h,
                self.px(5),
                self.px(1).max(1),
                self.pal.text_dim,
            );
        } else {
            self.search_clear_rect = Rect::default();
        }

        let text_area = Rect {
            x: r.x + pad,
            y: r.y + b,
            w: (r.w - pad * 2 - clear_w).max(0),
            h: (r.h - 2 * b).max(0),
        };
        if self.search_text.is_empty() {
            draw_text_clipped_vcenter(
                surf,
                text,
                text_area.x,
                text_area.y,
                text_area.h,
                text_area.to_clip(),
                i18n::tr("Search Handles"),
                12.0,
                self.scale,
                FontRole::UiRegular,
                self.pal.text_dim,
            );
        } else {
            let tw = text.measure_width(&self.search_text, 12.0, self.scale, FontRole::UiRegular);
            let off_x = (tw - text_area.w + self.px(2)).max(0);
            draw_text_clipped_vcenter(
                surf,
                text,
                text_area.x - off_x,
                text_area.y,
                text_area.h,
                text_area.to_clip(),
                &self.search_text,
                12.0,
                self.scale,
                FontRole::UiRegular,
                self.pal.field_text,
            );
            if self.search_focused {
                let cx = (text_area.x + tw - off_x).min(text_area.x + text_area.w - b);
                surf.fill_rect(cx, text_area.y + self.px(2), b, (text_area.h - self.px(4)).max(2), self.pal.field_text);
            }
        }
        if self.search_focused && self.search_text.is_empty() {
            surf.fill_rect(text_area.x, text_area.y + self.px(2), b, (text_area.h - self.px(4)).max(2), self.pal.field_text);
        }
    }

    fn render_right_pane(&mut self, surf: &mut ShmSurface, text: &mut TextEngine, area: Rect, _clip_all: ClipRect) {
        let b = self.px(1).max(1);
        // Top row: right-aligned "Views ▾" button
        let lbl = i18n::tr("Views");
        let lw = text.measure_width(lbl, 12.0, self.scale, FontRole::UiRegular);
        let btn_w = lw + self.px(22);
        let btn_h = self.px(22);
        let btn_r = Rect {
            x: area.x + area.w - btn_w,
            y: area.y,
            w: btn_w,
            h: btn_h,
        };
        self.views_btn_rect = btn_r;
        let btn_bg = if btn_r.contains(self.hover_pos.0, self.hover_pos.1) {
            self.pal.button_hover
        } else {
            self.pal.button
        };
        surf.fill_rect(btn_r.x, btn_r.y, btn_r.w, btn_r.h, btn_bg);
        surf.stroke_rect(btn_r.x, btn_r.y, btn_r.w, btn_r.h, b, self.pal.button_border);
        draw_text_clipped_vcenter(
            surf,
            text,
            btn_r.x + self.px(6),
            btn_r.y,
            btn_r.h,
            btn_r.to_clip(),
            lbl,
            12.0,
            self.scale,
            FontRole::UiRegular,
            self.pal.text,
        );
        crate::table::draw_triangle(
            surf,
            btn_r.x + btn_r.w - self.px(8),
            btn_r.y + btn_r.h / 2,
            self.px(3).max(2),
            true,
            self.pal.text,
            btn_r.to_clip(),
        );

        let vp_y = area.y + btn_h + self.px(4);
        let vp_h = (area.h - btn_h - self.px(4)).max(20);
        let gh = self.px(self.graph_size.logical_height());
        let gap = self.px(6);

        // Compute total content height for current tab
        let content_h = self.compute_graphs_height(gh, gap);
        self.graph_content_h[self.tab] = content_h;

        let sb = self.px(17).max(12);
        let need_sb = content_h > vp_h && area.w > sb * 2;
        let draw_w = if need_sb { area.w - sb - self.px(2) } else { area.w };
        self.graph_vp_rect = Rect { x: area.x, y: vp_y, w: area.w, h: vp_h };

        let max_scroll = (content_h - vp_h).max(0);
        self.graph_scroll[self.tab] = self.graph_scroll[self.tab].clamp(0, max_scroll);
        let scroll = self.graph_scroll[self.tab];
        let clip = Rect { x: area.x, y: vp_y, w: draw_w, h: vp_h }.to_clip();

        let mut gy = vp_y - scroll;
        let s = &self.sampler;
        let en_loc = i18n::current_locale() == "en";
        match self.tab {
            0 => {
                // Overview: CPU, Disk, Network, Memory
                let specs = [
                    GraphSpec {
                        title: i18n::tr("CPU").into(),
                        value_text: Some(format!("{}%", pct0(s.cpu_total))),
                        series: vec![
                            GraphSeries { data: &s.hist_cpu, color: ColorKey::Cpu, fill: true },
                            GraphSeries { data: &s.hist_freq, color: ColorKey::Cpu2, fill: false },
                        ],
                        auto_scale: false,
                        floor: 100.0,
                        fmt_top: fmt_pct_top,
                    },
                    GraphSpec {
                        title: i18n::tr("Disk").into(),
                        value_text: None,
                        series: vec![GraphSeries { data: &s.hist_disk_bps, color: ColorKey::Disk, fill: true }],
                        auto_scale: true,
                        floor: 1024.0 * 100.0,
                        fmt_top: fmt_bytes_top,
                    },
                    GraphSpec {
                        title: i18n::tr("Network").into(),
                        value_text: None,
                        series: vec![GraphSeries { data: &s.hist_net_bps, color: ColorKey::Net, fill: true }],
                        auto_scale: true,
                        floor: 1024.0 * 12.5,
                        fmt_top: fmt_bits_top,
                    },
                    GraphSpec {
                        title: i18n::tr("Memory").into(),
                        value_text: None,
                        series: vec![GraphSeries { data: &s.hist_faults, color: ColorKey::Mem, fill: true }],
                        auto_scale: true,
                        floor: 100.0,
                        fmt_top: fmt_faults_top,
                    },
                ];
                for sp in &specs {
                    render_graph(surf, text, &self.pal, self.scale, area.x, gy, draw_w, gh, clip, sp);
                    gy += gh + gap;
                }
            }
            1 => {
                // CPU: CPU - Total, Service CPU Usage, then 2-column core grid
                let total_spec = GraphSpec {
                    title: i18n::tr("CPU - Total").into(),
                    value_text: Some(format!("{}%", pct0(s.cpu_total))),
                    series: vec![
                        GraphSeries { data: &s.hist_cpu, color: ColorKey::Cpu, fill: true },
                        GraphSeries { data: &s.hist_freq, color: ColorKey::Cpu2, fill: false },
                    ],
                    auto_scale: false,
                    floor: 100.0,
                    fmt_top: fmt_pct_top,
                };
                render_graph(surf, text, &self.pal, self.scale, area.x, gy, draw_w, gh, clip, &total_spec);
                gy += gh + gap;

                let svc_spec = GraphSpec {
                    title: i18n::tr("Service CPU Usage").into(),
                    value_text: None,
                    series: vec![GraphSeries { data: &s.hist_service, color: ColorKey::Cpu, fill: true }],
                    auto_scale: false,
                    floor: 100.0,
                    fmt_top: fmt_pct_top,
                };
                render_graph(surf, text, &self.pal, self.scale, area.x, gy, draw_w, gh, clip, &svc_spec);
                gy += gh + gap;

                let col_w = ((draw_w - gap) / 2).max(40);
                for (i, hist) in s.hist_cores.iter().enumerate() {
                    let row = (i / 2) as i32;
                    let col = (i % 2) as i32;
                    let cx = area.x + col * (col_w + gap);
                    let cy = gy + row * (gh + gap);
                    if cy + gh < vp_y || cy > vp_y + vp_h {
                        continue;
                    }
                    let cw = if col == 1 { draw_w - (col_w + gap) } else { col_w };
                    let sp = GraphSpec {
                        title: format!("{} {i}", i18n::tr("CPU")),
                        value_text: None,
                        series: vec![GraphSeries { data: hist, color: ColorKey::Cpu, fill: true }],
                        auto_scale: false,
                        floor: 100.0,
                        fmt_top: fmt_pct_top,
                    };
                    render_graph(surf, text, &self.pal, self.scale, cx, cy, cw, gh, clip, &sp);
                }
            }
            2 => {
                // Memory: Used Physical Memory, Commit Charge, Hard Faults/sec
                let commit_pct = s.hist_commit.back().copied().unwrap_or(0.0);
                let specs = [
                    GraphSpec {
                        title: i18n::tr("Used Physical Memory").into(),
                        value_text: Some(format!("{}%", pct0(s.mem.used_pct))),
                        series: vec![GraphSeries { data: &s.hist_mem, color: ColorKey::Mem, fill: true }],
                        auto_scale: false,
                        floor: 100.0,
                        fmt_top: fmt_pct_top,
                    },
                    GraphSpec {
                        title: i18n::tr("Commit Charge").into(),
                        value_text: Some(format!("{}%", pct0(commit_pct))),
                        series: vec![GraphSeries { data: &s.hist_commit, color: ColorKey::Mem, fill: true }],
                        auto_scale: false,
                        floor: 100.0,
                        fmt_top: fmt_pct_top,
                    },
                    GraphSpec {
                        title: i18n::tr("Hard Faults/sec").into(),
                        value_text: None,
                        series: vec![GraphSeries { data: &s.hist_faults, color: ColorKey::Mem, fill: true }],
                        auto_scale: true,
                        floor: 100.0,
                        fmt_top: fmt_n0_top,
                    },
                ];
                for sp in &specs {
                    render_graph(surf, text, &self.pal, self.scale, area.x, gy, draw_w, gh, clip, sp);
                    gy += gh + gap;
                }
            }
            3 => {
                // Disk: Disk total + per-disk Queue Length
                let total_sp = GraphSpec {
                    title: i18n::tr("Disk").into(),
                    value_text: None,
                    series: vec![GraphSeries { data: &s.hist_disk_bps, color: ColorKey::Disk, fill: true }],
                    auto_scale: true,
                    floor: 1024.0 * 100.0,
                    fmt_top: fmt_bytes_top,
                };
                render_graph(surf, text, &self.pal, self.scale, area.x, gy, draw_w, gh, clip, &total_sp);
                gy += gh + gap;

                for (name, ds) in &s.disks {
                    if let Some(hist) = s.hist_disk_queue.get(name) {
                        let sp = GraphSpec {
                            title: if en_loc {
                                format!("{name} Queue Length")
                            } else {
                                format!("{name} — {}", i18n::tr("Queue"))
                            },
                            value_text: Some(format!("{}% {}", pct0(ds.active), i18n::tr("Active"))),
                            series: vec![GraphSeries { data: hist, color: ColorKey::Disk, fill: true }],
                            auto_scale: true,
                            floor: 1.0,
                            fmt_top: fmt_n2_top,
                        };
                        render_graph(surf, text, &self.pal, self.scale, area.x, gy, draw_w, gh, clip, &sp);
                        gy += gh + gap;
                    }
                }
            }
            4 => {
                // Network: Network total, TCP Connections, per-adapter utilization
                let net_sp = GraphSpec {
                    title: i18n::tr("Network").into(),
                    value_text: None,
                    series: vec![GraphSeries { data: &s.hist_net_bps, color: ColorKey::Net, fill: true }],
                    auto_scale: true,
                    floor: 1024.0 * 12.5,
                    fmt_top: fmt_bits_top,
                };
                render_graph(surf, text, &self.pal, self.scale, area.x, gy, draw_w, gh, clip, &net_sp);
                gy += gh + gap;

                let tcp_sp = GraphSpec {
                    title: i18n::tr("TCP Connections").into(),
                    value_text: None,
                    series: vec![GraphSeries { data: &s.hist_tcp, color: ColorKey::Net, fill: true }],
                    auto_scale: true,
                    floor: 10.0,
                    fmt_top: fmt_n0_top,
                };
                render_graph(surf, text, &self.pal, self.scale, area.x, gy, draw_w, gh, clip, &tcp_sp);
                gy += gh + gap;

                for (name, ad) in &s.adapters {
                    if let Some(hist) = s.hist_net_util.get(name) {
                        let sp = GraphSpec {
                            title: name.clone(),
                            value_text: Some(if en_loc {
                                format!("{}% Network Utilization", n2(ad.util))
                            } else {
                                format!("{}% {}", n2(ad.util), i18n::tr("Utilization"))
                            }),
                            series: vec![GraphSeries { data: hist, color: ColorKey::Net, fill: true }],
                            auto_scale: false,
                            floor: 100.0,
                            fmt_top: fmt_pct_top,
                        };
                        render_graph(surf, text, &self.pal, self.scale, area.x, gy, draw_w, gh, clip, &sp);
                        gy += gh + gap;
                    }
                }
            }
            _ => {}
        }

        // Right-pane vertical scrollbar
        if need_sb {
            let sx = area.x + area.w - sb;
            self.graph_vscroll_rect = Rect { x: sx, y: vp_y, w: sb, h: vp_h };
            let min_th = self.px(24).max(16);
            let min_hit = (14.0 * self.scale).round() as i32;
            self.graph_vscroll = VScrollbar::compute(
                sx,
                vp_y,
                sb,
                vp_h,
                vp_h,
                content_h,
                scroll,
                min_th,
                min_hit,
            );
            if let Some(vsb) = self.graph_vscroll {
                surf.fill_rect(sx, vp_y, sb, vp_h, self.pal.scroll_track);
                let m = self.px(1).max(1);
                self.graph_vthumb_rect = Rect {
                    x: sx + m,
                    y: vsb.thumb_y,
                    w: (sb - 2 * m).max(2),
                    h: vsb.thumb_h,
                };
                let active = matches!(self.drag, DragMode::GraphVScroll { .. })
                    || vsb.hit_track(self.hover_pos.0, self.hover_pos.1);
                let col = if active {
                    self.pal.scroll_handle_hover
                } else {
                    self.pal.scroll_handle
                };
                surf.fill_rect(
                    self.graph_vthumb_rect.x,
                    self.graph_vthumb_rect.y,
                    self.graph_vthumb_rect.w,
                    self.graph_vthumb_rect.h,
                    col,
                );
            } else {
                self.graph_vthumb_rect = Rect::default();
            }
        } else {
            self.graph_vscroll = None;
            self.graph_vscroll_rect = Rect::default();
            self.graph_vthumb_rect = Rect::default();
        }
    }

    fn compute_graphs_height(&self, gh: i32, gap: i32) -> i32 {
        match self.tab {
            0 => 4 * gh + 3 * gap,
            1 => {
                let core_rows = self.sampler.hist_cores.len().div_ceil(2) as i32;
                let total_rows = 2 + core_rows;
                total_rows * gh + (total_rows - 1).max(0) * gap
            }
            2 => 3 * gh + 2 * gap,
            3 => {
                let n = 1 + self.sampler.disks.len() as i32;
                n * gh + (n - 1).max(0) * gap
            }
            4 => {
                let n = 2 + self.sampler.adapters.len() as i32;
                n * gh + (n - 1).max(0) * gap
            }
            _ => 0,
        }
    }

    // ------------------------------------------------------------------ cursor & input
    pub fn cursor_at(&self, mx: i32, my: i32) -> CursorKind {
        match self.drag {
            DragMode::HSplit | DragMode::ColResize { .. } => return CursorKind::ResizeEW,
            DragMode::VSplit { .. } => return CursorKind::ResizeNS,
            DragMode::TableVScroll { .. } | DragMode::TableHScroll { .. } | DragMode::GraphVScroll { .. } => {
                return CursorKind::Arrow;
            }
            DragMode::None => {}
        }
        if self.hsplit_rect.contains(mx, my) {
            return CursorKind::ResizeEW;
        }
        for (_, _, r) in &self.vsplit_rects {
            if r.contains(mx, my) {
                return CursorKind::ResizeNS;
            }
        }
        if self.tab == 1 && self.sections[1][2].open && self.search_rect.contains(mx, my) {
            return if self.search_clear_rect.contains(mx, my) {
                CursorKind::Pointer
            } else {
                CursorKind::Text
            };
        }
        for sec in &self.sections[self.tab] {
            if sec.header_rect.contains(mx, my) {
                return CursorKind::Pointer;
            }
            if sec.open {
                if let Some(t) = &sec.table {
                    if t.hit_col_divider(mx, my, self.scale).is_some() {
                        return CursorKind::ResizeEW;
                    }
                }
            }
        }
        CursorKind::Arrow
    }

    pub fn on_motion(&mut self, mx: i32, my: i32) -> bool {
        let prev = self.hover_pos;
        self.hover_pos = (mx, my);
        match self.drag {
            DragMode::None => {
                // Only repaint if hover entered/left an interactive element
                let hit_any = |p: (i32, i32)| -> bool {
                    self.menubar_rects.iter().any(|r| r.contains(p.0, p.1))
                        || self.tab_rects.iter().any(|r| r.contains(p.0, p.1))
                        || self.views_btn_rect.contains(p.0, p.1)
                        || self.graph_vscroll.is_some_and(|s| s.hit_track(p.0, p.1))
                        || self.sections[self.tab].iter().any(|s| {
                            s.header_rect.contains(p.0, p.1)
                                || s.table.as_ref().map(|t| {
                                    t.vscroll.is_some_and(|sb| sb.hit_track(p.0, p.1))
                                        || t.hscroll.is_some_and(|sb| sb.hit_track(p.0, p.1))
                                }).unwrap_or(false)
                        })
                };
                hit_any(prev) || hit_any((mx, my))
            }
            DragMode::HSplit => {
                let w = self.width.max(1) as f32;
                self.h_split_ratio = (mx as f32 / w).clamp(0.25, 0.85);
                true
            }
            DragMode::VSplit { tab, upper_idx, lower_idx, start_y, start_h0, start_h1 } => {
                let dy = my - start_y;
                let total = (start_h0 + start_h1).max(80);
                let min_h = self.px(44);
                let nh0 = (start_h0 + dy).clamp(min_h, (total - min_h).max(min_h));
                let nh1 = (total - nh0).max(min_h);
                let w_sum = self.sections[tab][upper_idx].weight + self.sections[tab][lower_idx].weight;
                self.sections[tab][upper_idx].weight = w_sum * (nh0 as f32 / total as f32);
                self.sections[tab][lower_idx].weight = w_sum * (nh1 as f32 / total as f32);
                true
            }
            DragMode::ColResize { tab, sec, col, start_x, start_w } => {
                let min_cw = self.px(32);
                if let Some(t) = self.sections[tab][sec].table.as_mut() {
                    if let Some(c) = t.cols.get_mut(col) {
                        c.width_px = (start_w + (mx - start_x)).max(min_cw);
                    }
                }
                true
            }
            DragMode::TableVScroll { tab, sec, grab_off } => {
                if let Some(t) = self.sections[tab][sec].table.as_mut() {
                    if let Some(sb) = t.vscroll {
                        t.scroll_y = sb.drag_scroll(my, grab_off);
                    }
                }
                true
            }
            DragMode::TableHScroll { tab, sec, grab_off } => {
                if let Some(t) = self.sections[tab][sec].table.as_mut() {
                    if let Some(sb) = t.hscroll {
                        t.scroll_x = sb.drag_scroll(mx, grab_off);
                    }
                }
                true
            }
            DragMode::GraphVScroll { grab_off } => {
                if let Some(sb) = self.graph_vscroll {
                    self.graph_scroll[self.tab] = sb.drag_scroll(my, grab_off);
                }
                true
            }
        }
    }

    /// Re-read where the pointer is after a modal popup (menu bar, Views, context
    /// menu, About) closed. The popup grabbed the pointer, so the main window got no
    /// MotionNotify while it was open and would otherwise keep painting the hover
    /// highlight of the item that opened it (e.g. "File" or "Views") until the mouse
    /// moved again. `pos` is the pointer in window coordinates, `None` when it is on
    /// another screen; anything outside the window clears the hover.
    pub fn resync_hover(&mut self, pos: Option<(i32, i32)>) -> bool {
        if self.drag != DragMode::None {
            return false;
        }
        let next = match pos {
            Some((x, y)) if x >= 0 && y >= 0 && x < self.width as i32 && y < self.height as i32 => (x, y),
            _ => (-1, -1),
        };
        if next == self.hover_pos {
            return false;
        }
        self.hover_pos = next;
        true
    }

    pub fn on_button_release(&mut self) -> bool {
        if self.drag != DragMode::None {
            match self.drag {
                DragMode::TableVScroll { tab, sec, .. } => {
                    if let Some(t) = self.sections[tab][sec].table.as_mut() {
                        t.vscroll_dragging = false;
                    }
                }
                DragMode::TableHScroll { tab, sec, .. } => {
                    if let Some(t) = self.sections[tab][sec].table.as_mut() {
                        t.hscroll_dragging = false;
                    }
                }
                _ => {}
            }
            self.drag = DragMode::None;
            return true;
        }
        false
    }

    pub fn on_wheel(&mut self, mx: i32, my: i32, up: bool) -> bool {
        let step = TableState::row_height(self.scale);
        let dir = if up { -1 } else { 1 };
        if self.graph_vp_rect.contains(mx, my) {
            let max_s = (self.graph_content_h[self.tab] - self.graph_vp_rect.h).max(0);
            let old = self.graph_scroll[self.tab];
            self.graph_scroll[self.tab] = (old + dir * self.px(18)).clamp(0, max_s);
            return self.graph_scroll[self.tab] != old;
        }
        for sec in &mut self.sections[self.tab] {
            if sec.open && sec.body_rect.contains(mx, my) {
                if let Some(t) = sec.table.as_mut() {
                    let old = t.scroll_y;
                    t.scroll_y += dir * step;
                    t.clamp_scroll(self.scale);
                    return t.scroll_y != old;
                }
            }
        }
        false
    }

    /// Handle left/right click; may open native popups/dialogs via `conn`.
    #[allow(clippy::too_many_arguments)]
    pub fn on_button_press(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        win: Window,
        surf: &mut ShmSurface,
        gc: u32,
        depth: u8,
        text: &mut TextEngine,
        icons: &mut IconLoader,
        apps_mode: ThemeMode,
        button: u8,
        mx: i32,
        my: i32,
        root_x: i32,
        root_y: i32,
    ) -> bool {
        // Right-click on a table row -> select row and open process context menu
        if button == 3 {
            let tab = self.tab;
            for si in 0..self.sections[tab].len() {
                if !self.sections[tab][si].open {
                    continue;
                }
                let hit = self.sections[tab][si]
                    .table
                    .as_ref()
                    .and_then(|t| t.hit_body_row(mx, my, self.scale));
                if let Some((row_idx, _)) = hit {
                    self.focused_sec[tab] = si;
                    self.search_focused = false;
                    let pid = {
                        let t = self.sections[tab][si].table.as_mut().unwrap();
                        t.select_index(row_idx, self.scale);
                        t.rows.get(row_idx).and_then(|r| r.pid)
                    };
                    // Paint blue selection immediately before popup
                    self.render(surf, text);
                    let _ = surf.present(conn, win, gc, depth);
                    if let Some(pid) = pid {
                        self.open_process_menu(conn, screen_num, win, surf, gc, depth, text, icons, pid, root_x, root_y);
                    }
                    return true;
                }
            }
            return false;
        }

        if button != 1 {
            return false;
        }

        // Menubar click -> open native menubar dropdown with horizontal flyover
        for i in 0..4 {
            if self.menubar_rects[i].contains(mx, my) {
                self.search_focused = false;
                self.open_menubar(conn, screen_num, win, surf, gc, depth, text, icons, apps_mode, i, root_x - mx, root_y - my);
                return true;
            }
        }

        // Tab bar click
        for i in 0..5 {
            if self.tab_rects[i].contains(mx, my) {
                if self.tab != i {
                    self.tab = i;
                    self.search_focused = false;
                    self.tick_on_redraw();
                }
                return true;
            }
        }

        // Views ▾ button click
        if self.views_btn_rect.contains(mx, my) {
            let ox = root_x - mx;
            let oy = root_y - my;
            self.open_views_menu(
                conn,
                screen_num,
                win,
                surf,
                gc,
                depth,
                text,
                icons,
                ox + self.views_btn_rect.x,
                oy + self.views_btn_rect.y + self.views_btn_rect.h,
            );
            return true;
        }

        // Horizontal splitter drag
        if self.hsplit_rect.contains(mx, my) {
            self.drag = DragMode::HSplit;
            return true;
        }

        // Vertical splitter drag
        for &(u, l, r) in &self.vsplit_rects {
            if r.contains(mx, my) {
                let h0 = self.sections[self.tab][u].body_rect.h;
                let h1 = self.sections[self.tab][l].body_rect.h;
                self.drag = DragMode::VSplit {
                    tab: self.tab,
                    upper_idx: u,
                    lower_idx: l,
                    start_y: my,
                    start_h0: h0,
                    start_h1: h1,
                };
                return true;
            }
        }

        // Graph scrollbar
        if let Some(sb) = self.graph_vscroll {
            if let Some((grab_off, jumped)) = sb.on_press(mx, my) {
                if let Some(ns) = jumped {
                    self.graph_scroll[self.tab] = ns;
                }
                self.drag = DragMode::GraphVScroll { grab_off };
                return true;
            }
        }

        // CPU Handles search input
        if self.tab == 1 && self.sections[1][2].open && self.search_rect.contains(mx, my) {
            if self.search_clear_rect.contains(mx, my) {
                self.search_text.clear();
                self.clear_handle_search();
                self.search_focused = true;
                return true;
            }
            self.search_focused = true;
            return true;
        }
        self.search_focused = false;

        // Accordion section headers & tables
        let tab = self.tab;
        for si in 0..self.sections[tab].len() {
            if self.sections[tab][si].header_rect.contains(mx, my) {
                self.sections[tab][si].open = !self.sections[tab][si].open;
                self.tick_on_redraw();
                return true;
            }
            if !self.sections[tab][si].open {
                continue;
            }
            let Some(t) = self.sections[tab][si].table.as_mut() else {
                continue;
            };
            if let Some(col) = t.hit_col_divider(mx, my, self.scale) {
                let start_w = t.cols[col].width_px;
                self.drag = DragMode::ColResize { tab, sec: si, col, start_x: mx, start_w };
                return true;
            }
            if let Some(col) = t.hit_col_header(mx, my) {
                t.toggle_sort(col, &self.ticked);
                return true;
            }
            if let Some(sb) = t.vscroll {
                if let Some((grab_off, jumped)) = sb.on_press(mx, my) {
                    if let Some(ns) = jumped {
                        t.scroll_y = ns;
                    }
                    t.vscroll_dragging = true;
                    self.drag = DragMode::TableVScroll {
                        tab,
                        sec: si,
                        grab_off,
                    };
                    return true;
                }
            }
            if let Some(sb) = t.hscroll {
                if let Some((grab_off, jumped)) = sb.on_press(mx, my) {
                    if let Some(ns) = jumped {
                        t.scroll_x = ns;
                    }
                    t.hscroll_dragging = true;
                    self.drag = DragMode::TableHScroll {
                        tab,
                        sec: si,
                        grab_off,
                    };
                    return true;
                }
            }
            if let Some((row_idx, on_checkbox)) = t.hit_body_row(mx, my, self.scale) {
                self.focused_sec[tab] = si;
                if on_checkbox {
                    let key_opt = t.rows.get(row_idx).and_then(|r| Some((r.pid?, r.start?)));
                    if let Some(tk) = key_opt {
                        if !self.ticked.remove(&tk) {
                            self.ticked.insert(tk);
                        }
                        self.detail_for = None;
                        self.refresh_tab_tables();
                    }
                } else {
                    t.select_index(row_idx, self.scale);
                }
                return true;
            }
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    fn open_menubar(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        win: Window,
        surf: &mut ShmSurface,
        gc: u32,
        depth: u8,
        text: &mut TextEngine,
        icons: &mut IconLoader,
        apps_mode: ThemeMode,
        start_idx: usize,
        win_origin_x: i32,
        win_origin_y: i32,
    ) {
        let rects: Vec<(i32, i32, i32, i32)> = self
            .menubar_rects
            .iter()
            .map(|r| (win_origin_x + r.x, win_origin_y + r.y, r.w, r.h))
            .collect();
        let mut active = start_idx;
        let light = self.pal.light;

        loop {
            let items = match active {
                0 => vec![MenuItem::action("exit", i18n::tr("Exit")).with_shortcut("Ctrl+Q")],
                1 => vec![
                    MenuItem::action("stop", i18n::tr("Stop Monitoring")).with_enabled(self.monitoring),
                    MenuItem::action("start", i18n::tr("Start Monitoring")).with_enabled(!self.monitoring),
                    MenuItem::Separator,
                    MenuItem::action("refresh", i18n::tr("Refresh")).with_shortcut("F5"),
                ],
                2 => vec![MenuItem::submenu(
                    i18n::tr("Theme"),
                    vec![
                        MenuItem::action("theme-follow", i18n::tr("Follow the Apps Setting")).with_mark(
                            if self.theme_setting == ThemeSetting::Follow { MenuMark::Radio } else { MenuMark::None },
                        ),
                        MenuItem::action("theme-light", i18n::tr("Light")).with_mark(
                            if self.theme_setting == ThemeSetting::Light { MenuMark::Radio } else { MenuMark::None },
                        ),
                        MenuItem::action("theme-dark", i18n::tr("Dark")).with_mark(
                            if self.theme_setting == ThemeSetting::Dark { MenuMark::Radio } else { MenuMark::None },
                        ),
                    ],
                )],
                _ => vec![MenuItem::action("about", i18n::tr("About Resource Monitor")).with_shortcut("F1")],
            };

            let r = self.menubar_rects[active];
            let mut repaint = || {
                let _ = surf.present(conn, win, gc, depth);
            };
            let outcome = show_menubar_menu_with_expose(
                conn,
                screen_num,
                text,
                icons,
                &items,
                win_origin_x + r.x,
                win_origin_y + r.y + r.h,
                self.scale,
                None,
                Some(light),
                Some(&mut repaint),
                &rects,
                active,
            );
            match outcome {
                MenuOutcome::SwitchMenu(next) if next < 4 => {
                    active = next;
                    continue;
                }
                MenuOutcome::Picked(id) => {
                    match id.as_str() {
                        "exit" => self.quit_requested = true,
                        "stop" => self.set_monitoring(conn, win, false),
                        "start" => self.set_monitoring(conn, win, true),
                        "refresh" => self.refresh_now(),
                        "theme-follow" => self.set_theme_setting(ThemeSetting::Follow, apps_mode),
                        "theme-light" => self.set_theme_setting(ThemeSetting::Light, apps_mode),
                        "theme-dark" => self.set_theme_setting(ThemeSetting::Dark, apps_mode),
                        "about" => self.show_about(conn, screen_num, win, surf, gc, depth, text),
                        _ => {}
                    }
                    break;
                }
                _ => break,
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn open_views_menu(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        win: Window,
        surf: &mut ShmSurface,
        gc: u32,
        depth: u8,
        text: &mut TextEngine,
        icons: &mut IconLoader,
        root_x: i32,
        root_y: i32,
    ) {
        let items = vec![
            MenuItem::action("large", i18n::tr("Large")).with_mark(if self.graph_size == GraphSize::Large { MenuMark::Radio } else { MenuMark::None }),
            MenuItem::action("medium", i18n::tr("Medium")).with_mark(if self.graph_size == GraphSize::Medium { MenuMark::Radio } else { MenuMark::None }),
            MenuItem::action("small", i18n::tr("Small")).with_mark(if self.graph_size == GraphSize::Small { MenuMark::Radio } else { MenuMark::None }),
        ];
        let mut repaint = || {
            let _ = surf.present(conn, win, gc, depth);
        };
        if let Some(id) = show_context_menu_with_expose(
            conn,
            screen_num,
            text,
            icons,
            &items,
            root_x,
            root_y,
            self.scale,
            None,
            Some(self.pal.light),
            Some(&mut repaint),
        ) {
            if let Some(sz) = GraphSize::from_str_opt(&id) {
                self.set_graph_size(sz);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn open_process_menu(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        win: Window,
        surf: &mut ShmSurface,
        gc: u32,
        depth: u8,
        text: &mut TextEngine,
        icons: &mut IconLoader,
        pid: u32,
        root_x: i32,
        root_y: i32,
    ) {
        let proc_info = self.sampler.procs.get(&pid).map(|p| {
            (
                p.start,
                p.ended.is_some(),
                p.state,
                p.comm.clone(),
                p.cmdline.clone(),
            )
        });
        let ended = proc_info.as_ref().map(|x| x.1).unwrap_or(true);
        let is_suspended = proc_info
            .as_ref()
            .map(|x| matches!(x.2, 'T' | 't'))
            .unwrap_or(false);
        let gated = self.gate_text.is_some();
        let suspend_blocked = proc_info
            .as_ref()
            .and_then(|x| {
                if x.1 || matches!(x.2, 'T' | 't') {
                    None
                } else {
                    actions::suspend_block_reason(pid, &x.3, &x.4)
                }
            })
            .is_some();

        let items = vec![
            MenuItem::action("end", i18n::tr("End Process")).with_enabled(!ended && !gated),
            MenuItem::action("end-tree", i18n::tr("End Process Tree")).with_enabled(!ended && !gated),
            MenuItem::Separator,
            MenuItem::action("chain", i18n::tr("Analyze Wait Chain...")).with_enabled(!ended),
            MenuItem::Separator,
            MenuItem::action("suspend", i18n::tr("Suspend Process"))
                .with_enabled(!ended && !is_suspended && !suspend_blocked && !gated),
            MenuItem::action("resume", i18n::tr("Resume Process"))
                .with_enabled(!ended && is_suspended && !gated),
        ];

        let mut repaint = || {
            let _ = surf.present(conn, win, gc, depth);
        };
        if let Some(act) = show_context_menu_with_expose(
            conn,
            screen_num,
            text,
            icons,
            &items,
            root_x,
            root_y,
            self.scale,
            None,
            Some(self.pal.light),
            Some(&mut repaint),
        ) {
            let start = proc_info.map(|x| x.0);
            self.execute_process_action(conn, screen_num, win, surf, gc, depth, text, &act, pid, start);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_process_action(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        win: Window,
        surf: &mut ShmSurface,
        gc: u32,
        depth: u8,
        text: &mut TextEngine,
        action: &str,
        pid: u32,
        start: Option<u64>,
    ) {
        if action == "chain" {
            let info = details::wait_chain(pid, &self.sampler.root);
            let mut repaint = || {
                let _ = surf.present(conn, win, gc, depth);
            };
            waitchain::show_wait_chain_dialog(
                waitchain::DialogHost {
                    conn,
                    screen_num,
                    parent: win,
                    text,
                    pal: &self.pal,
                    scale: self.scale,
                },
                &info,
                &mut repaint,
            );
            return;
        }
        let Some(st) = start else { return };
        let Some(name) = self.sampler.procs.get(&pid).map(|p| p.image.clone()) else {
            return;
        };
        let warning = match actions::check(pid, Some(st), &self.sampler.root, Some(action)) {
            Ok((_c, _a, warn)) => warn,
            Err(why) => {
                let mut repaint = || {
                    let _ = surf.present(conn, win, gc, depth);
                };
                let why_tr = i18n::tr_dyn(&why);
                dialogs::show_confirm_dialog(
                    conn,
                    screen_num,
                    win,
                    text,
                    self.scale,
                    self.pal.light,
                    &ConfirmOpts {
                        title: i18n::tr(DISPLAY_NAME),
                        heading: i18n::tr("Action Refused"),
                        body: &why_tr,
                        confirm_label: i18n::tr("OK"),
                        cancel_label: i18n::tr("Close"),
                        danger: true,
                    },
                    &mut repaint,
                );
                return;
            }
        };

        let mut targets = vec![(pid, st)];
        if action == "end-tree" {
            let kids = details::children(&self.sampler.procs, pid);
            let mut list: Vec<(u32, u64)> = kids
                .into_iter()
                .filter_map(|c| self.sampler.procs.get(&c).map(|p| (c, p.start)))
                .collect();
            list.push((pid, st));
            targets = list;
        }

        let en_loc = i18n::current_locale() == "en";
        let warning_tr = warning.as_deref().map(|w| i18n::tr_dyn(w).into_owned());
        let mut repaint = || {
            let _ = surf.present(conn, win, gc, depth);
        };
        match action {
            "end" | "end-tree" => {
                let heading = if en_loc {
                    if action == "end" {
                        format!("End {name}?")
                    } else {
                        format!("End process tree of {name}?")
                    }
                } else if action == "end" {
                    format!("{} {name}?", i18n::tr("End process"))
                } else {
                    format!("{} — {name}?", i18n::tr("End process tree"))
                };
                let base_body = if action == "end" {
                    i18n::tr("If an open program is associated with this process, it will close and you will lose any unsaved data.").to_string()
                } else if en_loc {
                    format!(
                        "This ends {name} and the {} process(es) it started. Open programs among them close and unsaved data is lost.",
                        targets.len().saturating_sub(1)
                    )
                } else {
                    format!(
                        "{}: {name} (+{}). {}",
                        i18n::tr("End process tree"),
                        targets.len().saturating_sub(1),
                        i18n::tr("If an open program is associated with this process, it will close and you will lose any unsaved data.")
                    )
                };
                let body = match warning_tr {
                    Some(ref w) => format!("{w}\n\n{base_body}"),
                    None => base_body,
                };
                let confirm_lbl = if action == "end" {
                    i18n::tr("End process")
                } else {
                    i18n::tr("End process tree")
                };
                let ok = dialogs::show_confirm_dialog(
                    conn,
                    screen_num,
                    win,
                    text,
                    self.scale,
                    self.pal.light,
                    &ConfirmOpts {
                        title: &heading,
                        heading: &heading,
                        body: &body,
                        confirm_label: confirm_lbl,
                        cancel_label: i18n::tr("Cancel"),
                        danger: warning.is_some(),
                    },
                    &mut repaint,
                );
                if !ok {
                    return;
                }
                for &(tp, ts) in &targets {
                    let _ = actions::end(tp, Some(ts), &self.sampler.root);
                }
                self.pending_kills.push(PendingKill {
                    due: Instant::now() + Duration::from_secs(2),
                    targets,
                });
                self.refresh_now();
            }
            "suspend" => {
                let heading = if en_loc {
                    format!("Suspend {name}?")
                } else {
                    format!("{} {name}?", i18n::tr("Suspend process"))
                };
                let base_body = if en_loc {
                    format!(
                        "Suspending {name} pauses it until you resume it. Any window or task waiting on it will stop responding."
                    )
                } else {
                    format!("{}: {name}", i18n::tr("Suspend Process"))
                };
                let body = match warning_tr {
                    Some(ref w) => format!("{w}\n\n{base_body}"),
                    None => base_body,
                };
                let ok = dialogs::show_confirm_dialog(
                    conn,
                    screen_num,
                    win,
                    text,
                    self.scale,
                    self.pal.light,
                    &ConfirmOpts {
                        title: &heading,
                        heading: &heading,
                        body: &body,
                        confirm_label: i18n::tr("Suspend"),
                        cancel_label: i18n::tr("Cancel"),
                        danger: warning.is_some(),
                    },
                    &mut repaint,
                );
                if !ok {
                    return;
                }
                let _ = actions::suspend(pid, Some(st), &self.sampler.root);
                self.refresh_now();
            }
            "resume" => {
                let _ = actions::resume(pid, Some(st), &self.sampler.root);
                self.refresh_now();
            }
            _ => {}
        }
    }

    pub fn set_monitoring(&mut self, conn: &RustConnection, win: Window, on: bool) {
        self.monitoring = on;
        window_geom::set_window_title(conn, win, &self.window_title());
        let _ = conn.flush();
        if on {
            self.refresh_now();
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show_about(
        &self,
        conn: &RustConnection,
        screen_num: usize,
        win: Window,
        surf: &mut ShmSurface,
        gc: u32,
        depth: u8,
        text: &mut TextEngine,
    ) {
        let mut repaint = || {
            let _ = surf.present(conn, win, gc, depth);
        };
        dialogs::show_about_dialog(
            conn,
            screen_num,
            win,
            text,
            self.scale,
            self.pal.light,
            &AboutInfo {
                app_name: i18n::tr(DISPLAY_NAME),
                version: VERSION,
                summary: i18n::tr("Live system monitor showing per-process processor, memory, disk, and network activity."),
                bullets: &[
                    i18n::tr("Overview, CPU, Memory, Disk, and Network tabs with live graphs"),
                    i18n::tr("Per-process filtering across tables, plus handle, module, and port views"),
                    i18n::tr("Process controls: End, End Tree, Suspend, Resume, and Wait Chain"),
                ],
                shortcuts: &[
                    ("F5", i18n::tr("Refresh readings now")),
                    ("F1", i18n::tr("About Resource Monitor")),
                    (i18n::tr("Menu / Shift+F10"), i18n::tr("Open process context menu")),
                    ("Ctrl+Tab", i18n::tr("Switch to next tab")),
                    ("Space", i18n::tr("Tick / untick the selected process")),
                    ("Ctrl+Q", i18n::tr("Exit")),
                ],
                footer: "NFUA OS",
            },
            &mut repaint,
        );
    }

    /// Open context menu via keyboard (Menu key / Shift+F10) at selected row.
    #[allow(clippy::too_many_arguments)]
    pub fn open_keyboard_context_menu(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        win: Window,
        surf: &mut ShmSurface,
        gc: u32,
        depth: u8,
        text: &mut TextEngine,
        icons: &mut IconLoader,
    ) {
        let tab = self.tab;
        let si = self.focused_sec[tab].min(self.sections[tab].len().saturating_sub(1));
        if !self.sections[tab][si].open {
            return;
        }
        let info = self.sections[tab][si].table.as_ref().and_then(|t| {
            let idx = t.selected_index()?;
            let pid = t.rows.get(idx)?.pid?;
            let rh = TableState::row_height(self.scale);
            let rx = t.body_rect.x + self.px(40);
            let ry = t.body_rect.y + (idx as i32 + 1) * rh - t.scroll_y;
            Some((pid, rx, ry))
        });
        let Some((pid, lx, ly)) = info else { return };
        let screen = &conn.setup().roots[screen_num];
        let (ox, oy) = conn
            .translate_coordinates(win, screen.root, lx as i16, ly as i16)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| (r.dst_x as i32, r.dst_y as i32))
            .unwrap_or((lx, ly));
        self.open_process_menu(conn, screen_num, win, surf, gc, depth, text, icons, pid, ox, oy);
    }
}

/// Render the Physical Memory segmented bar & legend matching `MemoryBar.paintEvent`.
fn render_memory_bar(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    rect: Rect,
    m: &MemStats,
) {
    if rect.w < 10 || rect.h < 10 {
        return;
    }
    let px = |v: i32| ((v as f32) * scale).round() as i32;
    let b = px(1).max(1);
    surf.fill_rect(rect.x, rect.y, rect.w, rect.h, pal.table);
    surf.stroke_rect(rect.x, rect.y, rect.w, rect.h, b, pal.border);
    if m.total == 0 {
        return;
    }
    let clip = Rect {
        x: rect.x + b,
        y: rect.y + b,
        w: (rect.w - 2 * b).max(0),
        h: (rect.h - 2 * b).max(0),
    }
    .to_clip();

    let parts: [(&str, u64, ColorKey); 5] = [
        (i18n::tr("Hardware Reserved"), m.reserved, ColorKey::GraphFrame),
        (i18n::tr("In Use"), m.in_use, ColorKey::Disk),
        (i18n::tr("Modified"), m.modified, ColorKey::Net),
        (i18n::tr("Standby"), m.standby, ColorKey::Cpu),
        (i18n::tr("Free"), m.free, ColorKey::GraphGrid),
    ];
    let sum_parts: u64 = parts.iter().map(|p| p.1).sum();
    let total = m.installed.max(m.total).max(sum_parts).max(1) as f64;

    let x0 = rect.x + px(12);
    let y0 = rect.y + px(12);
    let w = (rect.w - px(24)).max(10);
    let h = px(30);

    let mut xf = x0 as f64;
    let bar_clip = Rect { x: x0, y: y0, w, h }.to_clip().intersect(clip);
    for &(_label, val, ck) in &parts {
        let ww = w as f64 * (val as f64) / total;
        if ww > 0.0 {
            let sx = xf.floor() as i32;
            let ex = (xf + ww).ceil() as i32;
            let r = ClipRect { x: sx, y: y0, w: (ex - sx).max(1), h }.intersect(bar_clip);
            if r.w > 0 && r.h > 0 {
                surf.fill_rect(r.x, r.y, r.w, r.h, pal.color(ck));
            }
        }
        xf += ww;
    }
    surf.stroke_rect(x0, y0, w, h, b, pal.graph_frame);

    // 5-column legend under bar
    let ly = y0 + h + px(10);
    let col_w = w as f64 / 5.0;
    let sq = px(10).max(6);
    for (i, &(label, val, ck)) in parts.iter().enumerate() {
        let lx = x0 + (col_w * i as f64).round() as i32;
        surf.fill_rect(lx, ly + px(3), sq, sq, pal.color(ck));
        let room = (col_w as i32 - px(16)).max(1);
        let elided = text.elide_right(label, room, 12.0, scale, FontRole::UiBold);
        draw_text_clipped_vcenter(
            surf,
            text,
            lx + px(14),
            ly,
            px(16),
            ClipRect { x: lx + px(14), y: ly, w: room, h: px(16) }.intersect(clip),
            &elided,
            12.0,
            scale,
            FontRole::UiBold,
            pal.table_text,
        );
        let mb_txt = format!("{} {}", mb(val), i18n::tr("MB"));
        draw_text_clipped_vcenter(
            surf,
            text,
            lx + px(14),
            ly + px(16),
            px(16),
            ClipRect { x: lx + px(14), y: ly + px(16), w: room, h: px(16) }.intersect(clip),
            &mb_txt,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.table_text,
        );
    }

    // 4 summary lines below legend
    let sy = ly + px(46);
    let inst_lbl = if m.installed_source == "modules" {
        i18n::tr("Installed")
    } else {
        i18n::tr("Installed (est.)")
    };
    let lines = [
        (i18n::tr("Available"), m.available),
        (i18n::tr("Cached"), m.cached),
        (i18n::tr("Total"), m.total),
        (inst_lbl, m.installed),
    ];
    let max_lbl_w = lines
        .iter()
        .map(|&(l, _)| text.measure_width(l, 12.0, scale, FontRole::UiRegular))
        .max()
        .unwrap_or(0);
    let val_x = (x0 + px(14) + max_lbl_w + px(16)).max(x0 + px(134));
    for (i, &(label, val)) in lines.iter().enumerate() {
        let y = sy + i as i32 * px(17);
        draw_text_clipped_vcenter(
            surf,
            text,
            x0 + px(14),
            y,
            px(16),
            clip,
            label,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        let vtxt = format!("{} {}", format::mb(val), i18n::tr("MB"));
        draw_text_clipped_vcenter(
            surf,
            text,
            val_x,
            y,
            px(16),
            clip,
            &vtxt,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.table_text,
        );
    }
}

fn wrapped_note_lines(text: &mut TextEngine, max_w: i32, msg: &str, font_px: f32, scale: f32) -> i32 {
    let mut cur = String::new();
    let mut count = 0i32;
    for word in msg.split_whitespace() {
        let cand = if cur.is_empty() {
            word.to_string()
        } else {
            format!("{cur} {word}")
        };
        if !cur.is_empty() && text.measure_width(&cand, font_px, scale, FontRole::UiRegular) > max_w {
            count += 1;
            cur = word.to_string();
        } else {
            cur = cand;
        }
    }
    if !cur.is_empty() {
        count += 1;
    }
    count.max(1)
}

#[allow(clippy::too_many_arguments)]
fn render_wrapped_note(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    line_h: i32,
    clip: ClipRect,
    msg: &str,
    font_px: f32,
    scale: f32,
    rgb: (u8, u8, u8),
) {
    let mut cur = String::new();
    let mut cy = y;
    for word in msg.split_whitespace() {
        let cand = if cur.is_empty() {
            word.to_string()
        } else {
            format!("{cur} {word}")
        };
        if !cur.is_empty() && text.measure_width(&cand, font_px, scale, FontRole::UiRegular) > max_w {
            draw_text_clipped_vcenter(surf, text, x, cy, line_h, clip, &cur, font_px, scale, FontRole::UiRegular, rgb);
            cy += line_h;
            cur = word.to_string();
        } else {
            cur = cand;
        }
    }
    if !cur.is_empty() {
        draw_text_clipped_vcenter(surf, text, x, cy, line_h, clip, &cur, font_px, scale, FontRole::UiRegular, rgb);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resmon_app_tabs_filter_and_status() {
        let _g = crate::tests::test_locale_guard("en");
        let mut app = ResMonApp::new(
            2.0,
            2160,
            1320,
            GraphSize::Medium,
            ThemeSetting::Follow,
            ThemeMode::Dark,
            "#0078d7".into(),
        );
        app.refresh_now();
        assert_eq!(app.current_tab_name(), "overview");
        assert!(app.ticks >= 1);
        assert!(app.set_tab_by_name("cpu"));
        assert_eq!(app.current_tab_name(), "cpu");
        assert!(app.set_tab_by_name("memory"));
        assert!(app.set_tab_by_name("disk"));
        assert!(app.set_tab_by_name("network"));
        assert!(!app.set_tab_by_name("nonexistent"));

        // Theme switching Follow / Light / Dark
        app.set_theme_setting(ThemeSetting::Light, ThemeMode::Dark);
        assert!(app.pal.light);
        assert_eq!(app.status_map().get("theme").and_then(Value::as_str), Some("light"));
        assert_eq!(app.status_map().get("theme_setting").and_then(Value::as_str), Some("light"));

        app.set_theme_setting(ThemeSetting::Dark, ThemeMode::Light);
        assert!(!app.pal.light);
        assert_eq!(app.status_map().get("theme").and_then(Value::as_str), Some("dark"));

        // Ticking our own PID filters tables and populates "Filtered by ..."
        let my_pid = std::process::id();
        if let Some(st) = app.sampler.procs.get(&my_pid).map(|p| p.start) {
            app.ticked.insert((my_pid, st));
            app.set_tab_by_name("overview");
            app.refresh_tab_tables();
            let mem_hdr = &app.sections[0][3].parts;
            assert!(mem_hdr.iter().any(|p| p.text.starts_with("Filtered by ")));
            let mem_rows = &app.sections[0][3].table.as_ref().unwrap().rows;
            assert_eq!(mem_rows.len(), 1);
            assert_eq!(mem_rows[0].pid, Some(my_pid));
        }
    }

    #[test]
    fn test_resync_hover_after_modal_popup() {
        let mut app = ResMonApp::new(
            2.0,
            2160,
            1320,
            GraphSize::Medium,
            ThemeSetting::Follow,
            ThemeMode::Dark,
            "#0078d7".into(),
        );
        // Click on "File": the last motion the window saw was on the menu bar item.
        app.on_motion(36, 20);
        assert_eq!(app.hover_pos, (36, 20));
        // The menu closed with the pointer far below: the stale hover must go.
        assert!(app.resync_hover(Some((705, 400))));
        assert_eq!(app.hover_pos, (705, 400));
        // Unchanged position: nothing to repaint.
        assert!(!app.resync_hover(Some((705, 400))));
        // Pointer outside the window or on another screen clears the hover.
        assert!(app.resync_hover(Some((5000, 10))));
        assert_eq!(app.hover_pos, (-1, -1));
        app.on_motion(10, 10);
        assert!(app.resync_hover(None));
        assert_eq!(app.hover_pos, (-1, -1));
        // During a drag the drag owns the pointer position.
        app.on_motion(10, 10);
        app.drag = DragMode::HSplit;
        assert!(!app.resync_hover(Some((900, 900))));
        assert_eq!(app.hover_pos, (10, 10));
    }

    #[test]
    fn test_i18n_ukrainian_render_and_widths() {
        let _g = crate::tests::test_locale_guard("uk");
        let Some(mut text) = TextEngine::new(None) else {
            return;
        };
        let mut app = ResMonApp::new(
            2.0,
            2160,
            1320,
            GraphSize::Medium,
            ThemeSetting::Follow,
            ThemeMode::Dark,
            "#0078d7".into(),
        );
        app.refresh_now();
        assert_eq!(app.window_title(), "Монітор ресурсів");
        app.monitoring = false;
        assert!(app.window_title().contains("Зупинено"));
        app.monitoring = true;

        let mut surf = ShmSurface::new_offscreen(2160, 1320);
        for ti in 0..5 {
            app.tab = ti;
            app.refresh_tab_tables();
            app.render(&mut surf, &mut text);
        }
        // Menubar and tab rects fit cleanly without overlap.
        for pair in app.menubar_rects.windows(2) {
            assert!(pair[0].x + pair[0].w <= pair[1].x);
        }
        for pair in app.tab_rects.windows(2) {
            assert!(pair[0].x + pair[0].w <= pair[1].x);
        }
        assert!(app.views_btn_rect.w > 0);
    }
}
