//! Pixel-accurate 1:1 200% HiDPI renderer for `nfua-taskmgr-rs` matching C++/Qt6 `nfua-taskmgr`.
//!
//! Uses `FontRole::UiRegular` / `FontRole::UiBold` everywhere (zero dotted-zero monospace!),
//! exact Dark & Light palettes + 7-step heat-map from `theme_tm.rs`, antialiased `tiny-skia`
//! performance curves, draggable 17px scrollbars, and returns complete hit-test regions for
//! every interactive button, tab, menu, header, row, chevron, sidebar card, and scrollbar!

use std::collections::HashSet;

use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use tiny_skia::{Color, Paint, PathBuilder, Pixmap, Stroke, Transform};

use crate::nvml::{GPU_HAS_CLOCK_GFX, GPU_HAS_CLOCK_MEM, GPU_HAS_ENGINES, GPU_HAS_FAN, GPU_HAS_PCIE, GPU_HAS_POWER, GPU_HAS_POWER_LIMIT, GPU_HAS_SHARED, GPU_HAS_TEMP, GPU_HAS_VRAM};
use crate::telemetry::{
    fmt_bytes, fmt_epoch_local, fmt_hms, fmt_net_col, fmt_net_rate, fmt_power_label,
    fmt_rate_bytes, fmt_total_bytes, fmt_uptime, nice_max, power_heat, CpuKind, ProcEntry,
    ProcGroup, ProcSection, Telemetry,
};
use crate::theme_tm::{
    ColumnWidths, Rgb, TableKind, TaskMgrConfig, TmPalette, COL_MAX_LOGICAL, COL_MIN_LOGICAL,
};

pub const PT_TO_PX: f32 = 96.0 / 72.0; // Exact Qt6 9pt @ 192 DPI = 24px Arial (uniform 2px hard-pixel stems!)
pub const PT_BIG: f32 = 15.0; // Exact C++ `theme.cpp:255` `@ptBig = g_pt + 6 = 15pt` uniform across ALL Perf pages!

pub const TAB_NAMES: [&str; 7] = [
    "Processes",
    "Performance",
    "App history",
    "Startup",
    "Users",
    "Details",
    "Services",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainTab {
    Processes = 0,
    Performance = 1,
    AppHistory = 2,
    Startup = 3,
    Users = 4,
    Details = 5,
    Services = 6,
}

impl MainTab {
    pub fn from_name(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "performance" | "perf" => Self::Performance,
            "history" | "apphistory" | "app_history" => Self::AppHistory,
            "startup" => Self::Startup,
            "users" => Self::Users,
            "details" => Self::Details,
            "services" => Self::Services,
            _ => Self::Processes,
        }
    }
    pub fn key(self) -> &'static str {
        match self {
            Self::Processes => "processes",
            Self::Performance => "performance",
            Self::AppHistory => "history",
            Self::Startup => "startup",
            Self::Users => "users",
            Self::Details => "details",
            Self::Services => "services",
        }
    }
    pub fn has_filter(self) -> bool {
        matches!(self, Self::Processes | Self::Startup | Self::Details | Self::Services)
    }
    pub fn table_kind(self) -> Option<TableKind> {
        match self {
            Self::Processes => Some(TableKind::Processes),
            Self::Performance => None,
            Self::AppHistory => Some(TableKind::AppHistory),
            Self::Startup => Some(TableKind::Startup),
            Self::Users => Some(TableKind::Users),
            Self::Details => Some(TableKind::Details),
            Self::Services => Some(TableKind::Services),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PerfItem {
    Cpu,
    Memory,
    Disk(usize),
    Net(usize),
    Gpu(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortCol {
    Name,
    Status,
    Cpu,
    Memory,
    Disk,
    Network,
    Gpu,
    Pid,
    User,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HitTarget {
    Menu(usize),          // 0=File, 1=Options, 2=View
    Tab(MainTab),
    TabScrollLeft,
    TabScrollRight,
    SearchBox,
    SortCol(SortCol),
    AppHistSort(usize),   // 0=Name, 1=CPU time, 2=Network, 3=GPU time, 4=Last used
    ColHeader { tab: TableKind, col: usize },
    ColDivider { tab: TableKind, col: usize },
    AppHistRow { key: String, name: String },
    SectionToggle(ProcSection),
    GroupChevron(String),
    ProcRow { key: String, pid: u32 },
    DetailRow { pid: u32 },
    StartupRow(usize),
    ServiceRow(usize),
    UserChevron(u32),
    UserGroupChevron(String),
    UserRow(u32),
    UserGroupRow { uid: u32, key: String, pid: u32 },
    UserProcRow { pid: u32 },
    FewerRow(u32),
    PerfSidebar { item: PerfItem, id: String, idx: usize },
    PerfGraphArea,
    GpuSlotCaption(usize),
    GpuSlotGraph(usize),
    ToggleFewer,
    FooterAction,         // End task / Enable / Disable
    FooterResmon,
    FooterServices,
    FooterSpanPill,
    FooterSpeedPill,
    ClearAppHistory,
    ScrollbarTrack,
    HScrollbarTrack,
}

#[derive(Debug, Clone)]
pub struct HitRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub target: HitTarget,
}

pub struct UiState {
    pub tab: MainTab,
    pub tab_scroll: usize,
    pub fewer: bool,
    /// `0` = normal, `1` = Sidebar Summary view, `2` = Graph summary view (graph-only mode)
    pub summary_mode: u8,
    pub show_side_graphs: bool,
    pub perf_sel: PerfItem,
    pub active_top_menu: Option<usize>,
    pub sort_col: SortCol,
    pub sort_asc: bool,
    pub app_hist_sort: usize,
    pub app_hist_asc: bool,
    pub search_text: String,
    pub search_focused: bool,
    pub apps_expanded: bool,
    pub bg_expanded: bool,
    pub sys_expanded: bool,
    pub expanded_groups: HashSet<String>,
    pub expanded_users: HashSet<u32>,
    pub users_auto_expanded: bool,
    pub expanded_user_groups: HashSet<String>,
    pub selected_proc_key: Option<String>,
    pub selected_pid: Option<u32>,
    pub selected_startup: Option<usize>,
    pub selected_service: Option<usize>,
    pub selected_user_uid: Option<u32>,
    pub selected_user_group: Option<String>,
    pub selected_app_hist: Option<String>,
    pub scroll_row: usize,
    pub perf_side_scroll: usize,
    pub hover_xy: (i32, i32),
    pub last_hover_target: Option<HitTarget>,
    pub dragging_scroll: bool,
    /// Pointer offset inside the thumb when a vertical thumb drag started.
    pub scroll_grab_off: i32,
    pub scroll_track_y: i32,
    pub scroll_track_h: i32,
    pub last_total_rows: usize,
    pub last_vis_rows: usize,
    pub perf_card_ids: Vec<String>,
    pub perf_side_y: i32,
    pub perf_card_h: i32,
    pub perf_total_cards: usize,
    pub perf_vis_cards: usize,
    pub drag_side_insert: Option<usize>,
    pub drag_gpu_slot: Option<usize>,
    pub drag_gpu_target: Option<usize>,
    pub col_widths: ColumnWidths,
    pub h_scroll: i32,
    pub last_table_total_w_log: i32,
    pub last_table_view_w_log: i32,
    pub dragging_hscroll: bool,
    /// Pointer offset inside the thumb when a horizontal thumb drag started.
    pub hscroll_grab_off: i32,
    pub hscroll_track_x: i32,
    pub hscroll_track_w: i32,
    pub active_col_drag: Option<(TableKind, usize)>,
    pub hover_col_divider: Option<(TableKind, usize)>,
    pub show_kernel_threads: bool,
    pub details_hidden_cols: HashSet<usize>,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            tab: MainTab::Processes,
            tab_scroll: 0,
            fewer: false,
            summary_mode: 0,
            show_side_graphs: true,
            perf_sel: PerfItem::Cpu,
            active_top_menu: None,
            sort_col: SortCol::Name,
            sort_asc: true,
            app_hist_sort: 1, // CPU time descending (matches C++!)
            app_hist_asc: false,
            search_text: String::new(),
            search_focused: false,
            apps_expanded: true,
            bg_expanded: true,
            sys_expanded: true,
            expanded_groups: HashSet::new(),
            expanded_users: HashSet::new(),
            users_auto_expanded: false,
            expanded_user_groups: HashSet::new(),
            selected_proc_key: None,
            selected_pid: None,
            selected_startup: None,
            selected_service: None,
            selected_user_uid: None,
            selected_user_group: None,
            selected_app_hist: None,
            scroll_row: 0,
            perf_side_scroll: 0,
            hover_xy: (-1, -1),
            last_hover_target: None,
            dragging_scroll: false,
            scroll_grab_off: 0,
            scroll_track_y: 0,
            scroll_track_h: 1,
            last_total_rows: 0,
            last_vis_rows: 1,
            perf_card_ids: Vec::new(),
            perf_side_y: 0,
            perf_card_h: 124,
            perf_total_cards: 0,
            perf_vis_cards: 1,
            drag_side_insert: None,
            drag_gpu_slot: None,
            drag_gpu_target: None,
            col_widths: ColumnWidths::default(),
            h_scroll: 0,
            last_table_total_w_log: 0,
            last_table_view_w_log: 1043,
            dragging_hscroll: false,
            hscroll_grab_off: 0,
            hscroll_track_x: 0,
            hscroll_track_w: 1,
            active_col_drag: None,
            hover_col_divider: None,
            show_kernel_threads: false,
            details_hidden_cols: HashSet::new(),
        }
    }
}

#[derive(Clone)]
enum FlatProcRow<'a> {
    Spacer,
    Section { title: String, section: ProcSection, expanded: bool },
    Group(&'a ProcGroup),
    Child(&'a ProcEntry),
}

fn pt_in(x: i32, y: i32, rx: i32, ry: i32, rw: i32, rh: i32) -> bool {
    x >= rx && x < rx + rw && y >= ry && y < ry + rh
}

/// Crisp generic blue-header mini window icon matching `cpp_processes_dark.png`!
fn draw_generic_app_icon(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, pal: &TmPalette) {
    let hdr = (sz / 4).max(2);
    let body = if pal.light { (252, 252, 252) } else { (236, 240, 246) };
    let bdr = if pal.light { (120, 145, 175) } else { (90, 128, 172) };
    let top = (0x32, 0x78, 0xc8);
    surf.fill_rect(x, y, sz, sz, body);
    surf.fill_rect(x, y, sz, hdr, top);
    surf.stroke_rect(x, y, sz, sz, 1, bdr);
}

/// Crisp 8-tooth gear icon matching `cpp_services_dark.png`!
fn draw_gear_icon(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, col: Rgb) {
    let cx = x + sz / 2;
    let cy = y + sz / 2;
    let r_out = (sz as f32) * 0.44;
    let r_in = (sz as f32) * 0.30;
    let r_hole = (sz as f32) * 0.14;
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let buf = surf.pixels_mut();
    for dy in -(sz / 2)..=(sz / 2) {
        let py = cy + dy;
        if py < 0 || py >= bh { continue; }
        for dx in -(sz / 2)..=(sz / 2) {
            let px = cx + dx;
            if px < 0 || px >= bw { continue; }
            let d = ((dx * dx + dy * dy) as f32).sqrt();
            if d < r_hole || d > r_out { continue; }
            let ang = (dy as f32).atan2(dx as f32);
            let tooth = ((ang * 8.0).cos()) > 0.05;
            if d <= r_in || tooth {
                let off = ((py as usize) * (bw as usize) + (px as usize)) * 4;
                buf[off] = col.2;
                buf[off + 1] = col.1;
                buf[off + 2] = col.0;
                buf[off + 3] = 255;
            }
        }
    }
}

/// Crisp user silhouette icon for the Users tab.
fn draw_user_icon(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, col: Rgb) {
    let head_r = (sz as f32 * 0.22).round() as i32;
    let cx = x + sz / 2;
    let head_cy = y + (sz as f32 * 0.32).round() as i32;
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let buf = surf.pixels_mut();
    for dy in -head_r..=head_r {
        for dx in -head_r..=head_r {
            if dx * dx + dy * dy <= head_r * head_r {
                let px = cx + dx;
                let py = head_cy + dy;
                if px >= 0 && px < bw && py >= 0 && py < bh {
                    let off = ((py as usize) * (bw as usize) + (px as usize)) * 4;
                    buf[off] = col.2;
                    buf[off + 1] = col.1;
                    buf[off + 2] = col.0;
                    buf[off + 3] = 255;
                }
            }
        }
    }
    let sh_y = y + (sz as f32 * 0.58).round() as i32;
    let sh_h = (y + sz - sh_y - 1).max(2);
    let sh_w = (sz as f32 * 0.72).round() as i32;
    surf.fill_rect(cx - sh_w / 2, sh_y, sh_w, sh_h, col);
}

/// Draw real app icon via `IconLoader`, gear icon for `:service` / `Service Host:`, or C++ blue-header mini-window fallback!
fn draw_item_icon(
    surf: &mut ShmSurface,
    icons: &mut IconLoader,
    icon_key: &str,
    name: &str,
    x: i32,
    y: i32,
    sz: i32,
    pal: &TmPalette,
) {
    if icon_key == ":service" || name.starts_with("Service Host:") {
        draw_gear_icon(surf, x, y, sz, pal.dim);
        return;
    }
    if !icon_key.is_empty() {
        if let Some(ic) = icons.load(icon_key, sz as u32) {
            surf.blit_icon(x, y, ic);
            return;
        }
    }
    draw_generic_app_icon(surf, x, y, sz, pal);
}

fn ellipsize(text: &mut TextEngine, s: &str, max_w: i32, pt: f32, scale: f32, role: FontRole) -> String {
    if text.measure_width(s, pt, scale, role) <= max_w {
        return s.to_string();
    }
    let mut out = String::new();
    for ch in s.chars() {
        let mut cand = out.clone();
        cand.push(ch);
        cand.push_str("...");
        if text.measure_width(&cand, pt, scale, role) > max_w {
            break;
        }
        out.push(ch);
    }
    out.push_str("...");
    out
}

/// Crisp right-aligned text helper (uses `FontRole::UiRegular` / `UiBold` — zero dotted zeros!).
#[allow(clippy::too_many_arguments)]
fn draw_text_right(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    right_x: i32,
    baseline_y: i32,
    min_x: i32,
    s: &str,
    pt: f32,
    scale: f32,
    role: FontRole,
    col: Rgb,
) {
    let tw = text.measure_width(s, pt, scale, role);
    let x = (right_x - tw).max(min_x);
    surf.draw_text(text, x, baseline_y, right_x + 2, s, pt, scale, role, col);
}

/// Clamp horizontal span `[x, x + w)` strictly inside `[min_x, max_x)`.
fn clip_rect_x(x: i32, w: i32, min_x: i32, max_x: i32) -> Option<(i32, i32)> {
    let x0 = x.max(min_x);
    let x1 = (x + w).min(max_x);
    if x1 > x0 {
        Some((x0, x1 - x0))
    } else {
        None
    }
}

/// Left-aligned table cell text with strict column + viewport right clipping and clean ellipsizing.
#[allow(clippy::too_many_arguments)]
fn draw_cell_text_left(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    origin_x: i32,
    baseline_y: i32,
    col_right_x: i32,
    table_w: i32,
    s: &str,
    pt: f32,
    scale: f32,
    role: FontRole,
    col: Rgb,
) {
    let clip_max = col_right_x.min(table_w);
    if clip_max <= 0 || origin_x >= clip_max || col_right_x <= origin_x {
        return;
    }
    let avail = col_right_x - origin_x;
    if text.measure_width(s, pt, scale, role) > avail {
        let disp = ellipsize(text, s, avail, pt, scale, role);
        surf.draw_text(text, origin_x, baseline_y, clip_max, &disp, pt, scale, role, col);
    } else {
        surf.draw_text(text, origin_x, baseline_y, clip_max, s, pt, scale, role, col);
    }
}

/// Right-aligned table cell text strictly clipped to `[min_x, col_right_x.min(table_w))`.
#[allow(clippy::too_many_arguments)]
fn draw_cell_text_right(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    right_x: i32,
    baseline_y: i32,
    min_x: i32,
    col_right_x: i32,
    table_w: i32,
    s: &str,
    pt: f32,
    scale: f32,
    role: FontRole,
    col: Rgb,
) {
    let clip_max = col_right_x.min(table_w);
    if clip_max <= 0 || min_x >= clip_max || right_x <= min_x {
        return;
    }
    let tw = text.measure_width(s, pt, scale, role);
    let x = (right_x - tw).max(min_x);
    if x < clip_max {
        surf.draw_text(text, x, baseline_y, clip_max, s, pt, scale, role, col);
    }
}

struct TableColLayout {
    xs: Vec<i32>,
    ws: Vec<i32>,
    total_w_log: i32,
    view_w_log: i32,
    has_hscroll: bool,
}

fn compute_table_layout(
    ui: &mut UiState,
    tab: TableKind,
    table_w_px: i32,
    scale: f32,
) -> TableColLayout {
    let sc = scale.max(0.5);
    let view_w_log = ((table_w_px as f32) / sc).round().max(320.0) as i32;
    let mut widths_log = ui.col_widths.effective(tab, view_w_log);
    if tab == TableKind::Details && !ui.details_hidden_cols.is_empty() {
        for (i, w) in widths_log.iter_mut().enumerate() {
            if i > 0 && ui.details_hidden_cols.contains(&i) {
                *w = 0;
            }
        }
    }
    let total_w_log: i32 = widths_log.iter().copied().sum();
    let max_h = (total_w_log - view_w_log).max(0);
    ui.h_scroll = ui.h_scroll.clamp(0, max_h);
    ui.last_table_total_w_log = total_w_log;
    ui.last_table_view_w_log = view_w_log;
    let h_scroll_px = ((ui.h_scroll as f32) * sc).round() as i32;
    let mut xs = Vec::with_capacity(widths_log.len());
    let mut ws = Vec::with_capacity(widths_log.len());
    let mut cur_x = -h_scroll_px;
    for w_log in widths_log {
        let w_px = if w_log == 0 {
            0
        } else {
            ((w_log as f32) * sc).round().max(1.0) as i32
        };
        xs.push(cur_x);
        ws.push(w_px);
        cur_x += w_px;
    }
    TableColLayout {
        xs,
        ws,
        total_w_log,
        view_w_log,
        has_hscroll: total_w_log > view_w_log,
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_col_divider_line(
    surf: &mut ShmSurface,
    ui: &UiState,
    pal: &TmPalette,
    tab: TableKind,
    col: usize,
    div_x: i32,
    hdr_y: i32,
    hdr_h: i32,
    table_w: i32,
) {
    if div_x > 0 && div_x <= table_w {
        if ui.active_col_drag == Some((tab, col)) {
            surf.fill_rect((div_x - 2).max(0), hdr_y, 2, hdr_h, pal.blue);
        } else if ui.hover_col_divider == Some((tab, col)) {
            surf.fill_rect((div_x - 2).max(0), hdr_y, 2, hdr_h, pal.border);
        } else {
            surf.fill_rect(div_x - 1, hdr_y, 1, hdr_h, pal.line);
        }
    }
}

fn push_col_divider_hits(
    tab: TableKind,
    layout: &TableColLayout,
    hdr_y: i32,
    hdr_h: i32,
    table_w: i32,
    scale: f32,
    hits: &mut Vec<HitRect>,
) {
    let half_hit = ((5.0 * scale).round() as i32).max(4);
    for (i, (&cx, &cw)) in layout.xs.iter().zip(&layout.ws).enumerate() {
        let div_x = cx + cw;
        if div_x >= -half_hit && div_x <= table_w + half_hit {
            let hx0 = (div_x - half_hit).max(0);
            let hx1 = (div_x + half_hit + 1).min(table_w);
            if hx1 > hx0 {
                hits.push(HitRect {
                    x: hx0,
                    y: hdr_y,
                    w: hx1 - hx0,
                    h: hdr_h,
                    target: HitTarget::ColDivider { tab, col: i },
                });
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
/// Thumb `(start, length)` along a scrollbar track, in pixels. Shared by
/// painting and by thumb dragging so both always agree.
pub fn scrollbar_thumb(track_start: i32, track_len: i32, offset: i64, max_offset: i64, view: f64, total: f64) -> (i32, i32) {
    let len = if total > 0.0 {
        ((track_len as f64 * view / total).round() as i32).clamp(24.min(track_len), track_len.max(1))
    } else {
        track_len
    };
    let max = max_offset.max(1);
    let frac = offset.clamp(0, max) as f64 / max as f64;
    (track_start + ((track_len - len) as f64 * frac).round() as i32, len)
}

/// Scroll offset for a thumb drag: the thumb keeps the spot where it was
/// grabbed (`grab_off` px from its start) under the pointer, and the full
/// range is covered by the track length minus the thumb length, so the last
/// row is reachable without dragging past the track end.
pub fn scroll_offset_for_drag(pointer: i32, grab_off: i32, track_start: i32, track_len: i32, thumb_len: i32, max_offset: i64) -> i64 {
    let room = track_len - thumb_len;
    if max_offset <= 0 || room <= 0 {
        return 0;
    }
    let frac = ((pointer - grab_off - track_start) as f64 / room as f64).clamp(0.0, 1.0);
    (frac * max_offset as f64).round() as i64
}

fn draw_hscrollbar(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    h_scroll: i32,
    total_w: i32,
    view_w: i32,
    pal: &TmPalette,
    hover_xy: (i32, i32),
    hits: &mut Vec<HitRect>,
) {
    surf.fill_rect(x, y, w, h, pal.scroll_bg);
    if total_w > view_w && w > 16 {
        let (thumb_x, thumb_w) = scrollbar_thumb(
            x,
            w,
            h_scroll as i64,
            (total_w - view_w) as i64,
            view_w as f64,
            total_w as f64,
        );
        let hov = pt_in(hover_xy.0, hover_xy.1, thumb_x, y, thumb_w, h);
        surf.fill_rect(
            thumb_x,
            y + 1,
            thumb_w,
            (h - 2).max(2),
            if hov { pal.scroll_hover } else { pal.scroll_handle },
        );
        hits.push(HitRect {
            x,
            y,
            w,
            h,
            target: HitTarget::HScrollbarTrack,
        });
    }
}

/// Crisp `>` / `v` / `^` chevron drawn pixel-aligned.
fn draw_chevron(surf: &mut ShmSurface, cx: i32, cy: i32, sz: i32, dir: u8, col: Rgb) {
    // dir: 0=right (>), 1=down (v), 2=up (^)
    let half = (sz / 2).max(2);
    for i in 0..=half {
        match dir {
            0 => {
                surf.fill_rect(cx - half / 2 + i, cy - half + i, 2, 2, col);
                surf.fill_rect(cx - half / 2 + i, cy + half - i, 2, 2, col);
            }
            1 => {
                surf.fill_rect(cx - half + i, cy - half / 2 + i, 2, 2, col);
                surf.fill_rect(cx + half - i, cy - half / 2 + i, 2, 2, col);
            }
            _ => {
                surf.fill_rect(cx - half + i, cy + half / 2 - i, 2, 2, col);
                surf.fill_rect(cx + half - i, cy + half / 2 - i, 2, 2, col);
            }
        }
    }
}

/// Draw crisp Performance chart box + scrolling 1px grid + antialiased `tiny-skia` polyline & area fill!
#[allow(clippy::too_many_arguments)]
fn draw_perf_graph(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    samples: &[f32],
    span: usize,
    max_val: f32,
    col: Rgb,
    bg: Rgb,
    grid_cols: usize,
    grid_rows: usize,
    phase: usize,
    scale: f32,
    dashed: bool,
) {
    if w < 8 || h < 8 {
        return;
    }
    surf.fill_rect(x, y, w, h, bg);
    // Exact C++ perfwidgets.cpp 1 physical-pixel grid (`alpha = 46/255`)
    for r in 1..grid_rows {
        let gy = y + ((h as f32) * (r as f32) / (grid_rows as f32)).round() as i32;
        surf.blend_rect(x + 1, gy, (w - 2).max(1), 1, col, 46);
    }
    if grid_cols > 0 && span > 1 {
        let step = (w as f32 / grid_cols as f32) * 0.9;
        let shift = ((phase as f32) * (w as f32 / (span as f32 - 1.0))) % step.max(1.0);
        let mut gx = (x + w - 1) as f32 - shift;
        while gx > (x + 1) as f32 {
            surf.blend_rect(gx.round() as i32, y + 1, 1, (h - 2).max(1), col, 46);
            gx -= step;
        }
    }

    draw_perf_series(surf, x, y, w, h, samples, span, max_val, col, scale, dashed);
    // Crisp 1 physical-pixel cosmetic border matching C++ `QPen(color, 0)`!
    surf.stroke_rect(x, y, w, h, 1, col);
}

/// Overlay a single antialiased `tiny-skia` polyline (+ optional soft pastel fill) inside a graph box.
#[allow(clippy::too_many_arguments)]
fn draw_perf_series(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    samples: &[f32],
    span: usize,
    max_val: f32,
    col: Rgb,
    scale: f32,
    dashed: bool,
) {
    draw_perf_series_alpha(surf, x, y, w, h, samples, span, max_val, col, scale, dashed, 40);
}

#[allow(clippy::too_many_arguments)]
fn draw_perf_series_alpha(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    samples: &[f32],
    span: usize,
    max_val: f32,
    col: Rgb,
    scale: f32,
    dashed: bool,
    fill_alpha: u8,
) {
    let span = span.max(2);
    let n = samples.len().min(span);
    if n >= 2 && max_val > 0.0 && w >= 4 && h >= 4 {
        let iw = (w - 2).max(2) as u32;
        let ih = (h - 2).max(2) as u32;
        if let Some(mut pm) = Pixmap::new(iw, ih) {
            let dx = (iw as f32) / (span - 1) as f32;
            let start = samples.len() - n;
            // When rendering 10x / 30m (up to 18,000 samples) into a narrow box, downsample
            // cleanly to <= 2 vertices per pixel while preserving the exact first & last points.
            let max_pts = (iw as usize * 2).max(2);
            let stride = if n > max_pts { (n / max_pts).max(1) } else { 1 };
            let mut area = PathBuilder::new();
            let mut line = PathBuilder::new();
            let mut first_x = 0.0f32;
            let mut last_x;
            let mut i = 0usize;
            loop {
                let px = (iw as f32) - ((n - 1 - i) as f32) * dx;
                // Peak-preserve within each stride bucket so short spikes never vanish at 10x/30m
                let v = if stride == 1 {
                    samples[start + i]
                } else {
                    let end_b = (i + stride).min(n);
                    let mut peak = samples[start + i];
                    for j in (i + 1)..end_b {
                        if samples[start + j] > peak {
                            peak = samples[start + j];
                        }
                    }
                    peak
                };
                let frac = (v / max_val).clamp(0.0, 1.0);
                let py = (ih as f32 - 1.0) - frac * (ih as f32 - 2.0);
                if i == 0 {
                    first_x = px;
                    area.move_to(px, py);
                    line.move_to(px, py);
                } else {
                    area.line_to(px, py);
                    line.line_to(px, py);
                }
                last_x = px;
                if i + 1 >= n {
                    break;
                }
                i = (i + stride).min(n - 1);
            }
            area.line_to(last_x, ih as f32);
            area.line_to(first_x, ih as f32);
            area.close();

            if !dashed && fill_alpha > 0 {
                if let Some(p) = area.finish() {
                    let mut paint = Paint::default();
                    paint.set_color(Color::from_rgba8(col.0, col.1, col.2, fill_alpha));
                    paint.anti_alias = false;
                    pm.fill_path(&p, &paint, tiny_skia::FillRule::Winding, Transform::identity(), None);
                }
            }
            if let Some(p) = line.finish() {
                let mut paint = Paint::default();
                paint.set_color(Color::from_rgba8(col.0, col.1, col.2, 255));
                paint.anti_alias = true;
                let mut stroke = Stroke {
                    width: (1.2 * scale).max(1.2),
                    ..Stroke::default()
                };
                if dashed {
                    stroke.dash = tiny_skia::StrokeDash::new(vec![4.0 * scale, 3.0 * scale], 0.0);
                }
                pm.stroke_path(&p, &paint, &stroke, Transform::identity(), None);
            }
            // Alpha-composite premul tiny-skia pixmap over BGRA ShmSurface
            let src = pm.data();
            let bw = surf.width() as usize;
            let bh = surf.height() as usize;
            let dst = surf.pixels_mut();
            for py in 0..ih as usize {
                let dy = (y + 1) as usize + py;
                if dy >= bh { break; }
                for px in 0..iw as usize {
                    let dx_u = (x + 1) as usize + px;
                    if dx_u >= bw { break; }
                    let si = (py * iw as usize + px) * 4;
                    let a = src[si + 3] as u32;
                    if a == 0 { continue; }
                    let di = (dy * bw + dx_u) * 4;
                    if di + 2 < dst.len() {
                        let inv = 255 - a;
                        dst[di] = ((src[si + 2] as u32 * 255 + dst[di] as u32 * inv) / 255).min(255) as u8;
                        dst[di + 1] = ((src[si + 1] as u32 * 255 + dst[di + 1] as u32 * inv) / 255).min(255) as u8;
                        dst[di + 2] = ((src[si] as u32 * 255 + dst[di + 2] as u32 * inv) / 255).min(255) as u8;
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_scrollbar(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scroll_row: usize,
    total_rows: usize,
    vis_rows: usize,
    pal: &TmPalette,
    hover_xy: (i32, i32),
    hits: &mut Vec<HitRect>,
) {
    surf.fill_rect(x, y, w, h, pal.scroll_bg);
    if total_rows > vis_rows && h > 16 {
        let (thumb_y, thumb_h) = scrollbar_thumb(
            y,
            h,
            scroll_row as i64,
            total_rows.saturating_sub(vis_rows) as i64,
            vis_rows as f64,
            total_rows as f64,
        );
        let hov = pt_in(hover_xy.0, hover_xy.1, x, thumb_y, w, thumb_h);
        surf.fill_rect(x + 1, thumb_y, (w - 2).max(2), thumb_h, if hov { pal.scroll_hover } else { pal.scroll_handle });
        hits.push(HitRect {
            x,
            y,
            w,
            h,
            target: HitTarget::ScrollbarTrack,
        });
    }
}

pub fn render_frame(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    tel: &Telemetry,
    cfg: &TaskMgrConfig,
    ui: &mut UiState,
    scale: f32,
) -> Vec<HitRect> {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pw = surf.width() as i32;
    let ph = surf.height() as i32;
    let pal = TmPalette::for_mode(cfg.effective_light());
    let mut hits: Vec<HitRect> = Vec::with_capacity(128);

    surf.fill_rect(0, 0, pw, ph, pal.bg);

    // Performance Summary View (`summary_mode == 1`: sidebar cards only) OR
    // Graph Summary View (`summary_mode == 2`: active live graph only, hiding chrome/sidebar/stats!)
    if !ui.fewer && ui.tab == MainTab::Performance && ui.summary_mode != 0 {
        render_performance(surf, text, tel, cfg, ui, &pal, 0, ph, scale, &mut hits);
        return hits;
    }

    // -----------------------------------------------------------------
    // 1. Top Menu Bar (File | Options | View) — 24 logical px + crisp divider
    // -----------------------------------------------------------------
    let b1 = (scale.round() as i32).max(1);
    let menu_h = s(24);
    surf.fill_rect(0, 0, pw, menu_h, pal.bg);
    surf.fill_rect(0, menu_h - b1, pw, b1, pal.line);
    let (ma, _, mlh) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);
    let mut mx = s(4);
    for (idx, lbl) in ["File", "Options", "View"].iter().enumerate() {
        let tw = text.measure_width(lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular);
        let mw = tw + s(16);
        let hov = ui.active_top_menu == Some(idx)
            || pt_in(ui.hover_xy.0, ui.hover_xy.1, mx, 0, mw, menu_h - b1);
        if hov {
            surf.fill_rect(mx, 0, mw, menu_h - b1, if pal.light { (0xcc, 0xe8, 0xff) } else { (0x41, 0x41, 0x41) });
        }
        surf.draw_text(text, mx + s(8), (menu_h - b1 - mlh) / 2 + ma, mx + mw, lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        hits.push(HitRect { x: mx, y: 0, w: mw, h: menu_h, target: HitTarget::Menu(idx) });
        mx += mw;
    }

    // -----------------------------------------------------------------
    // Fewer Details compact mode!
    // -----------------------------------------------------------------
    let foot_h = s(38);
    if ui.fewer {
        surf.fill_rect(0, menu_h, pw, 1, pal.line);
        let list_y = menu_h + s(4);
        let list_h = (ph - list_y - foot_h).max(1);
        let row_h = s(26);
        let mut y = list_y;
        let (ra, _, rlh) = text.line_metrics(9.5, scale * PT_TO_PX, FontRole::UiRegular);
        let apps: Vec<&ProcGroup> = tel.groups.iter().filter(|g| g.section == ProcSection::Apps).collect();
        let show_list: Vec<&ProcGroup> = if apps.is_empty() {
            tel.groups.iter().take(12).collect()
        } else {
            apps
        };
        for g in show_list {
            if y + row_h > list_y + list_h { break; }
            let pid = g.children.first().map(|c| c.pid).unwrap_or(0);
            let sel = ui.selected_pid == Some(pid);
            let hov = pt_in(ui.hover_xy.0, ui.hover_xy.1, 0, y, pw, row_h);
            if sel {
                surf.fill_rect(0, y, pw, row_h, pal.sel_active);
            } else if hov {
                surf.fill_rect(0, y, pw, row_h, pal.hover);
            }
            if let Some(ic) = icons.load(&g.icon_key, s(16) as u32) {
                surf.blit_icon(s(10), y + (row_h - s(16)) / 2, ic);
            } else {
                draw_generic_app_icon(surf, s(10), y + (row_h - s(16)) / 2, s(16), &pal);
            }
            surf.draw_text(text, s(34), y + (row_h - rlh) / 2 + ra, pw - s(16), &g.display_name, 9.5, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            hits.push(HitRect { x: 0, y, w: pw, h: row_h, target: HitTarget::FewerRow(pid) });
            y += row_h;
        }
        render_footer(surf, text, &pal, cfg, ui, pw, ph, foot_h, scale, &mut hits);
        return hits;
    }

    // -----------------------------------------------------------------
    // 2. Tab Strip (7 tabs) + Overflow `< | >` Scroll Buttons + Right-Aligned Search Box
    // -----------------------------------------------------------------
    let tab_y = menu_h;
    let tab_h = s(28);
    surf.fill_rect(0, tab_y, pw, tab_h, pal.bg);
    surf.fill_rect(0, tab_y + tab_h - b1, pw, b1, pal.border);

    let (ta, _, tlh) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);
    let all_tabs = [
        MainTab::Processes,
        MainTab::Performance,
        MainTab::AppHistory,
        MainTab::Startup,
        MainTab::Users,
        MainTab::Details,
        MainTab::Services,
    ];
    let tab_widths: Vec<i32> = TAB_NAMES
        .iter()
        .map(|lbl| text.measure_width(lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular) + s(20))
        .collect();
    let total_tabs_w: i32 = tab_widths.iter().sum::<i32>() + s(4);

    let search_w = if ui.tab.has_filter() {
        let want = s(170);
        if pw >= s(440) { want } else if pw >= s(320) { s(110) } else { 0 }
    } else {
        0
    };
    let search_reserve = if search_w > 0 { search_w + s(12) } else { s(4) };
    let avail_tabs_w = (pw - search_reserve).max(s(80));
    let tabs_overflow = total_tabs_w > avail_tabs_w;
    if !tabs_overflow {
        ui.tab_scroll = 0;
    } else {
        ui.tab_scroll = ui.tab_scroll.min(all_tabs.len().saturating_sub(1));
    }
    let arrow_btn_w = s(18);
    let arrows_total_w = if tabs_overflow { arrow_btn_w * 2 + s(2) } else { 0 };
    let tabs_clip_right = (pw - search_reserve - arrows_total_w).max(s(40));

    let mut tx = s(2);
    for (idx, t) in all_tabs.into_iter().enumerate().skip(ui.tab_scroll) {
        let lbl = TAB_NAMES[idx];
        let tw = tab_widths[idx];
        if tx >= tabs_clip_right {
            break;
        }
        let draw_w = tw.min(tabs_clip_right - tx);
        let act = ui.tab == t;
        let hov = !act && pt_in(ui.hover_xy.0, ui.hover_xy.1, tx, tab_y + s(2), draw_w, tab_h - s(2));
        if act {
            surf.fill_rect(tx, tab_y + s(2), draw_w, tab_h - s(2), pal.tab_sel);
            surf.fill_rect(tx, tab_y + s(2), draw_w, b1, pal.border);
            surf.fill_rect(tx, tab_y + s(2), b1, tab_h - s(2), pal.border);
            if tx + tw <= tabs_clip_right {
                surf.fill_rect(tx + draw_w - b1, tab_y + s(2), b1, tab_h - s(2), pal.border);
            }
            surf.fill_rect(tx + b1, tab_y + tab_h - b1, (draw_w - 2 * b1).max(1), b1, pal.tab_sel);
        } else if hov {
            surf.fill_rect(tx, tab_y + s(2), draw_w, tab_h - s(2) - b1, pal.hover_soft);
        }
        surf.draw_text(
            text,
            tx + s(10),
            tab_y + s(2) + (tab_h - s(2) - tlh) / 2 + ta,
            (tx + draw_w - s(2)).min(tabs_clip_right),
            lbl,
            9.0,
            scale * PT_TO_PX,
            FontRole::UiRegular,
            pal.text,
        );
        hits.push(HitRect { x: tx, y: tab_y + s(2), w: draw_w, h: tab_h - s(2), target: HitTarget::Tab(t) });
        tx += tw;
    }

    if tabs_overflow {
        let ax = tabs_clip_right + s(1);
        let ay = tab_y + s(2);
        let ah = tab_h - s(3);
        let can_left = ui.tab_scroll > 0;
        let can_right = tx > tabs_clip_right || ui.tab_scroll + 1 < all_tabs.len();
        // Left `<` button
        let lhov = can_left && pt_in(ui.hover_xy.0, ui.hover_xy.1, ax, ay, arrow_btn_w, ah);
        surf.fill_rect(ax, ay, arrow_btn_w, ah, if lhov { pal.btn_hover } else { pal.btn_bg });
        surf.stroke_rect(ax, ay, arrow_btn_w, ah, 1, pal.border);
        let lcol = if can_left { pal.text } else { pal.disabled };
        let lcx = ax + arrow_btn_w / 2;
        let lcy = ay + ah / 2;
        let tri = s(3).max(2);
        for d in 0..=tri {
            let h = d * 2 + 1;
            surf.fill_rect(lcx - tri / 2 + d, lcy - d, 1, h, lcol);
        }
        hits.push(HitRect { x: ax, y: ay, w: arrow_btn_w, h: ah, target: HitTarget::TabScrollLeft });
        // Right `>` button
        let rx_btn = ax + arrow_btn_w;
        let rhov = can_right && pt_in(ui.hover_xy.0, ui.hover_xy.1, rx_btn, ay, arrow_btn_w, ah);
        surf.fill_rect(rx_btn, ay, arrow_btn_w, ah, if rhov { pal.btn_hover } else { pal.btn_bg });
        surf.stroke_rect(rx_btn, ay, arrow_btn_w, ah, 1, pal.border);
        let rcol = if can_right { pal.text } else { pal.disabled };
        let rcx = rx_btn + arrow_btn_w / 2;
        for d in 0..=tri {
            let h = (tri - d) * 2 + 1;
            surf.fill_rect(rcx - tri / 2 + d, lcy - (tri - d), 1, h, rcol);
        }
        hits.push(HitRect { x: rx_btn, y: ay, w: arrow_btn_w, h: ah, target: HitTarget::TabScrollRight });
    }

    if search_w > 0 {
        let sx = pw - search_w - s(6);
        let sy = tab_y + s(2);
        let sh = tab_h - s(4);
        surf.fill_rect(sx, sy, search_w, sh, pal.field_bg);
        surf.stroke_rect(sx, sy, search_w, sh, 1, if ui.search_focused { pal.link } else { pal.btn_border });
        let txt = if ui.search_text.is_empty() { "Search name or PID" } else { ui.search_text.as_str() };
        let col = if ui.search_text.is_empty() { pal.grey } else { pal.text };
        surf.draw_text(text, sx + s(6), sy + (sh - tlh) / 2 + ta, sx + search_w - s(6), txt, 9.0, scale * PT_TO_PX, FontRole::UiRegular, col);
        hits.push(HitRect { x: sx, y: sy, w: search_w, h: sh, target: HitTarget::SearchBox });
    }

    // -----------------------------------------------------------------
    // 3. Active Page Content
    // -----------------------------------------------------------------
    let body_y = tab_y + tab_h;
    let body_h = (ph - body_y - foot_h).max(1);
    match ui.tab {
        MainTab::Processes => render_processes(surf, text, icons, tel, cfg, ui, &pal, body_y, body_h, scale, &mut hits),
        MainTab::Performance => render_performance(surf, text, tel, cfg, ui, &pal, body_y, body_h, scale, &mut hits),
        MainTab::AppHistory => render_app_history(surf, text, icons, tel, ui, &pal, body_y, body_h, scale, &mut hits),
        MainTab::Startup => render_startup(surf, text, icons, tel, ui, &pal, body_y, body_h, scale, &mut hits),
        MainTab::Users => render_users(surf, text, icons, tel, cfg, ui, &pal, body_y, body_h, scale, &mut hits),
        MainTab::Details => render_details(surf, text, icons, tel, ui, &pal, body_y, body_h, scale, &mut hits),
        MainTab::Services => render_services(surf, text, tel, ui, &pal, body_y, body_h, scale, &mut hits),
    }

    // -----------------------------------------------------------------
    // 4. Bottom Footer
    // -----------------------------------------------------------------
    render_footer(surf, text, &pal, cfg, ui, pw, ph, foot_h, scale, &mut hits);
    hits
}

/// Sort quanta = the precision each column is shown with. Values that look
/// the same on screen compare equal, so the stable tie-break below decides
/// their order instead of sub-display jitter (0.012% vs 0.009% CPU) that
/// would reshuffle rows on every refresh tick.
pub(crate) const CPU_QUANTUM: f64 = 0.1; // "0.3%"
pub(crate) const MEM_KB_QUANTUM: f64 = 102.4; // "12.3 MB"
pub(crate) const DISK_BPS_QUANTUM: f64 = 0.1 * 1024.0 * 1024.0; // "0.1 MB/s"
pub(crate) const NET_BPS_QUANTUM: f64 = 0.1 * 1_000_000.0 / 8.0; // "0.1 Mbps"
pub(crate) const GPU_QUANTUM: f64 = 1.0; // "3%"

/// Compares two values by what the user sees (rounded to `quantum`).
pub(crate) fn cmp_shown(a: f64, b: f64, quantum: f64) -> std::cmp::Ordering {
    let qa = (a / quantum).round();
    let qb = (b / quantum).round();
    qa.partial_cmp(&qb).unwrap_or(std::cmp::Ordering::Equal)
}

fn directed(ord: std::cmp::Ordering, asc: bool) -> std::cmp::Ordering {
    if asc {
        ord
    } else {
        ord.reverse()
    }
}

/// Primary sort key of a process group for the Processes / Users tabs.
pub(crate) fn cmp_group_metric(a: &ProcGroup, b: &ProcGroup, col: SortCol) -> std::cmp::Ordering {
    match col {
        SortCol::Cpu => cmp_shown(a.cpu_pct as f64, b.cpu_pct as f64, CPU_QUANTUM),
        SortCol::Memory => cmp_shown(a.mem_kb as f64, b.mem_kb as f64, MEM_KB_QUANTUM),
        SortCol::Disk => cmp_shown(a.disk_bps, b.disk_bps, DISK_BPS_QUANTUM),
        SortCol::Network => cmp_shown(a.net_bps, b.net_bps, NET_BPS_QUANTUM),
        SortCol::Gpu => cmp_shown(a.gpu_pct as f64, b.gpu_pct as f64, GPU_QUANTUM),
        _ => cmp_group_name(a, b),
    }
}

/// Fixed tie-break (always A to Z, then by key) shared by every column.
pub(crate) fn cmp_group_name(a: &ProcGroup, b: &ProcGroup) -> std::cmp::Ordering {
    a.display_name
        .to_ascii_lowercase()
        .cmp(&b.display_name.to_ascii_lowercase())
        .then_with(|| a.key.cmp(&b.key))
}

fn build_processes_flat<'a>(tel: &'a Telemetry, cfg: &TaskMgrConfig, ui: &UiState) -> Vec<FlatProcRow<'a>> {
    let q = ui.search_text.trim().to_ascii_lowercase();
    let filter_group = |g: &&ProcGroup| -> bool {
        if q.is_empty() {
            return true;
        }
        g.display_name.to_ascii_lowercase().contains(&q)
            || g.children
                .iter()
                .any(|c| c.pid.to_string().contains(&q) || c.name.to_ascii_lowercase().contains(&q))
    };
    let cmp_group = |a: &&ProcGroup, b: &&ProcGroup| -> std::cmp::Ordering {
        directed(cmp_group_metric(a, b, ui.sort_col), ui.sort_asc).then_with(|| cmp_group_name(a, b))
    };

    let mut apps: Vec<&ProcGroup> = tel
        .groups
        .iter()
        .filter(|g| g.section == ProcSection::Apps && filter_group(g))
        .collect();
    let mut bgs: Vec<&ProcGroup> = tel
        .groups
        .iter()
        .filter(|g| g.section == ProcSection::Background && filter_group(g))
        .collect();
    let mut syss: Vec<&ProcGroup> = tel
        .groups
        .iter()
        .filter(|g| g.section == ProcSection::System && filter_group(g))
        .collect();
    apps.sort_by(cmp_group);
    bgs.sort_by(cmp_group);
    syss.sort_by(cmp_group);

    let mut flat: Vec<FlatProcRow> = Vec::with_capacity(apps.len() + bgs.len() + syss.len() + 16);
    if cfg.group_by_type {
        for (sec_idx, (title, sec, exp, list)) in [
            (
                format!("Apps ({})", apps.len()),
                ProcSection::Apps,
                ui.apps_expanded,
                &apps,
            ),
            (
                format!("Background processes ({})", bgs.len()),
                ProcSection::Background,
                ui.bg_expanded,
                &bgs,
            ),
            (
                format!("System processes ({})", syss.len()),
                ProcSection::System,
                ui.sys_expanded,
                &syss,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            if sec_idx > 0 {
                // Clean vertical breathing room between Apps / Background / System matching C++ 1:1!
                flat.push(FlatProcRow::Spacer);
            }
            flat.push(FlatProcRow::Section {
                title,
                section: sec,
                expanded: exp,
            });
            if exp {
                for g in list {
                    flat.push(FlatProcRow::Group(g));
                    if g.children.len() > 1 && ui.expanded_groups.contains(&g.key) {
                        for c in &g.children {
                            flat.push(FlatProcRow::Child(c));
                        }
                    }
                }
            }
        }
    } else {
        let mut all = apps;
        all.extend(bgs);
        all.extend(syss);
        all.sort_by(cmp_group);
        for g in all {
            flat.push(FlatProcRow::Group(g));
            if g.children.len() > 1 && ui.expanded_groups.contains(&g.key) {
                for c in &g.children {
                    flat.push(FlatProcRow::Child(c));
                }
            }
        }
    }
    flat
}

#[allow(clippy::too_many_arguments)]
fn render_processes(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    tel: &Telemetry,
    cfg: &TaskMgrConfig,
    ui: &mut UiState,
    pal: &TmPalette,
    body_y: i32,
    body_h: i32,
    scale: f32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pw = surf.width() as i32;
    let sb_w = s(17);
    let table_w = (pw - sb_w).max(s(320));

    let layout = compute_table_layout(ui, TableKind::Processes, table_w, scale);
    let x_name = layout.xs[0];
    let c_name = layout.ws[0];
    let x_status = layout.xs[1];
    let c_status = layout.ws[1];
    let x_cpu = layout.xs[2];
    let c_cpu = layout.ws[2];
    let x_mem = layout.xs[3];
    let c_mem = layout.ws[3];
    let x_disk = layout.xs[4];
    let c_disk = layout.ws[4];
    let x_net = layout.xs[5];
    let c_net = layout.ws[5];
    let x_gpu = layout.xs[6];
    let c_gpu = layout.ws[6];
    let x_geng = layout.xs[7];
    let c_geng = layout.ws[7];
    let x_pwr = layout.xs[8];
    let c_pwr = layout.ws[8];
    let x_trd = layout.xs[9];
    let c_trd = layout.ws[9];

    // 2-row tall header (46 logical px) with aggregate totals!
    let hdr_h = s(46);
    surf.fill_rect(0, body_y, pw, hdr_h, pal.bg);
    surf.fill_rect(0, body_y + hdr_h - 1, pw, 1, pal.line);

    let (ba, _, _) = text.line_metrics(12.0, scale * PT_TO_PX, FontRole::UiRegular);
    let (la, _, _) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);
    let cpu_tot = format!("{}%", tel.cpu_pct.round() as u32);
    let mem_tot = format!("{}%", tel.total_mem_pct());
    let disk_tot = format!("{}%", tel.total_disk_pct());
    let net_tot = format!("{}%", tel.total_net_pct());
    let gpu_tot = format!(
        "{}%",
        tel.primary_gpu()
            .map(|g| g.sample.util_3d.max(g.sample.util_enc).max(g.sample.util_dec).round() as u32)
            .unwrap_or(0)
    );

    let cols: [(i32, i32, &str, Option<&str>, bool, Option<SortCol>); 10] = [
        (x_name, c_name, "Name", None, false, Some(SortCol::Name)),
        (x_status, c_status, "Status", None, false, Some(SortCol::Status)),
        (x_cpu, c_cpu, "CPU", Some(cpu_tot.as_str()), true, Some(SortCol::Cpu)),
        (x_mem, c_mem, "Memory", Some(mem_tot.as_str()), true, Some(SortCol::Memory)),
        (x_disk, c_disk, "Disk", Some(disk_tot.as_str()), true, Some(SortCol::Disk)),
        (x_net, c_net, "Network", Some(net_tot.as_str()), true, Some(SortCol::Network)),
        (x_gpu, c_gpu, "GPU", Some(gpu_tot.as_str()), true, Some(SortCol::Gpu)),
        (x_geng, c_geng, "GPU engine", None, false, None),
        (x_pwr, c_pwr, "Power usage", None, false, None),
        (x_trd, c_trd, "Power usage trend", None, false, None),
    ];

    for (col_idx, (cx, cw, title, tot, right_align, sort_col)) in cols.iter().copied().enumerate() {
        if cw <= 0 {
            continue;
        }
        if let Some((vx, vw)) = clip_rect_x(cx, cw, 0, table_w) {
            let hov = ui.hover_col_divider.is_none()
                && ui.active_col_drag.is_none()
                && pt_in(ui.hover_xy.0, ui.hover_xy.1, vx, body_y, vw, hdr_h);
            if hov {
                let hw = if cx + cw <= table_w { (vw - 1).max(0) } else { vw };
                surf.fill_rect(vx, body_y, hw, hdr_h - 1, pal.hover_soft);
            }
            if sort_col == Some(ui.sort_col) {
                let chev_x = cx + cw / 2;
                if chev_x > s(4) && chev_x < table_w - s(4) {
                    draw_chevron(
                        surf,
                        chev_x,
                        body_y + s(5),
                        s(6),
                        if ui.sort_asc { 2 } else { 1 },
                        pal.grey,
                    );
                }
            }
            if let Some(t) = tot {
                draw_cell_text_right(
                    surf,
                    text,
                    cx + cw - s(7),
                    body_y + s(8) + ba,
                    cx + s(2),
                    cx + cw - s(2),
                    table_w,
                    t,
                    12.0,
                    scale * PT_TO_PX,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
            if right_align {
                draw_cell_text_right(
                    surf,
                    text,
                    cx + cw - s(7),
                    body_y + s(28) + la,
                    cx + s(2),
                    cx + cw - s(2),
                    table_w,
                    title,
                    9.0,
                    scale * PT_TO_PX,
                    FontRole::UiRegular,
                    pal.dim,
                );
            } else {
                draw_cell_text_left(
                    surf,
                    text,
                    cx + s(6),
                    body_y + s(28) + la,
                    cx + cw - s(4),
                    table_w,
                    title,
                    9.0,
                    scale * PT_TO_PX,
                    FontRole::UiRegular,
                    pal.dim,
                );
            }
            if let Some(sc) = sort_col {
                hits.push(HitRect {
                    x: vx,
                    y: body_y,
                    w: vw,
                    h: hdr_h,
                    target: HitTarget::SortCol(sc),
                });
            } else {
                hits.push(HitRect {
                    x: vx,
                    y: body_y,
                    w: vw,
                    h: hdr_h,
                    target: HitTarget::ColHeader {
                        tab: TableKind::Processes,
                        col: col_idx,
                    },
                });
            }
        }
        draw_col_divider_line(
            surf,
            ui,
            pal,
            TableKind::Processes,
            col_idx,
            cx + cw,
            body_y,
            hdr_h,
            table_w,
        );
    }
    push_col_divider_hits(
        TableKind::Processes,
        &layout,
        body_y,
        hdr_h,
        table_w,
        scale,
        hits,
    );

    let flat = build_processes_flat(tel, cfg, ui);

    let hsb_h = if layout.has_hscroll { s(17) } else { 0 };
    let list_y = body_y + hdr_h;
    let list_h = (body_h - hdr_h - hsb_h).max(1);
    let row_h = s(22);
    let vis_rows = (list_h / row_h).max(1) as usize;
    let total_rows = flat.len();
    ui.last_total_rows = total_rows;
    ui.last_vis_rows = vis_rows;
    ui.scroll_track_y = list_y;
    ui.scroll_track_h = list_h;
    ui.hscroll_track_x = 0;
    ui.hscroll_track_w = table_w;
    let max_scroll = total_rows.saturating_sub(vis_rows);
    if ui.scroll_row > max_scroll {
        ui.scroll_row = max_scroll;
    }

    let (ra, _, rlh) = text.line_metrics(9.2, scale * PT_TO_PX, FontRole::UiRegular);
    let (sa, _, slh) = text.line_metrics(10.0, scale * PT_TO_PX, FontRole::UiRegular);
    let mem_tot_kb = (tel.mem_total_kb.max(1)) as f64;
    let name_col_r = (x_name + c_name).min(table_w);

    for (slot, row) in flat.iter().skip(ui.scroll_row).take(vis_rows + 1).enumerate() {
        let ry = list_y + (slot as i32) * row_h;
        if ry >= list_y + list_h {
            break;
        }
        let rh = row_h.min(list_y + list_h - ry);
        let base_y = ry + (row_h - rlh) / 2 + ra;
        match row {
            FlatProcRow::Spacer => {}
            FlatProcRow::Section {
                title,
                section,
                expanded,
            } => {
                draw_chevron(
                    surf,
                    s(12),
                    ry + row_h / 2,
                    s(6),
                    if *expanded { 1 } else { 0 },
                    pal.blue,
                );
                draw_cell_text_left(
                    surf,
                    text,
                    s(24),
                    ry + (row_h - slh) / 2 + sa,
                    table_w - s(8),
                    table_w,
                    title,
                    10.0,
                    scale * PT_TO_PX,
                    FontRole::UiRegular,
                    pal.blue,
                );
                hits.push(HitRect {
                    x: 0,
                    y: ry,
                    w: table_w,
                    h: rh,
                    target: HitTarget::SectionToggle(*section),
                });
            }
            FlatProcRow::Group(g) => {
                let first_pid = g.children.first().map(|c| c.pid).unwrap_or(0);
                let sel = ui.selected_proc_key.as_deref() == Some(g.key.as_str());
                let hov = pt_in(ui.hover_xy.0, ui.hover_xy.1, 0, ry, table_w, rh);
                if let Some((bx, bw)) = clip_rect_x(x_name, c_name + c_status, 0, table_w) {
                    if sel {
                        surf.fill_rect(bx, ry, bw, rh, pal.sel_active);
                    } else if hov {
                        surf.fill_rect(bx, ry, bw, rh, pal.hover);
                    }
                }
                let chev_x = x_name + s(12);
                if g.children.len() > 1 {
                    let exp = ui.expanded_groups.contains(&g.key);
                    if chev_x - s(4) >= 0 && chev_x + s(4) < name_col_r {
                        draw_chevron(surf, chev_x, ry + row_h / 2, s(6), if exp { 1 } else { 0 }, pal.grey);
                    }
                    if let Some((chx, chw)) = clip_rect_x(x_name, s(24), 0, name_col_r) {
                        hits.push(HitRect {
                            x: chx,
                            y: ry,
                            w: chw,
                            h: rh,
                            target: HitTarget::GroupChevron(g.key.clone()),
                        });
                    }
                }
                let ic_x = x_name + s(22);
                let ic_sz = s(16);
                if ic_x + ic_sz > 0 && ic_x + ic_sz <= name_col_r {
                    draw_item_icon(surf, icons, &g.icon_key, &g.display_name, ic_x, ry + (row_h - ic_sz) / 2, ic_sz, pal);
                }
                let lbl = if g.children.len() > 1 {
                    format!("{} ({})", g.display_name, g.children.len())
                } else {
                    g.display_name.clone()
                };
                draw_cell_text_left(
                    surf,
                    text,
                    x_name + s(44),
                    base_y,
                    x_status - s(6),
                    table_w,
                    &lbl,
                    9.2,
                    scale * PT_TO_PX,
                    FontRole::UiRegular,
                    pal.text,
                );

                // Heat-map cells (1px right & bottom gap exactly like proctree.cpp line 747!)
                let heat_cells: [(i32, i32, f64, String, bool); 7] = [
                    (x_cpu, c_cpu, g.cpu_pct as f64 / 50.0, format!("{:.1}%", g.cpu_pct), true),
                    (x_mem, c_mem, (g.mem_kb as f64 / mem_tot_kb) * 4.0, format!("{:.1} MB", g.mem_kb as f64 / 1024.0), true),
                    (x_disk, c_disk, g.disk_bps / (60.0 * 1024.0 * 1024.0), format!("{:.1} MB/s", g.disk_bps / (1024.0 * 1024.0)), true),
                    (x_net, c_net, g.net_bps / (6.0 * 1024.0 * 1024.0), fmt_net_col(g.net_bps, cfg.net_unit), true),
                    (x_gpu, c_gpu, g.gpu_pct as f64 / 70.0, format!("{}%", g.gpu_pct.round() as u32), true),
                    (x_pwr, c_pwr, power_heat(g.power_score), fmt_power_label(g.power_score).into(), false),
                    (x_trd, c_trd, power_heat(g.power_score), fmt_power_label(g.power_score).into(), false),
                ];
                // GPU engine column (0 heat base)
                let ge_bg = pal.heat_mod(pal.heat(0.0), sel, hov);
                if let Some((gx, gw)) = clip_rect_x(x_geng, (c_geng - 1).max(0), 0, table_w) {
                    surf.fill_rect(gx, ry, gw, (rh - 1).max(1), ge_bg);
                }
                if !g.gpu_engine.is_empty() {
                    draw_cell_text_left(
                        surf,
                        text,
                        x_geng + s(6),
                        base_y,
                        x_pwr - s(4),
                        table_w,
                        &g.gpu_engine,
                        9.0,
                        scale * PT_TO_PX,
                        FontRole::UiRegular,
                        pal.text,
                    );
                }
                for (cx, cw, hf, val, ralign) in heat_cells {
                    if cw <= 1 {
                        continue;
                    }
                    let cell_bg = pal.heat_mod(pal.heat(hf), sel, hov);
                    if let Some((bx, bw)) = clip_rect_x(cx, cw - 1, 0, table_w) {
                        surf.fill_rect(bx, ry, bw, (rh - 1).max(1), cell_bg);
                    }
                    if ralign {
                        draw_cell_text_right(
                            surf,
                            text,
                            cx + cw - s(7),
                            base_y,
                            cx + s(2),
                            cx + cw - s(2),
                            table_w,
                            &val,
                            9.2,
                            scale * PT_TO_PX,
                            FontRole::UiRegular,
                            pal.text,
                        );
                    } else {
                        draw_cell_text_left(
                            surf,
                            text,
                            cx + s(6),
                            base_y,
                            cx + cw - s(4),
                            table_w,
                            &val,
                            9.0,
                            scale * PT_TO_PX,
                            FontRole::UiRegular,
                            pal.text,
                        );
                    }
                }
                let row_hit_x = (x_name + s(24)).max(0).min(table_w);
                if table_w > row_hit_x {
                    hits.push(HitRect {
                        x: row_hit_x,
                        y: ry,
                        w: table_w - row_hit_x,
                        h: rh,
                        target: HitTarget::ProcRow {
                            key: g.key.clone(),
                            pid: first_pid,
                        },
                    });
                }
            }
            FlatProcRow::Child(c) => {
                let sel = ui.selected_pid == Some(c.pid) && ui.selected_proc_key.is_none();
                let hov = pt_in(ui.hover_xy.0, ui.hover_xy.1, 0, ry, table_w, rh);
                if let Some((bx, bw)) = clip_rect_x(x_name, c_name + c_status, 0, table_w) {
                    if sel {
                        surf.fill_rect(bx, ry, bw, rh, pal.sel_active);
                    } else if hov {
                        surf.fill_rect(bx, ry, bw, rh, pal.hover);
                    }
                }
                let ic_x = x_name + s(38);
                let ic_sz = s(14);
                if ic_x + ic_sz > 0 && ic_x + ic_sz <= name_col_r {
                    draw_generic_app_icon(surf, ic_x, ry + (row_h - ic_sz) / 2, ic_sz, pal);
                }
                draw_cell_text_left(
                    surf,
                    text,
                    x_name + s(58),
                    base_y,
                    x_status - s(6),
                    table_w,
                    &format!("{} ({})", c.name, c.pid),
                    9.0,
                    scale * PT_TO_PX,
                    FontRole::UiRegular,
                    pal.dim,
                );
                let ge_bg = pal.heat_mod(pal.heat(0.0), sel, hov);
                if let Some((gx, gw)) = clip_rect_x(x_geng, (c_geng - 1).max(0), 0, table_w) {
                    surf.fill_rect(gx, ry, gw, (rh - 1).max(1), ge_bg);
                }
                for (cx, cw, hf, val, ralign) in [
                    (x_cpu, c_cpu, c.cpu_pct as f64 / 50.0, format!("{:.1}%", c.cpu_pct), true),
                    (x_mem, c_mem, (c.mem_kb as f64 / mem_tot_kb) * 4.0, format!("{:.1} MB", c.mem_kb as f64 / 1024.0), true),
                    (x_disk, c_disk, c.disk_bps / (60.0 * 1024.0 * 1024.0), format!("{:.1} MB/s", c.disk_bps / (1024.0 * 1024.0)), true),
                    (x_net, c_net, 0.0, "0.0 Mbps".into(), true),
                    (x_gpu, c_gpu, c.gpu_pct as f64 / 70.0, format!("{}%", c.gpu_pct.round() as u32), true),
                    (x_pwr, c_pwr, power_heat(c.power_score), fmt_power_label(c.power_score).into(), false),
                    (x_trd, c_trd, power_heat(c.power_score), fmt_power_label(c.power_score).into(), false),
                ] {
                    if cw <= 1 {
                        continue;
                    }
                    let cell_bg = pal.heat_mod(pal.heat(hf), sel, hov);
                    if let Some((bx, bw)) = clip_rect_x(cx, cw - 1, 0, table_w) {
                        surf.fill_rect(bx, ry, bw, (rh - 1).max(1), cell_bg);
                    }
                    if ralign {
                        draw_cell_text_right(
                            surf,
                            text,
                            cx + cw - s(7),
                            base_y,
                            cx + s(2),
                            cx + cw - s(2),
                            table_w,
                            &val,
                            9.0,
                            scale * PT_TO_PX,
                            FontRole::UiRegular,
                            pal.text,
                        );
                    } else {
                        draw_cell_text_left(
                            surf,
                            text,
                            cx + s(6),
                            base_y,
                            cx + cw - s(4),
                            table_w,
                            &val,
                            8.8,
                            scale * PT_TO_PX,
                            FontRole::UiRegular,
                            pal.text,
                        );
                    }
                }
                hits.push(HitRect {
                    x: 0,
                    y: ry,
                    w: table_w,
                    h: rh,
                    target: HitTarget::DetailRow { pid: c.pid },
                });
            }
        }
    }

    draw_scrollbar(
        surf,
        table_w,
        list_y,
        sb_w,
        list_h,
        ui.scroll_row,
        total_rows,
        vis_rows,
        pal,
        ui.hover_xy,
        hits,
    );
    if layout.has_hscroll {
        draw_hscrollbar(
            surf,
            0,
            list_y + list_h,
            table_w,
            hsb_h,
            ui.h_scroll,
            layout.total_w_log,
            layout.view_w_log,
            pal,
            ui.hover_xy,
            hits,
        );
        surf.fill_rect(table_w, list_y + list_h, sb_w, hsb_h, pal.scroll_bg);
    }
}

/// Draw the CPU Overall or Logical Processors grid (shared between normal view and Graph Summary View).
#[allow(clippy::too_many_arguments)]
fn draw_cpu_graph_area(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    tel: &Telemetry,
    cfg: &TaskMgrConfig,
    pal: &TmPalette,
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
    span: usize,
    scale: f32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    if !cfg.cpu_per_core {
        let data = tel.cpu_hist.slice_last(span);
        draw_perf_graph(surf, rx, ry, rw, rh, &data, span, 100.0, pal.cpu, pal.graph_bg, 4, 10, tel.tick_phase, scale, false);
        if cfg.show_kernel_times {
            let kdata = tel.cpu_kernel_hist.slice_last(span);
            draw_perf_series_alpha(surf, rx, ry, rw, rh, &kdata, span, 100.0, pal.cpu_kernel, scale, false, 76);
            surf.stroke_rect(rx, ry, rw, rh, 1, pal.cpu);
        }
        hits.push(HitRect { x: rx, y: ry, w: rw, h: rh, target: HitTarget::PerfGraphArea });
        return;
    }

    // Logical Processors mini-graph grid matching C++ `CoreGrid::paintEvent` (`perfwidgets.cpp:228-259`):
    // balanced symmetric columns with zero orphan tiles for 4/8/12/16/24/32/64 cores!
    let n = tel.core_hists.len().max(1);
    let cols = match n {
        1 => 1,
        2 => 2,
        3..=4 => 2,
        5..=6 => 3,
        7..=8 => 4,
        9 => 3,
        10..=16 => 4,
        17..=20 => 5,
        21..=24 => 6,
        25..=32 => 8,
        _ => ((n as f64).sqrt().ceil() as usize).clamp(1, n),
    };
    let rows = n.div_ceil(cols).max(1);
    let gap = s(4).max(2);
    let cw = ((rw - gap * (cols as i32 - 1)) / cols as i32).max(s(16));
    let ch = ((rh - gap * (rows as i32 - 1)) / rows as i32).max(s(14));
    let (ba, _, _) = text.line_metrics(7.8, scale * PT_TO_PX, FontRole::UiRegular);

    let mut p_idx = 0usize;
    let mut e_idx = 0usize;
    for i in 0..n {
        let col_i = (i % cols) as i32;
        let row_i = (i / cols) as i32;
        let gx = rx + col_i * (cw + gap);
        let gy = ry + row_i * (ch + gap);
        let w = if col_i + 1 == cols as i32 { (rx + rw - gx).max(cw) } else { cw };
        let h = if row_i + 1 == rows as i32 { (ry + rh - gy).max(ch) } else { ch };

        let cdata = tel
            .core_hists
            .get(i)
            .map(|r| r.slice_last(span))
            .unwrap_or_default();
        draw_perf_graph(surf, gx, gy, w, h, &cdata, span, 100.0, pal.cpu, pal.graph_bg, 2, 4, tel.tick_phase, scale, false);
        if cfg.show_kernel_times {
            if let Some(kr) = tel.core_kernel_hists.get(i) {
                let kdata = kr.slice_last(span);
                draw_perf_series_alpha(surf, gx, gy, w, h, &kdata, span, 100.0, pal.cpu_kernel, scale, false, 80);
                surf.stroke_rect(gx, gy, w, h, 1, pal.cpu);
            }
        }

        // Core label badge (`CPU 0 (P)` / `CPU 8 (E)` on hybrid CPUs, `CPU 0` on homogeneous)
        let kind = tel
            .cpu_meta
            .core_kinds
            .get(i)
            .copied()
            .unwrap_or(CpuKind::Standard);
        let badge = if tel.cpu_meta.is_hybrid {
            match kind {
                CpuKind::Performance => {
                    let lbl = if w >= s(68) {
                        format!("CPU {i} (P)")
                    } else {
                        format!("P{p_idx}")
                    };
                    p_idx += 1;
                    lbl
                }
                CpuKind::Efficiency => {
                    let lbl = if w >= s(68) {
                        format!("CPU {i} (E)")
                    } else {
                        format!("E{e_idx}")
                    };
                    e_idx += 1;
                    lbl
                }
                CpuKind::Standard => format!("CPU {i}"),
            }
        } else if w >= s(52) {
            format!("CPU {i}")
        } else {
            format!("{i}")
        };
        if !badge.is_empty() && h >= s(16) {
            surf.draw_text(
                text,
                gx + s(4),
                gy + s(2) + ba,
                gx + w - s(3),
                &badge,
                7.8,
                scale * PT_TO_PX,
                FontRole::UiRegular,
                pal.grey,
            );
        }
    }
    hits.push(HitRect { x: rx, y: ry, w: rw, h: rh, target: HitTarget::PerfGraphArea });
}

/// Draw GPU 6-slot interactive graph grid (shared between normal view and Graph Summary View).
#[allow(clippy::too_many_arguments)]
fn draw_gpu_graphs_area(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    tel: &Telemetry,
    cfg: &TaskMgrConfig,
    ui: &UiState,
    pal: &TmPalette,
    gi: usize,
    rx: i32,
    ry: i32,
    rw: i32,
    avail_h: i32,
    span: usize,
    scale: f32,
    hits: &mut Vec<HitRect>,
) -> i32 {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let (cap_a, _, _) = text.line_metrics(8.6, scale * PT_TO_PX, FontRole::UiRegular);
    let slots = cfg.normalized_gpu_slots();
    let gap = s(10);
    let gw = ((rw - gap) / 2).max(s(40));
    let cap_h = s(16);
    let eng_h = ((avail_h - cap_h * 4 - s(24)) / 4).clamp(s(36), s(160));
    let sub_h = eng_h;
    let mut y = ry;

    let draw_gpu_slot = |surf: &mut ShmSurface,
                         text: &mut TextEngine,
                         hits: &mut Vec<HitRect>,
                         slot_idx: usize,
                         gx: i32,
                         gy: i32,
                         w: i32,
                         gh: i32| {
        let mid = slots.get(slot_idx).map(|s| s.as_str()).unwrap_or("3d");
        let (caption, top_right, max_v, data) = tel.gpu_metric_series(gi, mid, span);
        let right_w = text.measure_width(&top_right, 8.6, scale * PT_TO_PX, FontRole::UiRegular);
        let cap_max_w = (w - right_w - s(22)).max(s(40));
        let cap_ell = ellipsize(text, caption, cap_max_w, 8.6, scale * PT_TO_PX, FontRole::UiRegular);
        let cap_tw = text.measure_width(&cap_ell, 8.6, scale * PT_TO_PX, FontRole::UiRegular);
        let btn_w = (cap_tw + s(16)).min((w - right_w - s(4)).max(s(24))).max(s(24));
        let cap_hov = pt_in(ui.hover_xy.0, ui.hover_xy.1, gx - s(2), gy - s(1), btn_w + s(4), cap_h + s(1));
        if cap_hov {
            surf.fill_rect(gx - s(2), gy - s(1), btn_w + s(4), cap_h, pal.hover_soft);
        }
        let cap_col = if cap_hov { pal.text } else { pal.grey };
        surf.draw_text(text, gx, gy + cap_a, gx + cap_tw + s(2), &cap_ell, 8.6, scale * PT_TO_PX, FontRole::UiRegular, cap_col);
        draw_chevron(surf, gx + cap_tw + s(8), gy + cap_h / 2, s(5), 1, cap_col);
        draw_text_right(surf, text, gx + w, gy + cap_a, gx + w - right_w - s(4), &top_right, 8.6, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
        hits.push(HitRect {
            x: gx - s(2),
            y: gy - s(1),
            w: btn_w + s(4),
            h: cap_h + s(2),
            target: HitTarget::GpuSlotCaption(slot_idx),
        });

        let box_y = gy + cap_h;
        draw_perf_graph(surf, gx, box_y, w, gh, &data, span, max_v, pal.gpu, pal.graph_bg, 4, 4, tel.tick_phase, scale, false);
        if ui.drag_gpu_target == Some(slot_idx) && ui.drag_gpu_slot != Some(slot_idx) {
            surf.stroke_rect(gx, box_y, w, gh, 2, pal.link);
        }
        hits.push(HitRect {
            x: gx,
            y: box_y,
            w,
            h: gh,
            target: HitTarget::GpuSlotGraph(slot_idx),
        });
    };

    for i in 0..4 {
        let gx = rx + ((i % 2) as i32) * (gw + gap);
        let gy = y + ((i / 2) as i32) * (eng_h + cap_h + s(6));
        draw_gpu_slot(surf, text, hits, i, gx, gy, gw, eng_h);
    }
    y += (eng_h + cap_h + s(6)) * 2 + s(2);
    draw_gpu_slot(surf, text, hits, 4, rx, y, rw, sub_h);
    y += sub_h + cap_h + s(6);
    draw_gpu_slot(surf, text, hits, 5, rx, y, rw, sub_h);
    y + sub_h + cap_h + s(4)
}

#[allow(clippy::too_many_arguments)]
fn render_performance(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    tel: &Telemetry,
    cfg: &TaskMgrConfig,
    ui: &mut UiState,
    pal: &TmPalette,
    body_y: i32,
    body_h: i32,
    scale: f32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pw = surf.width() as i32;
    // Convert wall-clock span seconds (60s..30m) into exact sample count for current poll speed
    // so 30m at Ultra High (10x / 0.1s) spans a real 30 minutes (18,000 samples), not 3 minutes!
    let interval_ms = cfg.interval_ms().max(100);
    let span = ((cfg.span as u64).saturating_mul(1000) / interval_ms)
        .clamp(2, crate::telemetry::RING_CAP as u64) as usize;

    // Clamp `ui.perf_sel` safely if a hot-unplugged USB drive, NIC, or GPU vanished!
    let active_sel = match ui.perf_sel {
        PerfItem::Disk(di) if di >= tel.disks.len() => PerfItem::Cpu,
        PerfItem::Net(ni) if ni >= tel.nets.len() => PerfItem::Cpu,
        PerfItem::Gpu(gi) if gi >= tel.gpus.len() => PerfItem::Cpu,
        ref other => other.clone(),
    };
    if active_sel != ui.perf_sel {
        ui.perf_sel = active_sel.clone();
    }

    // Graph Summary View (`summary_mode == 2`, matching C++ `summary == 2`):
    // Hides chrome, sidebar, headers, and stats — shows ONLY the active live graph!
    if ui.summary_mode == 2 {
        let pad = s(4);
        let gx = pad;
        let gy = body_y + pad;
        let gw = (pw - pad * 2).max(s(40));
        let gh = (body_h - pad * 2).max(s(40));
        match active_sel {
            PerfItem::Cpu => {
                draw_cpu_graph_area(surf, text, tel, cfg, pal, gx, gy, gw, gh, span, scale, hits);
            }
            PerfItem::Memory => {
                let data = tel.mem_hist.slice_last(span);
                draw_perf_graph(surf, gx, gy, gw, gh, &data, span, 100.0, pal.mem, pal.graph_bg, 4, 10, tel.tick_phase, scale, false);
                hits.push(HitRect { x: gx, y: gy, w: gw, h: gh, target: HitTarget::PerfGraphArea });
            }
            PerfItem::Disk(di) => {
                if let Some(d) = tel.disks.get(di) {
                    let ah = ((gh * 3) / 5).max(s(30));
                    let rh = (gh - ah - s(6)).max(s(24));
                    let adata = d.history.slice_last(span);
                    draw_perf_graph(surf, gx, gy, gw, ah, &adata, span, 100.0, pal.disk, pal.graph_bg, 4, 10, tel.tick_phase, scale, false);
                    let peak_bps = d.read_hist.max_last(span).max(d.write_hist.max_last(span));
                    let rate_max = if peak_bps < 1.0 { 100.0 * 1024.0 } else { nice_max(peak_bps * 1.05) };
                    let rd = d.read_hist.slice_last(span);
                    let wr = d.write_hist.slice_last(span);
                    let ry2 = gy + ah + s(6);
                    draw_perf_graph(surf, gx, ry2, gw, rh, &rd, span, rate_max, pal.disk, pal.graph_bg, 4, 6, tel.tick_phase, scale, false);
                    draw_perf_series(surf, gx, ry2, gw, rh, &wr, span, rate_max, pal.disk, scale, true);
                    surf.stroke_rect(gx, ry2, gw, rh, 1, pal.disk);
                    hits.push(HitRect { x: gx, y: gy, w: gw, h: gh, target: HitTarget::PerfGraphArea });
                }
            }
            PerfItem::Net(ni) => {
                if let Some(n) = tel.nets.get(ni) {
                    let peak = n.rx_hist.max_last(span).max(n.tx_hist.max_last(span)).max(100.0);
                    let rx_d = n.rx_hist.slice_last(span);
                    let tx_d = n.tx_hist.slice_last(span);
                    draw_perf_graph(surf, gx, gy, gw, gh, &rx_d, span, peak, pal.net, pal.graph_bg, 4, 10, tel.tick_phase, scale, false);
                    draw_perf_series(surf, gx, gy, gw, gh, &tx_d, span, peak, pal.net, scale, true);
                    surf.stroke_rect(gx, gy, gw, gh, 1, pal.net);
                    hits.push(HitRect { x: gx, y: gy, w: gw, h: gh, target: HitTarget::PerfGraphArea });
                }
            }
            PerfItem::Gpu(gi) => {
                let _ = draw_gpu_graphs_area(surf, text, tel, cfg, ui, pal, gi, gx, gy, gw, gh, span, scale, hits);
            }
        }
        return;
    }

    let summary = ui.summary_mode == 1;
    let narrow_side = !summary && (pw < s(560) || !ui.show_side_graphs);
    // Exact C++ SideList + sideScroll width (`tab_perf.cpp:1692`, `perfwidgets.cpp:644`):
    // SideList content = 232 (or 170 narrow), container = +18 right breathing room = 250 (or 188)!
    let side_right_gap = s(18);
    let side_w = if summary {
        pw
    } else if narrow_side {
        s(188).min((pw * 38) / 100).max(s(128))
    } else {
        s(250)
    };

    // Left sidebar (or full window in Summary View)
    surf.fill_rect(0, body_y, side_w, body_h, pal.bg);
    if !summary {
        surf.fill_rect(side_w - 1, body_y, 1, body_h, pal.line);
    }

    struct SideCard {
        id: String,
        item: PerfItem,
        title: String,
        line1: String,
        line2: String,
        compact_line: String,
        col: Rgb,
        data: Vec<f32>,
        data2: Option<Vec<f32>>,
        max_v: f32,
    }
    let mut cards: Vec<SideCard> = Vec::new();
    let cpu_sub = if tel.cpu_temp_c > 0 {
        format!("{}% {:.2} GHz ({} °C)", tel.cpu_pct.round() as u32, tel.cpu_ghz, tel.cpu_temp_c)
    } else {
        format!("{}% {:.2} GHz", tel.cpu_pct.round() as u32, tel.cpu_ghz)
    };
    cards.push(SideCard {
        id: "cpu".into(),
        item: PerfItem::Cpu,
        title: "CPU".into(),
        compact_line: cpu_sub.clone(),
        line1: cpu_sub,
        line2: String::new(),
        col: pal.cpu,
        data: tel.cpu_hist.slice_last(span),
        data2: None,
        max_v: 100.0,
    });
    let mem_sub = format!(
        "{:.1}/{:.1} GB ({}%)",
        tel.mem_used_kb as f64 / (1024.0 * 1024.0),
        tel.mem_total_kb as f64 / (1024.0 * 1024.0),
        tel.total_mem_pct()
    );
    cards.push(SideCard {
        id: "mem".into(),
        item: PerfItem::Memory,
        title: "Memory".into(),
        compact_line: mem_sub.clone(),
        line1: mem_sub,
        line2: String::new(),
        col: pal.mem,
        data: tel.mem_hist.slice_last(span),
        data2: None,
        max_v: 100.0,
    });
    // Multi-GPU cards (`GPU 0`, `GPU 1`, ...); empty on 0-GPU VMs!
    let gpu_slots = cfg.normalized_gpu_slots();
    for (gi, gs) in tel.gpus.iter().enumerate() {
        let g = &gs.sample;
        let (_, _, gmax, gdata) = tel.gpu_metric_series(gi, &gpu_slots[0], span);
        let util_max = g.util_3d.max(g.util_enc).max(g.util_dec);
        let g2 = if g.asleep {
            "Powered down".into()
        } else {
            let mut l = if g.is_nvml || (g.has & GPU_HAS_ENGINES) != 0 {
                format!("{}%", util_max.round() as u32)
            } else {
                "—".into()
            };
            if g.is_nvml || (g.has & GPU_HAS_TEMP) != 0 {
                if g.temp_c > 0 {
                    l.push_str(&format!(" ({} °C)", g.temp_c));
                }
            }
            if (g.is_nvml || (g.has & GPU_HAS_POWER) != 0) && g.power_w > 0.5 {
                l.push_str(&format!("  {} W", g.power_w.round() as i32));
            }
            l
        };
        cards.push(SideCard {
            id: g.id.clone(),
            item: PerfItem::Gpu(gi),
            title: format!("GPU {gi}"),
            compact_line: g.name.clone(),
            line1: g.name.clone(),
            line2: g2,
            col: pal.gpu,
            data: gdata,
            data2: None,
            max_v: gmax.max(1.0),
        });
    }
    for (i, n) in tel.nets.iter().enumerate() {
        let peak = n.rx_hist.max_last(span).max(n.tx_hist.max_last(span)).max(100.0);
        let s_str = fmt_net_rate(n.tx_bps, cfg.net_unit);
        let r_str = fmt_net_rate(n.rx_bps, cfg.net_unit);
        cards.push(SideCard {
            id: format!("net:{}", n.iface),
            item: PerfItem::Net(i),
            title: n.label.clone(),
            compact_line: format!("S: {s_str} R: {r_str}"),
            line1: format!("S: {s_str}"),
            line2: format!("R: {r_str}"),
            col: pal.net,
            data: n.rx_hist.slice_last(span),
            data2: Some(n.tx_hist.slice_last(span)),
            max_v: peak,
        });
    }
    for (i, d) in tel.disks.iter().enumerate() {
        cards.push(SideCard {
            id: format!("disk:{}", d.dev),
            item: PerfItem::Disk(i),
            title: d.label.clone(),
            compact_line: d.kind.clone(),
            line1: d.kind.clone(),
            line2: format!("{}%", d.active_pct.round() as u32),
            col: pal.disk,
            data: d.history.slice_last(span),
            data2: None,
            max_v: 100.0,
        });
    }

    // Apply user's saved `[perf] order=...` from config.ini if present (exact C++ ordering!)
    if !cfg.perf_order.is_empty() {
        cards.sort_by_key(|c| {
            cfg.perf_order
                .iter()
                .position(|o| o == &c.id || (c.id == "gpu" && o == "gpu:0"))
                .unwrap_or(usize::MAX)
        });
    }

    // Exact C++ SideList metrics (`perfwidgets.cpp:54, 657-699`):
    // Normal / Summary: card_h = 62, mini-graph = (16, +8, 70, 45), title = 12pt, x = 98
    // Compact / Narrow (< 560px): card_h = 44, vertical 4px color bar at x = 6, title = 12pt, x = 18
    let show_graphs = !narrow_side;
    let card_h = s(if show_graphs { 62 } else { 44 });
    let top_pad = s(4);
    let vis_cards = ((body_h - top_pad) / card_h.max(1)).max(1) as usize;
    let card_w = (side_w - side_right_gap).max(s(96));
    let max_side_scroll = cards.len().saturating_sub(vis_cards);
    if ui.perf_side_scroll > max_side_scroll {
        ui.perf_side_scroll = max_side_scroll;
    }
    ui.perf_card_ids = cards.iter().map(|c| c.id.clone()).collect();
    ui.perf_side_y = body_y + top_pad;
    ui.perf_card_h = card_h;
    ui.perf_total_cards = cards.len();
    ui.perf_vis_cards = vis_cards;

    let (ca, _, clh) = text.line_metrics(12.0, scale * PT_TO_PX, FontRole::UiRegular);
    let (sa, _, slh) = text.line_metrics(8.8, scale * PT_TO_PX, FontRole::UiRegular);
    for (slot, c) in cards.iter().skip(ui.perf_side_scroll).take(vis_cards + 1).enumerate() {
        let orig_idx = ui.perf_side_scroll + slot;
        let cy = body_y + top_pad + (slot as i32) * card_h;
        if cy >= body_y + body_h { break; }
        let ch = card_h.min(body_y + body_h - cy);
        let selected = ui.perf_sel == c.item;
        let hovered = !selected && pt_in(ui.hover_xy.0, ui.hover_xy.1, 0, cy, card_w, ch);
        if selected {
            surf.fill_rect(0, cy, card_w, ch, pal.side_sel);
        } else if hovered {
            surf.fill_rect(0, cy, card_w, ch, pal.side_hover);
        }
        let tx = if show_graphs {
            let gx = s(16);
            let gy = cy + s(8);
            let gw = s(70);
            let gh = (card_h - s(17)).max(s(24));
            if gy + gh <= body_y + body_h {
                draw_perf_graph(surf, gx, gy, gw, gh, &c.data, span, c.max_v, c.col, pal.graph_bg, 0, 0, tel.tick_phase, scale, false);
                if let Some(ref d2) = c.data2 {
                    draw_perf_series(surf, gx, gy, gw, gh, d2, span, c.max_v, c.col, scale, true);
                    surf.stroke_rect(gx, gy, gw, gh, 1, c.col);
                }
            }
            s(98)
        } else {
            let bar_h = (ch - s(18)).max(s(12));
            surf.fill_rect(s(6), cy + s(9), s(4).max(3), bar_h, c.col);
            s(18)
        };
        let max_x = card_w - s(6);
        let max_tx_w = (max_x - tx).max(s(24));
        let t_ell = ellipsize(text, &c.title, max_tx_w, 12.0, scale * PT_TO_PX, FontRole::UiRegular);
        let ty = cy + s(if show_graphs { 5 } else { 3 });
        surf.draw_text(text, tx, ty + ca, max_x, &t_ell, 12.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        let l1_src = if show_graphs { &c.line1 } else { &c.compact_line };
        let l1_ell = ellipsize(text, l1_src, max_tx_w, 8.8, scale * PT_TO_PX, FontRole::UiRegular);
        let ly1 = ty + clh;
        surf.draw_text(text, tx, ly1 + sa, max_x, &l1_ell, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.dim);
        if show_graphs && !c.line2.is_empty() {
            let l2_ell = ellipsize(text, &c.line2, max_tx_w, 8.8, scale * PT_TO_PX, FontRole::UiRegular);
            surf.draw_text(text, tx, ly1 + slh + sa, max_x, &l2_ell, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.dim);
        }
        hits.push(HitRect {
            x: 0,
            y: cy,
            w: card_w,
            h: ch,
            target: HitTarget::PerfSidebar { item: c.item.clone(), id: c.id.clone(), idx: orig_idx },
        });
    }

    if cards.len() > vis_cards && body_h > s(32) {
        let sb_w = s(13).min((side_right_gap - s(3)).max(s(6)));
        let sb_x = side_w - sb_w - (if summary { s(2) } else { s(3) });
        surf.fill_rect(sb_x, body_y, sb_w, body_h, pal.scroll_bg);
        let thumb_h = nfua_common_rs::scrollbar::clamp_len(
            (body_h as f64 * vis_cards as f64 / cards.len().max(1) as f64).round() as i32,
            s(22),
            body_h,
        );
        let frac = (ui.perf_side_scroll.min(max_side_scroll.max(1)) as f64) / (max_side_scroll.max(1) as f64);
        let thumb_y = body_y + ((body_h - thumb_h) as f64 * frac).round() as i32;
        surf.fill_rect(sb_x + 1, thumb_y, (sb_w - 2).max(2), thumb_h, pal.scroll_handle);
    }

    if let Some(ins) = ui.drag_side_insert {
        if ins >= ui.perf_side_scroll {
            let rel = ins - ui.perf_side_scroll;
            let iy = (body_y + top_pad + (rel as i32) * card_h).clamp(body_y, body_y + (body_h - s(2)).max(0));
            let thick = s(2).max(2);
            surf.fill_rect(s(4), iy, card_w - s(8), thick, pal.link);
        }
    }

    if summary {
        return;
    }

    // -----------------------------------------------------------------
    // Right Detail Pane matching C++ (Uniform PT_BIG = 15.0pt EVERYWHERE!)
    // -----------------------------------------------------------------
    let rx = side_w + s(if narrow_side { 14 } else { 22 });
    let rw = (pw - rx - s(14)).max(s(160));
    let stacked_stats = rw < s(380);
    let mut y = body_y + s(12);
    let (h_a, _, _) = text.line_metrics(18.0, scale * PT_TO_PX, FontRole::UiRegular);
    let (m_a, _, _) = text.line_metrics(10.5, scale * PT_TO_PX, FontRole::UiRegular);
    let (cap_a, _, _) = text.line_metrics(8.8, scale * PT_TO_PX, FontRole::UiRegular);
    let (big_a, _, _) = text.line_metrics(PT_BIG, scale * PT_TO_PX, FontRole::UiRegular);
    let (lbl_a, _, _) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);

    let span_label = if span < 120 { format!("{span} seconds") } else { format!("{} minutes", span / 60) };
    let chart_h = if stacked_stats {
        (body_h - s(350)).clamp(s(130), s(280))
    } else {
        (body_h - s(242)).max(s(140))
    };

    match active_sel {
        PerfItem::Cpu => {
            surf.draw_text(text, rx, y + h_a, rx + s(100), "CPU", 18.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            let mdl_avail = (rw - s(70)).max(s(60));
            let mdl_ell = ellipsize(text, &tel.cpu_meta.model, mdl_avail, 10.5, scale * PT_TO_PX, FontRole::UiRegular);
            draw_text_right(surf, text, rx + rw, y + s(7) + m_a, rx + s(68), &mdl_ell, 10.5, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            y += s(34);
            let top_cap = if cfg.cpu_per_core {
                format!("% Utilization over {span_label}")
            } else {
                "% Utilization".into()
            };
            surf.draw_text(text, rx, y + cap_a, rx + rw - s(48), &top_cap, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
            draw_text_right(surf, text, rx + rw, y + cap_a, rx + s(140), "100%", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
            y += s(16);
            draw_cpu_graph_area(surf, text, tel, cfg, pal, rx, y, rw, chart_h, span, scale, hits);
            y += chart_h + s(4);
            if !cfg.cpu_per_core {
                surf.draw_text(text, rx, y + cap_a, rx + s(180), &span_label, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                draw_text_right(surf, text, rx + rw, y + cap_a, rx + rw - s(40), "0", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                y += s(20);
            } else {
                y += s(12);
            }

            // Big metrics (Uniform PT_BIG = 15.0pt!)
            let big_right = if stacked_stats { rx + rw } else { rx + s(212) };
            let spd_x = rx + if stacked_stats { s(112).min(rw / 2) } else { s(74) };
            surf.draw_text(text, rx, y + lbl_a, spd_x, "Utilization", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
            surf.draw_text(text, rx, y + s(16) + big_a, spd_x, &format!("{}%", tel.cpu_pct.round() as u32), PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            surf.draw_text(text, spd_x, y + lbl_a, big_right, "Speed", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
            surf.draw_text(text, spd_x, y + s(16) + big_a, big_right, &format!("{:.2} GHz", tel.cpu_ghz), PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);

            let y2 = y + s(46);
            let thr_x = rx + if stacked_stats { s(112).min(rw / 2) } else { s(72) };
            let hdl_x = rx + if stacked_stats { s(166).min((rw * 72) / 100) } else { s(134) };
            surf.draw_text(text, rx, y2 + lbl_a, thr_x, "Processes", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
            surf.draw_text(text, rx, y2 + s(16) + big_a, thr_x, &tel.proc_count.to_string(), PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            surf.draw_text(text, thr_x, y2 + lbl_a, hdl_x, "Threads", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
            surf.draw_text(text, thr_x, y2 + s(16) + big_a, hdl_x, &tel.thread_count.to_string(), PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            surf.draw_text(text, hdl_x, y2 + lbl_a, big_right, "Handles", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
            surf.draw_text(text, hdl_x, y2 + s(16) + big_a, big_right, &tel.handle_count.to_string(), PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);

            let y3 = y + s(92);
            surf.draw_text(text, rx, y3 + lbl_a, big_right, "Up time", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
            surf.draw_text(text, rx, y3 + s(16) + big_a, big_right, &fmt_uptime(tel.uptime_secs), PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);

            // Specs table (with hybrid P/E core summary & P/E clocks when hybrid!)
            let (spec_x, spec_y0) = if stacked_stats { (rx, y3 + s(48)) } else { (rx + s(224), y) };
            let spec_val = spec_x + s(112);
            let cores_str = if tel.cpu_meta.is_hybrid {
                format!(
                    "{} ({} P-cores, {} E-cores)",
                    tel.cpu_meta.cores, tel.cpu_meta.p_cores, tel.cpu_meta.e_cores
                )
            } else {
                tel.cpu_meta.cores.to_string()
            };
            let mut specs: Vec<(&str, String)> = vec![
                ("Base speed:", format!("{:.2} GHz", tel.cpu_meta.base_ghz)),
                ("Sockets:", tel.cpu_meta.sockets.to_string()),
                ("Cores:", cores_str),
                ("Logical processors:", tel.cpu_meta.logical.to_string()),
            ];
            if tel.cpu_meta.is_hybrid && tel.cpu_p_ghz > 0.0 && tel.cpu_e_ghz > 0.0 {
                specs.push((
                    "P / E clocks:",
                    format!("{:.2} / {:.2} GHz", tel.cpu_p_ghz, tel.cpu_e_ghz),
                ));
            }
            specs.push(("Virtualization:", tel.cpu_meta.virtualization.clone()));
            specs.push(("L1 cache:", tel.cpu_meta.l1_cache.clone()));
            specs.push(("L2 cache:", tel.cpu_meta.l2_cache.clone()));
            specs.push(("L3 cache:", tel.cpu_meta.l3_cache.clone()));
            for (i, (k, v)) in specs.iter().enumerate() {
                let sy = spec_y0 + (i as i32) * s(18);
                if sy + s(14) > body_y + body_h { break; }
                surf.draw_text(text, spec_x, sy + lbl_a, spec_val - s(4), k, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                let v_ell = ellipsize(text, v, (rx + rw - spec_val).max(s(40)), 9.0, scale * PT_TO_PX, FontRole::UiRegular);
                surf.draw_text(text, spec_val, sy + lbl_a, rx + rw, &v_ell, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            }
        }
        PerfItem::Memory => {
            let tot_gb = tel.mem_total_kb as f64 / (1024.0 * 1024.0);
            surf.draw_text(text, rx, y + h_a, rx + s(200), "Memory", 18.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            draw_text_right(surf, text, rx + rw, y + s(7) + m_a, rx + s(120), &format!("{tot_gb:.1} GB"), 10.5, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            y += s(34);
            surf.draw_text(text, rx, y + cap_a, rx + s(200), "Memory usage", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
            draw_text_right(surf, text, rx + rw, y + cap_a, rx + s(200), &format!("{tot_gb:.1} GB"), 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
            y += s(16);

            let mut detail_pairs: Vec<(&str, String)> = Vec::with_capacity(5);
            if !tel.dmi_speed.is_empty() {
                detail_pairs.push(("Speed:", tel.dmi_speed.clone()));
            }
            if !tel.dmi_slots.is_empty() {
                detail_pairs.push(("Slots used:", tel.dmi_slots.clone()));
            }
            if !tel.dmi_form.is_empty() {
                detail_pairs.push(("Form factor:", tel.dmi_form.clone()));
            }
            let zram_str = if tel.zram_orig_kb > 0 {
                format!(
                    "{} stored in {}",
                    fmt_bytes(tel.zram_orig_kb as f64 * 1024.0, 1),
                    fmt_bytes(tel.zram_used_kb as f64 * 1024.0, 1)
                )
            } else {
                "Nothing".into()
            };
            detail_pairs.push(("Compressed (zram):", zram_str));
            let swap_str = if tel.swap_total_kb > 0 {
                format!(
                    "{} of {}",
                    fmt_bytes(tel.swap_used_kb as f64 * 1024.0, 1),
                    fmt_bytes(tel.swap_total_kb as f64 * 1024.0, 1)
                )
            } else {
                "None".into()
            };
            detail_pairs.push(("Swap in use:", swap_str));

            let mem_side_by_side = rw >= s(640);
            let bar_h = s(34);
            let stats_h = if mem_side_by_side {
                s(146)
            } else {
                s(144) + (detail_pairs.len() as i32) * s(19) + s(12)
            };
            let overhead = s(34 + 16 + 20 + 18 + 12) + bar_h + stats_h;
            let m_ch = (body_h - overhead - s(12)).max(s(96));

            let data = tel.mem_hist.slice_last(span);
            draw_perf_graph(surf, rx, y, rw, m_ch, &data, span, 100.0, pal.mem, pal.graph_bg, 4, 10, tel.tick_phase, scale, false);
            hits.push(HitRect { x: rx, y, w: rw, h: m_ch, target: HitTarget::PerfGraphArea });
            y += m_ch + s(4);
            surf.draw_text(text, rx, y + cap_a, rx + s(180), &span_label, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
            draw_text_right(surf, text, rx + rw, y + cap_a, rx + rw - s(40), "0", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
            y += s(20);

            surf.draw_text(text, rx, y + cap_a, rx + s(220), "Memory composition", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
            y += s(18);
            surf.fill_rect(rx, y, rw, bar_h, pal.graph_bg);
            let (in_use_kb, mod_kb, standby_kb, free_kb) = tel.mem_composition_kb();
            let comp_tot = (in_use_kb + mod_kb + standby_kb + free_kb).max(1) as f64;
            let inner_w = (rw - 2).max(1) as f64;
            let segs = [
                (in_use_kb as f64, 150u8),
                (mod_kb as f64, 90u8),
                (standby_kb as f64, 40u8),
                (free_kb as f64, 0u8),
            ];
            let mut sx = (rx + 1) as f64;
            for (si, (val, alpha)) in segs.iter().enumerate() {
                let sw = inner_w * (*val / comp_tot);
                let px0 = sx.round() as i32;
                let px1 = (sx + sw).round() as i32;
                let seg_w = (px1 - px0).max(0);
                if *alpha > 0 && seg_w > 0 {
                    surf.blend_rect(px0, y + 1, seg_w, bar_h - 2, pal.mem, *alpha);
                }
                sx += sw;
                if si < 3 && sw > 0.5 {
                    let div_x = sx.round() as i32;
                    if div_x > rx && div_x < rx + rw - 1 {
                        surf.fill_rect(div_x, y + 1, 1, bar_h - 2, pal.mem);
                    }
                }
            }
            surf.stroke_rect(rx, y, rw, bar_h, 1, pal.mem);
            y += bar_h + s(14);

            let in_use_gb = in_use_kb as f64 / (1024.0 * 1024.0);
            let zram_badge = if tel.zram_used_kb >= 1024 * 1024 {
                format!("{:.1} GB", tel.zram_used_kb as f64 / (1024.0 * 1024.0))
            } else {
                format!("{:.0} MB", tel.zram_used_kb as f64 / 1024.0)
            };
            let avail_gb = tel.mem_avail_kb as f64 / (1024.0 * 1024.0);
            let cache_gb = tel.mem_cached_kb as f64 / (1024.0 * 1024.0);
            let comm_gb = tel.mem_committed_kb as f64 / (1024.0 * 1024.0);
            let clim_gb = tel.mem_commit_limit_kb as f64 / (1024.0 * 1024.0);
            let paged_str = if tel.mem_sreclaim_kb >= 1024 * 1024 {
                format!("{:.1} GB", tel.mem_sreclaim_kb as f64 / (1024.0 * 1024.0))
            } else {
                format!("{:.0} MB", tel.mem_sreclaim_kb as f64 / 1024.0)
            };
            let nonpaged_str = if tel.mem_sunreclaim_kb >= 1024 * 1024 {
                format!("{:.1} GB", tel.mem_sunreclaim_kb as f64 / (1024.0 * 1024.0))
            } else {
                format!("{:.0} MB", tel.mem_sunreclaim_kb as f64 / 1024.0)
            };

            let mem_grid = [
                ("In use (Compressed)", format!("{in_use_gb:.1} GB ({zram_badge})")),
                ("Available", format!("{avail_gb:.1} GB")),
                ("Committed", format!("{comm_gb:.1}/{clim_gb:.1} GB")),
                ("Cached", format!("{cache_gb:.1} GB")),
                ("Paged pool", paged_str),
                ("Non-paged pool", nonpaged_str),
            ];
            let col2_dx = if mem_side_by_side { s(172) } else { (rw / 2).clamp(s(170), s(240)) };
            let row_step = s(46);
            for (idx, (k, v)) in mem_grid.iter().enumerate() {
                let cx = rx + ((idx % 2) as i32) * col2_dx;
                let cy = y + ((idx / 2) as i32) * row_step;
                let max_x = if idx % 2 == 0 { rx + col2_dx - s(6) } else if mem_side_by_side { rx + s(320) } else { rx + rw };
                surf.draw_text(text, cx, cy + lbl_a, max_x, k, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                surf.draw_text(text, cx, cy + s(16) + big_a, max_x, v, PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            }

            let (pair_x, pair_y0, pair_val_dx) = if mem_side_by_side {
                (rx + s(330), y, s(126))
            } else {
                (rx, y + row_step * 3 + s(6), col2_dx)
            };
            for (i, (k, v)) in detail_pairs.iter().enumerate() {
                let sy = pair_y0 + (i as i32) * s(19);
                if sy + s(14) > body_y + body_h { break; }
                surf.draw_text(text, pair_x, sy + lbl_a, pair_x + pair_val_dx - s(6), k, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                surf.draw_text(text, pair_x + pair_val_dx, sy + lbl_a, rx + rw, v, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
            }
        }
        PerfItem::Disk(di) => {
            if let Some(d) = tel.disks.get(di) {
                surf.draw_text(text, rx, y + h_a, rx + s(280), &d.label, 18.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                let mdl_ell = ellipsize(text, &d.model, (rw - s(160)).max(s(80)), 10.5, scale * PT_TO_PX, FontRole::UiRegular);
                draw_text_right(surf, text, rx + rw, y + s(7) + m_a, rx + s(150), &mdl_ell, 10.5, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                y += s(34);

                let disk_stacked = rw < s(480);
                let bottom_h = if disk_stacked { s(204) } else { s(108) };
                let chrome_h = s(34 + 16 + 22 + 16 + 22 + 10);
                let total_graph_h = (body_h - chrome_h - bottom_h).max(s(140));
                let active_h = ((total_graph_h * 3) / 5).max(s(80));
                let rate_h = (total_graph_h - active_h).max(s(56));

                // 1. Active time graph
                surf.draw_text(text, rx, y + cap_a, rx + s(200), "Active time", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                draw_text_right(surf, text, rx + rw, y + cap_a, rx + s(200), "100%", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                y += s(16);
                let active_data = d.history.slice_last(span);
                draw_perf_graph(surf, rx, y, rw, active_h, &active_data, span, 100.0, pal.disk, pal.graph_bg, 4, 10, tel.tick_phase, scale, false);
                hits.push(HitRect { x: rx, y, w: rw, h: active_h, target: HitTarget::PerfGraphArea });
                y += active_h + s(4);
                surf.draw_text(text, rx, y + cap_a, rx + s(180), &span_label, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                draw_text_right(surf, text, rx + rw, y + cap_a, rx + rw - s(40), "0", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                y += s(18);

                // 2. Disk transfer rate graph (solid Read + dashed Write, auto-scaled!)
                let peak_bps = d.read_hist.max_last(span).max(d.write_hist.max_last(span));
                let rate_max = if peak_bps < 1.0 {
                    100.0 * 1024.0
                } else {
                    nice_max(peak_bps * 1.05)
                };
                surf.draw_text(text, rx, y + cap_a, rx + s(220), "Disk transfer rate", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                draw_text_right(surf, text, rx + rw, y + cap_a, rx + s(180), &fmt_rate_bytes(rate_max as f64), 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                y += s(16);
                let rd_data = d.read_hist.slice_last(span);
                let wr_data = d.write_hist.slice_last(span);
                draw_perf_graph(surf, rx, y, rw, rate_h, &rd_data, span, rate_max, pal.disk, pal.graph_bg, 4, 6, tel.tick_phase, scale, false);
                draw_perf_series(surf, rx, y, rw, rate_h, &wr_data, span, rate_max, pal.disk, scale, true);
                surf.stroke_rect(rx, y, rw, rate_h, 1, pal.disk);
                hits.push(HitRect { x: rx, y, w: rw, h: rate_h, target: HitTarget::PerfGraphArea });
                y += rate_h + s(4);
                surf.draw_text(text, rx, y + cap_a, rx + s(180), &span_label, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                draw_text_right(surf, text, rx + rw, y + cap_a, rx + rw - s(40), "0", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                y += s(20);

                // Left 2x2 big stats — UNIFORM PT_BIG = 15.0pt on BOTH rows!
                let col_b = rx + s(118);
                let pairs_x = if disk_stacked { rx } else { rx + s(266) };
                let pairs_y0 = if disk_stacked { y + s(96) } else { y };
                surf.draw_text(text, rx, y + lbl_a, col_b - s(4), "Active time", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                surf.draw_text(text, rx, y + s(15) + big_a, col_b - s(4), &format!("{}%", d.active_pct.round() as u32), PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                surf.draw_text(text, col_b, y + lbl_a, if disk_stacked { rx + rw } else { pairs_x - s(6) }, "Average response time", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                surf.draw_text(text, col_b, y + s(15) + big_a, if disk_stacked { rx + rw } else { pairs_x - s(6) }, &format!("{:.1} ms", d.avg_resp_ms), PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);

                let y2 = y + s(48);
                surf.draw_text(text, rx, y2 + lbl_a, col_b - s(4), "Read speed", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                surf.draw_text(text, rx, y2 + s(15) + big_a, col_b - s(4), &fmt_rate_bytes(d.read_bps), PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                surf.draw_text(text, col_b, y2 + lbl_a, if disk_stacked { rx + rw } else { pairs_x - s(6) }, "Write speed", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                surf.draw_text(text, col_b, y2 + s(15) + big_a, if disk_stacked { rx + rw } else { pairs_x - s(6) }, &fmt_rate_bytes(d.write_bps), PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);

                let cap_str = fmt_bytes(d.capacity_bytes as f64, 0);
                for (i, (k, v)) in [
                    ("Capacity:", cap_str),
                    ("Device:", format!("/dev/{}", d.dev)),
                    ("Mounted at:", d.mounted_at.clone()),
                    ("System disk:", if d.is_system { "Yes".into() } else { "No".into() }),
                    ("Type:", d.kind.clone()),
                ]
                .iter()
                .enumerate()
                {
                    let sy = pairs_y0 + (i as i32) * s(19);
                    if sy + s(14) > body_y + body_h { break; }
                    surf.draw_text(text, pairs_x, sy + lbl_a, pairs_x + s(88), k, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                    let v_ell = ellipsize(text, v, (rx + rw - (pairs_x + s(92))).max(s(60)), 9.0, scale * PT_TO_PX, FontRole::UiRegular);
                    surf.draw_text(text, pairs_x + s(92), sy + lbl_a, rx + rw, &v_ell, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                }
            }
        }
        PerfItem::Net(ni) => {
            if let Some(n) = tel.nets.get(ni) {
                surf.draw_text(text, rx, y + h_a, rx + s(240), &n.label, 18.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                draw_text_right(surf, text, rx + rw, y + s(7) + m_a, rx + s(160), &n.iface, 10.5, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                y += s(34);
                let peak = n.rx_hist.max_last(span).max(n.tx_hist.max_last(span)).max(100.0);
                surf.draw_text(text, rx, y + cap_a, rx + s(200), "Throughput", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                draw_text_right(surf, text, rx + rw, y + cap_a, rx + s(200), &format!("{:.0} Kbps", peak), 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                y += s(16);
                let rx_d = n.rx_hist.slice_last(span);
                let tx_d = n.tx_hist.slice_last(span);
                draw_perf_graph(surf, rx, y, rw, chart_h, &rx_d, span, peak, pal.net, pal.graph_bg, 4, 10, tel.tick_phase, scale, false);
                draw_perf_series(surf, rx, y, rw, chart_h, &tx_d, span, peak, pal.net, scale, true);
                surf.stroke_rect(rx, y, rw, chart_h, 1, pal.net);
                hits.push(HitRect { x: rx, y, w: rw, h: chart_h, target: HitTarget::PerfGraphArea });
                y += chart_h + s(4);
                surf.draw_text(text, rx, y + cap_a, rx + s(180), &span_label, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                draw_text_right(surf, text, rx + rw, y + cap_a, rx + rw - s(40), "0", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                y += s(20);
                let col2 = rx + s(238);
                surf.draw_text(text, rx, y + lbl_a, col2, "Send", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                surf.draw_text(text, rx, y + s(16) + big_a, col2, &fmt_net_rate(n.tx_bps, cfg.net_unit), PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                surf.draw_text(text, rx + s(118), y + lbl_a, col2, "Receive", 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                surf.draw_text(text, rx + s(118), y + s(16) + big_a, col2, &fmt_net_rate(n.rx_bps, cfg.net_unit), PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);

                let link_str = if n.link_mbps >= 1000 && n.link_mbps % 1000 == 0 {
                    format!("{} Gbps", n.link_mbps / 1000)
                } else if n.link_mbps > 0 {
                    format!("{} Mbps", n.link_mbps)
                } else {
                    "—".into()
                };
                let mut pairs: Vec<(&str, String)> = vec![
                    ("Adapter:", n.iface.clone()),
                    ("Connection type:", n.conn_type.clone()),
                    ("Link speed:", link_str),
                    ("IPv4 address:", n.ipv4.clone()),
                ];
                if let Some(dbm) = n.signal_dbm {
                    pairs.push(("Signal strength:", format!("{dbm} dBm")));
                }
                for (i, (k, v)) in pairs.iter().enumerate() {
                    let sy = y + (i as i32) * s(19);
                    if sy + s(14) > body_y + body_h { break; }
                    surf.draw_text(text, col2, sy + lbl_a, col2 + s(106), k, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                    surf.draw_text(text, col2 + s(108), sy + lbl_a, rx + rw, v, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                }
            }
        }
        PerfItem::Gpu(gi) => {
            if let Some(gs) = tel.gpus.get(gi) {
                let g = &gs.sample;
                let title = format!("GPU {gi}");
                surf.draw_text(text, rx, y + h_a, rx + s(180), &title, 18.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                let gname_ell = ellipsize(text, &g.name, (rw - s(130)).max(s(80)), 10.5, scale * PT_TO_PX, FontRole::UiRegular);
                draw_text_right(surf, text, rx + rw, y + s(7) + m_a, rx + s(120), &gname_ell, 10.5, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                y += s(30);

                let bottom_stats_h = s(148);
                let avail_g_h = (body_h - s(30 + 18) - bottom_stats_h).max(s(176));
                y = draw_gpu_graphs_area(surf, text, tel, cfg, ui, pal, gi, rx, y, rw, avail_g_h, span, scale, hits);

                // Time span footer under bottom GPU graph
                surf.draw_text(text, rx, y + cap_a, rx + s(120), &span_label, 8.5, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                draw_text_right(surf, text, rx + rw, y + cap_a, rx + rw - s(30), "0", 8.5, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                y += s(18);

                // Bottom GPU telemetry — UNIFORM PT_BIG = 15.0pt across ALL tiles!
                // On an iGPU with no dedicated VRAM, show "Shared GPU memory" (never bogus "0.0/0.0 GB")!
                let util_max = g.util_3d.max(g.util_enc).max(g.util_dec);
                let util_txt = if g.asleep {
                    "Asleep".into()
                } else if g.is_nvml || (g.has & GPU_HAS_ENGINES) != 0 {
                    format!("{}%", util_max.round() as u32)
                } else {
                    "—".into()
                };
                let (mem_lbl, mem_txt) = if !g.is_igpu && (g.vram_total_kb > 0 || (g.has & GPU_HAS_VRAM) != 0) {
                    let v_used = g.vram_used_kb as f64 / (1024.0 * 1024.0);
                    let v_tot = g.vram_total_kb as f64 / (1024.0 * 1024.0);
                    ("Dedicated GPU memory", format!("{v_used:.1}/{v_tot:.1} GB"))
                } else {
                    let sh_used = g.shared_used_kb as f64 / (1024.0 * 1024.0);
                    let sh_tot_kb = if g.shared_total_kb > 0 { g.shared_total_kb } else { tel.mem_total_kb / 2 };
                    let sh_tot = sh_tot_kb as f64 / (1024.0 * 1024.0);
                    if sh_tot_kb > 0 {
                        ("Shared GPU memory", format!("{sh_used:.1}/{sh_tot:.1} GB"))
                    } else {
                        ("Shared GPU memory", "—".into())
                    }
                };
                let temp_txt = if !g.asleep && (g.is_nvml || (g.has & GPU_HAS_TEMP) != 0) && g.temp_c > 0 {
                    format!("{} °C", g.temp_c)
                } else {
                    "—".into()
                };
                let pwr_txt = if !g.asleep && (g.is_nvml || (g.has & GPU_HAS_POWER) != 0) && g.power_w > 0.0 {
                    format!("{:.0} W", g.power_w)
                } else {
                    "—".into()
                };
                let fan_txt = if !g.asleep && (g.is_nvml || (g.has & GPU_HAS_FAN) != 0) && g.fan_pct >= 0 {
                    format!("{}%", g.fan_pct)
                } else {
                    "—".into()
                };
                let clk_txt = if g.asleep {
                    "—".into()
                } else if g.clock_idle {
                    "Idle".into()
                } else if (g.has & GPU_HAS_CLOCK_GFX) != 0 && (g.has & GPU_HAS_CLOCK_MEM) == 0 && !g.is_nvml {
                    format!("{} MHz", g.clock_gfx_mhz)
                } else if g.is_nvml || (g.has & (GPU_HAS_CLOCK_GFX | GPU_HAS_CLOCK_MEM)) != 0 {
                    format!("{} / {} MHz", g.clock_gfx_mhz, g.clock_mem_mhz)
                } else {
                    "—".into()
                };

                let col2 = rx + s(116);
                let col3 = rx + s(280);
                surf.draw_text(text, rx, y + lbl_a, col2 - s(4), "Utilization", 8.5, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                surf.draw_text(text, rx, y + s(14) + big_a, col2 - s(4), &util_txt, PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                surf.draw_text(text, col2, y + lbl_a, col3 - s(4), mem_lbl, 8.5, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                surf.draw_text(text, col2, y + s(14) + big_a, col3 - s(4), &mem_txt, PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);

                let y2 = y + s(44);
                surf.draw_text(text, rx, y2 + lbl_a, col2 - s(4), "GPU Temperature", 8.5, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                surf.draw_text(text, rx, y2 + s(14) + big_a, col2 - s(4), &temp_txt, PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                surf.draw_text(text, col2, y2 + lbl_a, col3 - s(4), "Power draw", 8.5, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                surf.draw_text(text, col2, y2 + s(14) + big_a, col3 - s(4), &pwr_txt, PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);

                let y3 = y + s(88);
                if y3 + s(32) <= body_y + body_h {
                    surf.draw_text(text, rx, y3 + lbl_a, col2 - s(4), "Fan speed", 8.5, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                    surf.draw_text(text, rx, y3 + s(14) + big_a, col2 - s(4), &fan_txt, PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                    surf.draw_text(text, col2, y3 + lbl_a, col3 - s(4), "Clock speeds", 8.5, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                    surf.draw_text(text, col2, y3 + s(14) + big_a, col3 - s(4), &clk_txt, PT_BIG, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                }

                if col3 + s(140) <= rx + rw {
                    let shared_pair = if g.is_nvml {
                        "Not used by the Linux driver".to_string()
                    } else if (g.has & GPU_HAS_SHARED) != 0 {
                        let sh_used = g.shared_used_kb as f64 / (1024.0 * 1024.0);
                        let sh_tot_kb = if g.shared_total_kb > 0 { g.shared_total_kb } else { tel.mem_total_kb / 2 };
                        if sh_tot_kb > 0 {
                            format!("{sh_used:.1}/{:.1} GB", sh_tot_kb as f64 / (1024.0 * 1024.0))
                        } else {
                            format!("{sh_used:.1} GB")
                        }
                    } else {
                        "—".to_string()
                    };
                    let pcie_pair = if (g.is_nvml || (g.has & GPU_HAS_PCIE) != 0) && g.pcie_gen > 0 {
                        format!("Gen {} x{}", g.pcie_gen, g.pcie_width)
                    } else {
                        "—".into()
                    };
                    let plim_pair = if (g.is_nvml || (g.has & GPU_HAS_POWER_LIMIT) != 0) && g.power_limit_w > 0.0 {
                        format!("{:.0} W", g.power_limit_w)
                    } else {
                        "—".into()
                    };
                    for (i, (k, v)) in [
                        ("Driver version:", if g.driver.is_empty() { "System DRM".into() } else { g.driver.clone() }),
                        ("Shared GPU memory:", shared_pair),
                        ("PCIe link:", pcie_pair),
                        ("Power limit:", plim_pair),
                    ]
                    .iter()
                    .enumerate()
                    {
                        let sy = y + (i as i32) * s(19);
                        if sy + s(14) > body_y + body_h { break; }
                        surf.draw_text(text, col3, sy + lbl_a, col3 + s(118), k, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
                        let v_ell = ellipsize(text, v, (rx + rw - (col3 + s(122))).max(s(40)), 8.8, scale * PT_TO_PX, FontRole::UiRegular);
                        surf.draw_text(text, col3 + s(122), sy + lbl_a, rx + rw, &v_ell, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                    }
                }
            }
        }
    }
}

fn build_details_rows<'a>(tel: &'a Telemetry, ui: &UiState) -> Vec<&'a ProcEntry> {
    let q = ui.search_text.trim().to_ascii_lowercase();
    let mut rows: Vec<&ProcEntry> = tel
        .procs
        .iter()
        .filter(|p| {
            if !ui.show_kernel_threads && crate::telemetry::is_kernel_thread(p) {
                return false;
            }
            q.is_empty()
                || p.name.to_ascii_lowercase().contains(&q)
                || p.pid.to_string().contains(&q)
                || p.cmdline.to_ascii_lowercase().contains(&q)
        })
        .collect();
    rows.sort_by(|a, b| {
        let ord = match ui.sort_col {
            SortCol::Pid => a.pid.cmp(&b.pid),
            SortCol::Cpu => cmp_shown(a.cpu_pct as f64, b.cpu_pct as f64, CPU_QUANTUM),
            SortCol::Memory => cmp_shown(a.mem_kb as f64, b.mem_kb as f64, MEM_KB_QUANTUM),
            SortCol::User => a.user.cmp(&b.user),
            _ => a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()),
        };
        // Equal shown values keep a fixed order (name, then PID) so rows do
        // not swap places on every refresh tick.
        directed(ord, ui.sort_asc)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
            .then(a.pid.cmp(&b.pid))
    });
    rows
}

#[allow(clippy::too_many_arguments)]
fn render_details(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    tel: &Telemetry,
    ui: &mut UiState,
    pal: &TmPalette,
    body_y: i32,
    body_h: i32,
    scale: f32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pw = surf.width() as i32;
    let sb_w = s(17);
    let tw = (pw - sb_w).max(s(320));
    let hdr_h = s(26);

    let layout = compute_table_layout(ui, TableKind::Details, tw, scale);
    let x_name = layout.xs[0];
    let c_name = layout.ws[0];
    let x_pid = layout.xs[1];
    let c_pid = layout.ws[1];
    let x_stat = layout.xs[2];
    let c_stat = layout.ws[2];
    let x_user = layout.xs[3];
    let c_user = layout.ws[3];
    let x_cpu = layout.xs[4];
    let c_cpu = layout.ws[4];
    let x_mem = layout.xs[5];
    let c_mem = layout.ws[5];
    let x_thr = layout.xs[6];
    let c_thr = layout.ws[6];
    let x_pri = layout.xs[7];
    let c_pri = layout.ws[7];
    let x_cmd = layout.xs[8];
    let c_cmd = layout.ws[8];

    surf.fill_rect(0, body_y, pw, hdr_h, pal.bg);
    surf.fill_rect(0, body_y + hdr_h - 1, pw, 1, pal.line);
    let (la, _, llh) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);
    for (col_idx, (cx, cw, lbl, ralign, sc)) in [
        (x_name, c_name, "Name", false, Some(SortCol::Name)),
        (x_pid, c_pid, "PID", true, Some(SortCol::Pid)),
        (x_stat, c_stat, "Status", false, Some(SortCol::Status)),
        (x_user, c_user, "User name", false, Some(SortCol::User)),
        (x_cpu, c_cpu, "CPU", true, Some(SortCol::Cpu)),
        (x_mem, c_mem, "Memory (private)", true, Some(SortCol::Memory)),
        (x_thr, c_thr, "Threads", true, None),
        (x_pri, c_pri, "Priority", false, None),
        (x_cmd, c_cmd, "Command line", false, None),
    ]
    .into_iter()
    .enumerate()
    {
        if cw == 0 {
            continue;
        }
        if let Some((vx, vw)) = clip_rect_x(cx, cw, 0, tw) {
            let hov = ui.hover_col_divider.is_none()
                && ui.active_col_drag.is_none()
                && pt_in(ui.hover_xy.0, ui.hover_xy.1, vx, body_y, vw, hdr_h);
            if hov {
                let hw = if cx + cw <= tw { (vw - 1).max(0) } else { vw };
                surf.fill_rect(vx, body_y, hw, hdr_h - 1, pal.hover_soft);
            }
            if ralign {
                draw_cell_text_right(
                    surf,
                    text,
                    cx + cw - s(6),
                    body_y + (hdr_h - llh) / 2 + la,
                    cx + s(2),
                    cx + cw - s(2),
                    tw,
                    lbl,
                    9.0,
                    scale * PT_TO_PX,
                    FontRole::UiRegular,
                    pal.dim,
                );
            } else {
                draw_cell_text_left(
                    surf,
                    text,
                    cx + s(6),
                    body_y + (hdr_h - llh) / 2 + la,
                    cx + cw - s(4),
                    tw,
                    lbl,
                    9.0,
                    scale * PT_TO_PX,
                    FontRole::UiRegular,
                    pal.dim,
                );
            }
            if let Some(col) = sc {
                hits.push(HitRect {
                    x: vx,
                    y: body_y,
                    w: vw,
                    h: hdr_h,
                    target: HitTarget::SortCol(col),
                });
            } else {
                hits.push(HitRect {
                    x: vx,
                    y: body_y,
                    w: vw,
                    h: hdr_h,
                    target: HitTarget::ColHeader {
                        tab: TableKind::Details,
                        col: col_idx,
                    },
                });
            }
        }
        draw_col_divider_line(surf, ui, pal, TableKind::Details, col_idx, cx + cw, body_y, hdr_h, tw);
    }
    push_col_divider_hits(TableKind::Details, &layout, body_y, hdr_h, tw, scale, hits);

    let rows = build_details_rows(tel, ui);

    let hsb_h = if layout.has_hscroll { s(17) } else { 0 };
    let list_y = body_y + hdr_h;
    let list_h = (body_h - hdr_h - hsb_h).max(1);
    let row_h = s(22);
    let vis_rows = (list_h / row_h).max(1) as usize;
    ui.last_total_rows = rows.len();
    ui.last_vis_rows = vis_rows;
    ui.scroll_track_y = list_y;
    ui.scroll_track_h = list_h;
    ui.hscroll_track_x = 0;
    ui.hscroll_track_w = tw;
    ui.scroll_row = ui.scroll_row.min(rows.len().saturating_sub(vis_rows));
    let name_col_r = (x_name + c_name).min(tw);

    for (slot, p) in rows.iter().skip(ui.scroll_row).take(vis_rows + 1).enumerate() {
        let ry = list_y + (slot as i32) * row_h;
        if ry >= list_y + list_h {
            break;
        }
        let rh = row_h.min(list_y + list_h - ry);
        let sel = ui.selected_pid == Some(p.pid);
        let hov = pt_in(ui.hover_xy.0, ui.hover_xy.1, 0, ry, tw, rh);
        if sel {
            surf.fill_rect(0, ry, tw, rh, pal.sel_active);
        } else if hov {
            surf.fill_rect(0, ry, tw, rh, pal.hover);
        }
        let ic_x = x_name + s(6);
        let ic_sz = s(16);
        if ic_x + ic_sz > 0 && ic_x + ic_sz <= name_col_r {
            draw_item_icon(surf, icons, &p.icon_key, &p.name, ic_x, ry + (row_h - ic_sz) / 2, ic_sz, pal);
        }
        let by = ry + (row_h - llh) / 2 + la;
        if c_name > 0 {
            draw_cell_text_left(surf, text, x_name + s(26), by, x_name + c_name - s(4), tw, crate::telemetry::full_process_name(&p.name, &p.cmdline), 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        }
        if c_pid > 0 {
            draw_cell_text_right(surf, text, x_pid + c_pid - s(6), by, x_pid + s(2), x_pid + c_pid - s(2), tw, &p.pid.to_string(), 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        }
        if c_stat > 0 {
            draw_cell_text_left(surf, text, x_stat + s(6), by, x_stat + c_stat - s(4), tw, &p.status, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        }
        if c_user > 0 {
            draw_cell_text_left(surf, text, x_user + s(6), by, x_user + c_user - s(4), tw, &p.user, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        }
        if c_cpu > 0 {
            draw_cell_text_right(surf, text, x_cpu + c_cpu - s(6), by, x_cpu + s(2), x_cpu + c_cpu - s(2), tw, &format!("{:.1}", p.cpu_pct), 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        }
        if c_mem > 0 {
            draw_cell_text_right(surf, text, x_mem + c_mem - s(6), by, x_mem + s(2), x_mem + c_mem - s(2), tw, &format!("{} K", p.mem_kb), 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        }
        if c_thr > 0 {
            draw_cell_text_right(surf, text, x_thr + c_thr - s(6), by, x_thr + s(2), x_thr + c_thr - s(2), tw, &p.threads.to_string(), 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        }
        if c_pri > 0 {
            draw_cell_text_left(surf, text, x_pri + s(6), by, x_pri + c_pri - s(4), tw, &p.priority, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        }
        if c_cmd > 0 {
            draw_cell_text_left(surf, text, x_cmd + s(6), by, x_cmd + c_cmd - s(4), tw, &p.cmdline, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.dim);
        }
        hits.push(HitRect { x: 0, y: ry, w: tw, h: rh, target: HitTarget::DetailRow { pid: p.pid } });
    }
    draw_scrollbar(surf, tw, list_y, sb_w, list_h, ui.scroll_row, rows.len(), vis_rows, pal, ui.hover_xy, hits);
    if layout.has_hscroll {
        draw_hscrollbar(surf, 0, list_y + list_h, tw, hsb_h, ui.h_scroll, layout.total_w_log, layout.view_w_log, pal, ui.hover_xy, hits);
        surf.fill_rect(tw, list_y + list_h, sb_w, hsb_h, pal.scroll_bg);
    }
}

fn build_services_rows<'a>(tel: &'a Telemetry, ui: &UiState) -> Vec<(usize, &'a crate::telemetry::ServiceItem)> {
    let q = ui.search_text.trim().to_ascii_lowercase();
    tel.services
        .iter()
        .enumerate()
        .filter(|(_, sv)| {
            q.is_empty()
                || sv.name.to_ascii_lowercase().contains(&q)
                || sv.description.to_ascii_lowercase().contains(&q)
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn render_services(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    tel: &Telemetry,
    ui: &mut UiState,
    pal: &TmPalette,
    body_y: i32,
    body_h: i32,
    scale: f32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pw = surf.width() as i32;
    let sb_w = s(17);
    let tw = (pw - sb_w).max(s(320));
    let hdr_h = s(26);

    let layout = compute_table_layout(ui, TableKind::Services, tw, scale);
    let x_name = layout.xs[0];
    let c_name = layout.ws[0];
    let x_pid = layout.xs[1];
    let c_pid = layout.ws[1];
    let x_desc = layout.xs[2];
    let c_desc = layout.ws[2];
    let x_stat = layout.xs[3];
    let c_stat = layout.ws[3];
    let x_grp = layout.xs[4];
    let c_grp = layout.ws[4];
    let x_stype = layout.xs[5];
    let c_stype = layout.ws[5];

    surf.fill_rect(0, body_y, pw, hdr_h, pal.bg);
    surf.fill_rect(0, body_y + hdr_h - 1, pw, 1, pal.line);
    let (la, _, llh) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);
    for (col_idx, (cx, cw, lbl)) in [
        (x_name, c_name, "Name"),
        (x_pid, c_pid, "PID"),
        (x_desc, c_desc, "Description"),
        (x_stat, c_stat, "Status"),
        (x_grp, c_grp, "Group"),
        (x_stype, c_stype, "Startup type"),
    ]
    .into_iter()
    .enumerate()
    {
        if cw == 0 {
            continue;
        }
        if let Some((vx, vw)) = clip_rect_x(cx, cw, 0, tw) {
            let hov = ui.hover_col_divider.is_none()
                && ui.active_col_drag.is_none()
                && pt_in(ui.hover_xy.0, ui.hover_xy.1, vx, body_y, vw, hdr_h);
            if hov {
                let hw = if cx + cw <= tw { (vw - 1).max(0) } else { vw };
                surf.fill_rect(vx, body_y, hw, hdr_h - 1, pal.hover_soft);
            }
            draw_cell_text_left(surf, text, cx + s(6), body_y + (hdr_h - llh) / 2 + la, cx + cw - s(4), tw, lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.dim);
            hits.push(HitRect {
                x: vx,
                y: body_y,
                w: vw,
                h: hdr_h,
                target: HitTarget::ColHeader {
                    tab: TableKind::Services,
                    col: col_idx,
                },
            });
        }
        draw_col_divider_line(surf, ui, pal, TableKind::Services, col_idx, cx + cw, body_y, hdr_h, tw);
    }
    push_col_divider_hits(TableKind::Services, &layout, body_y, hdr_h, tw, scale, hits);

    let rows = build_services_rows(tel, ui);

    let hsb_h = if layout.has_hscroll { s(17) } else { 0 };
    let list_y = body_y + hdr_h;
    let list_h = (body_h - hdr_h - hsb_h).max(1);
    let row_h = s(22);
    let vis_rows = (list_h / row_h).max(1) as usize;
    ui.last_total_rows = rows.len();
    ui.last_vis_rows = vis_rows;
    ui.scroll_track_y = list_y;
    ui.scroll_track_h = list_h;
    ui.hscroll_track_x = 0;
    ui.hscroll_track_w = tw;
    ui.scroll_row = ui.scroll_row.min(rows.len().saturating_sub(vis_rows));
    let name_col_r = (x_name + c_name).min(tw);

    for (slot, (orig_i, sv)) in rows.iter().skip(ui.scroll_row).take(vis_rows + 1).enumerate() {
        let ry = list_y + (slot as i32) * row_h;
        if ry >= list_y + list_h {
            break;
        }
        let rh = row_h.min(list_y + list_h - ry);
        let sel = ui.selected_service == Some(*orig_i);
        let hov = pt_in(ui.hover_xy.0, ui.hover_xy.1, 0, ry, tw, rh);
        if sel {
            surf.fill_rect(0, ry, tw, rh, pal.sel_active);
        } else if hov {
            surf.fill_rect(0, ry, tw, rh, pal.hover);
        }
        let running = sv.status == "Running";
        let gcol = if running { pal.dim } else { pal.grey };
        let ic_x = x_name + s(6);
        let ic_sz = s(14);
        if ic_x + ic_sz > 0 && ic_x + ic_sz <= name_col_r {
            draw_gear_icon(surf, ic_x, ry + (row_h - ic_sz) / 2, ic_sz, gcol);
        }
        let tcol = if running { pal.text } else { pal.grey };
        let by = ry + (row_h - llh) / 2 + la;
        draw_cell_text_left(surf, text, x_name + s(26), by, x_pid - s(4), tw, &sv.name, 9.0, scale * PT_TO_PX, FontRole::UiRegular, tcol);
        if let Some(pid) = sv.pid {
            draw_cell_text_left(surf, text, x_pid + s(6), by, x_desc - s(4), tw, &pid.to_string(), 9.0, scale * PT_TO_PX, FontRole::UiRegular, tcol);
        }
        draw_cell_text_left(surf, text, x_desc + s(6), by, x_stat - s(4), tw, &sv.description, 9.0, scale * PT_TO_PX, FontRole::UiRegular, tcol);
        draw_cell_text_left(surf, text, x_stat + s(6), by, x_grp - s(4), tw, &sv.status, 9.0, scale * PT_TO_PX, FontRole::UiRegular, tcol);
        draw_cell_text_left(surf, text, x_grp + s(6), by, x_stype - s(4), tw, &sv.group, 9.0, scale * PT_TO_PX, FontRole::UiRegular, tcol);
        draw_cell_text_left(surf, text, x_stype + s(6), by, x_stype + c_stype - s(4), tw, &sv.startup_type, 9.0, scale * PT_TO_PX, FontRole::UiRegular, tcol);
        hits.push(HitRect { x: 0, y: ry, w: tw, h: rh, target: HitTarget::ServiceRow(*orig_i) });
    }
    draw_scrollbar(surf, tw, list_y, sb_w, list_h, ui.scroll_row, rows.len(), vis_rows, pal, ui.hover_xy, hits);
    if layout.has_hscroll {
        draw_hscrollbar(surf, 0, list_y + list_h, tw, hsb_h, ui.h_scroll, layout.total_w_log, layout.view_w_log, pal, ui.hover_xy, hits);
        surf.fill_rect(tw, list_y + list_h, sb_w, hsb_h, pal.scroll_bg);
    }
}

fn build_startup_rows<'a>(tel: &'a Telemetry, ui: &UiState) -> Vec<(usize, &'a crate::telemetry::StartupItem)> {
    let q = ui.search_text.trim().to_ascii_lowercase();
    tel.startup
        .iter()
        .enumerate()
        .filter(|(_, it)| q.is_empty() || it.name.to_ascii_lowercase().contains(&q))
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn render_startup(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    tel: &Telemetry,
    ui: &mut UiState,
    pal: &TmPalette,
    body_y: i32,
    body_h: i32,
    scale: f32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pw = surf.width() as i32;
    let sb_w = s(17);
    let tw = (pw - sb_w).max(s(320));
    let hdr_h = s(26);

    let layout = compute_table_layout(ui, TableKind::Startup, tw, scale);
    let x_name = layout.xs[0];
    let c_name = layout.ws[0];
    let x_pub = layout.xs[1];
    let c_pub = layout.ws[1];
    let x_stat = layout.xs[2];
    let c_stat = layout.ws[2];
    let x_imp = layout.xs[3];
    let c_imp = layout.ws[3];

    surf.fill_rect(0, body_y, pw, hdr_h, pal.bg);
    surf.fill_rect(0, body_y + hdr_h - 1, pw, 1, pal.line);
    let (la, _, llh) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);
    for (col_idx, (cx, cw, lbl)) in [
        (x_name, c_name, "Name"),
        (x_pub, c_pub, "Publisher"),
        (x_stat, c_stat, "Status"),
        (x_imp, c_imp, "Startup impact"),
    ]
    .into_iter()
    .enumerate()
    {
        if cw == 0 {
            continue;
        }
        if let Some((vx, vw)) = clip_rect_x(cx, cw, 0, tw) {
            let hov = ui.hover_col_divider.is_none()
                && ui.active_col_drag.is_none()
                && pt_in(ui.hover_xy.0, ui.hover_xy.1, vx, body_y, vw, hdr_h);
            if hov {
                let hw = if cx + cw <= tw { (vw - 1).max(0) } else { vw };
                surf.fill_rect(vx, body_y, hw, hdr_h - 1, pal.hover_soft);
            }
            draw_cell_text_left(surf, text, cx + s(8), body_y + (hdr_h - llh) / 2 + la, cx + cw - s(4), tw, lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.dim);
            hits.push(HitRect {
                x: vx,
                y: body_y,
                w: vw,
                h: hdr_h,
                target: HitTarget::ColHeader {
                    tab: TableKind::Startup,
                    col: col_idx,
                },
            });
        }
        draw_col_divider_line(surf, ui, pal, TableKind::Startup, col_idx, cx + cw, body_y, hdr_h, tw);
    }
    push_col_divider_hits(TableKind::Startup, &layout, body_y, hdr_h, tw, scale, hits);

    let rows = build_startup_rows(tel, ui);
    let hsb_h = if layout.has_hscroll { s(17) } else { 0 };
    let list_y = body_y + hdr_h;
    let list_h = (body_h - hdr_h - hsb_h).max(1);
    let row_h = s(24);
    let vis_rows = (list_h / row_h).max(1) as usize;
    ui.last_total_rows = rows.len();
    ui.last_vis_rows = vis_rows;
    ui.scroll_track_y = list_y;
    ui.scroll_track_h = list_h;
    ui.hscroll_track_x = 0;
    ui.hscroll_track_w = tw;
    ui.scroll_row = ui.scroll_row.min(rows.len().saturating_sub(vis_rows));
    let name_col_r = (x_name + c_name).min(tw);

    for (slot, (orig_i, it)) in rows.iter().skip(ui.scroll_row).take(vis_rows + 1).enumerate() {
        let ry = list_y + (slot as i32) * row_h;
        if ry >= list_y + list_h {
            break;
        }
        let rh = row_h.min(list_y + list_h - ry);
        let sel = ui.selected_startup == Some(*orig_i);
        let hov = pt_in(ui.hover_xy.0, ui.hover_xy.1, 0, ry, tw, rh);
        if sel {
            surf.fill_rect(0, ry, tw, rh, pal.sel_active);
        } else if hov {
            surf.fill_rect(0, ry, tw, rh, pal.hover);
        }
        let by = ry + (row_h - llh) / 2 + la;
        let col = if it.enabled { pal.text } else { pal.grey };
        let ic_x = x_name + s(8);
        let ic_sz = s(16);
        if ic_x + ic_sz > 0 && ic_x + ic_sz <= name_col_r {
            draw_item_icon(surf, icons, &it.icon_key, &it.name, ic_x, ry + (row_h - ic_sz) / 2, ic_sz, pal);
        }
        draw_cell_text_left(surf, text, x_name + s(30), by, x_pub - s(6), tw, &it.name, 9.0, scale * PT_TO_PX, FontRole::UiRegular, col);
        draw_cell_text_left(surf, text, x_pub + s(8), by, x_stat - s(6), tw, &it.publisher, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.dim);
        draw_cell_text_left(surf, text, x_stat + s(8), by, x_imp - s(6), tw, if it.enabled { "Enabled" } else { "Disabled" }, 9.0, scale * PT_TO_PX, FontRole::UiRegular, col);
        draw_cell_text_left(surf, text, x_imp + s(8), by, x_imp + c_imp - s(6), tw, &it.impact, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.dim);
        hits.push(HitRect { x: 0, y: ry, w: tw, h: rh, target: HitTarget::StartupRow(*orig_i) });
    }
    draw_scrollbar(surf, tw, list_y, sb_w, list_h, ui.scroll_row, rows.len(), vis_rows, pal, ui.hover_xy, hits);
    if layout.has_hscroll {
        draw_hscrollbar(surf, 0, list_y + list_h, tw, hsb_h, ui.h_scroll, layout.total_w_log, layout.view_w_log, pal, ui.hover_xy, hits);
        surf.fill_rect(tw, list_y + list_h, sb_w, hsb_h, pal.scroll_bg);
    }
}

fn build_app_history_rows<'a>(tel: &'a Telemetry, ui: &UiState) -> Vec<(&'a String, &'a crate::telemetry::AppHistEntry)> {
    let mut rows: Vec<(&String, &crate::telemetry::AppHistEntry)> = tel.app_history.iter().collect();
    rows.sort_by(|(_, a), (_, b)| {
        let ord = match ui.app_hist_sort {
            0 => a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()),
            2 => a
                .net_bytes
                .partial_cmp(&b.net_bytes)
                .unwrap_or(std::cmp::Ordering::Equal),
            3 => a
                .gpu_secs
                .partial_cmp(&b.gpu_secs)
                .unwrap_or(std::cmp::Ordering::Equal),
            4 => a.last_seen.cmp(&b.last_seen),
            _ => a
                .cpu_secs
                .partial_cmp(&b.cpu_secs)
                .unwrap_or(std::cmp::Ordering::Equal),
        };
        directed(ord, ui.app_hist_asc).then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    rows
}

#[allow(clippy::too_many_arguments)]
fn render_app_history(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    tel: &Telemetry,
    ui: &mut UiState,
    pal: &TmPalette,
    body_y: i32,
    body_h: i32,
    scale: f32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pw = surf.width() as i32;
    let sb_w = s(17);
    let tw = (pw - sb_w).max(s(320));
    let top_h = s(46);
    let (la, _, llh) = text.line_metrics(9.0, scale * PT_TO_PX, FontRole::UiRegular);
    let since_txt = if tel.app_history_since.is_empty() {
        "Resource usage since Task Manager started for the current user account and the system.".to_string()
    } else {
        format!("Resource usage since {} for the current user account and the system.", tel.app_history_since)
    };
    surf.draw_text(text, s(12), body_y + s(8) + la, pw - s(12), &since_txt, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
    let clr_lbl = "Delete usage history";
    let clr_w = text.measure_width(clr_lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular) + s(8);
    surf.draw_text(text, s(12), body_y + s(27) + la, s(12) + clr_w, clr_lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.link);
    hits.push(HitRect { x: s(10), y: body_y + s(24), w: clr_w, h: s(20), target: HitTarget::ClearAppHistory });

    let hy = body_y + top_h;
    let hdr_h = s(26);
    surf.fill_rect(0, hy, pw, hdr_h, pal.bg);
    surf.fill_rect(0, hy + hdr_h - 1, pw, 1, pal.line);

    let layout = compute_table_layout(ui, TableKind::AppHistory, tw, scale);
    let x_name = layout.xs[0];
    let c_name = layout.ws[0];
    let x_cpu = layout.xs[1];
    let c_cpu = layout.ws[1];
    let x_net = layout.xs[2];
    let c_net = layout.ws[2];
    let x_gpu = layout.xs[3];
    let c_gpu = layout.ws[3];
    let x_last = layout.xs[4];
    let c_last = layout.ws[4];

    for (col_idx, cx, cw, lbl) in [
        (0usize, x_name, c_name, "Name"),
        (1usize, x_cpu, c_cpu, "CPU time"),
        (2usize, x_net, c_net, "Network"),
        (3usize, x_gpu, c_gpu, "GPU time"),
        (4usize, x_last, c_last, "Last used"),
    ] {
        if let Some((vx, vw)) = clip_rect_x(cx, cw, 0, tw) {
            let hov = ui.hover_col_divider.is_none()
                && ui.active_col_drag.is_none()
                && pt_in(ui.hover_xy.0, ui.hover_xy.1, vx, hy, vw, hdr_h);
            if hov {
                let hw = if cx + cw <= tw { (vw - 1).max(0) } else { vw };
                surf.fill_rect(vx, hy, hw, hdr_h - 1, pal.hover_soft);
            }
            if ui.app_hist_sort == col_idx {
                let chev_x = cx + cw - s(14);
                if chev_x > cx + s(4) && chev_x > s(4) && chev_x < tw - s(4) {
                    draw_chevron(surf, chev_x, hy + s(8), s(6), if ui.app_hist_asc { 2 } else { 1 }, pal.grey);
                }
            }
            draw_cell_text_left(surf, text, cx + s(8), hy + (hdr_h - llh) / 2 + la, cx + cw - s(4), tw, lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.dim);
            hits.push(HitRect { x: vx, y: hy, w: vw, h: hdr_h, target: HitTarget::AppHistSort(col_idx) });
        }
        draw_col_divider_line(surf, ui, pal, TableKind::AppHistory, col_idx, cx + cw, hy, hdr_h, tw);
    }
    push_col_divider_hits(TableKind::AppHistory, &layout, hy, hdr_h, tw, scale, hits);

    let rows = build_app_history_rows(tel, ui);

    let hsb_h = if layout.has_hscroll { s(17) } else { 0 };
    let list_y = hy + hdr_h;
    let list_h = (body_h - top_h - hdr_h - hsb_h).max(1);
    let row_h = s(22);
    let vis_rows = (list_h / row_h).max(1) as usize;
    ui.last_total_rows = rows.len();
    ui.last_vis_rows = vis_rows;
    ui.scroll_track_y = list_y;
    ui.scroll_track_h = list_h;
    ui.hscroll_track_x = 0;
    ui.hscroll_track_w = tw;
    ui.scroll_row = ui.scroll_row.min(rows.len().saturating_sub(vis_rows));
    let name_col_r = (x_name + c_name).min(tw);

    for (slot, (k, r)) in rows.iter().skip(ui.scroll_row).take(vis_rows + 1).enumerate() {
        let ry = list_y + (slot as i32) * row_h;
        if ry >= list_y + list_h {
            break;
        }
        let rh = row_h.min(list_y + list_h - ry);
        let sel = ui.selected_app_hist.as_deref() == Some(k.as_str());
        let hov = pt_in(ui.hover_xy.0, ui.hover_xy.1, 0, ry, tw, rh);
        if sel {
            surf.fill_rect(0, ry, tw, rh, pal.sel_active);
        } else if hov {
            surf.fill_rect(0, ry, tw, rh, pal.hover);
        }
        let ic_x = x_name + s(8);
        let ic_sz = s(16);
        if ic_x + ic_sz > 0 && ic_x + ic_sz <= name_col_r {
            draw_item_icon(surf, icons, &r.icon, &r.name, ic_x, ry + (row_h - ic_sz) / 2, ic_sz, pal);
        }
        let by = ry + (row_h - llh) / 2 + la;
        draw_cell_text_left(surf, text, x_name + s(30), by, x_cpu - s(8), tw, &r.name, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        draw_cell_text_right(surf, text, x_net - s(8), by, x_cpu + s(4), x_net - s(2), tw, &fmt_hms(r.cpu_secs), 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        draw_cell_text_right(surf, text, x_gpu - s(8), by, x_net + s(4), x_gpu - s(2), tw, &fmt_total_bytes(r.net_bytes), 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        draw_cell_text_right(surf, text, x_last - s(8), by, x_gpu + s(4), x_last - s(2), tw, &fmt_hms(r.gpu_secs), 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        if r.last_seen > 0 {
            draw_cell_text_right(surf, text, x_last + c_last - s(8), by, x_last + s(4), x_last + c_last - s(2), tw, &fmt_epoch_local(r.last_seen), 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
        }
        hits.push(HitRect {
            x: 0,
            y: ry,
            w: tw,
            h: rh,
            target: HitTarget::AppHistRow { key: (*k).clone(), name: r.name.clone() },
        });
    }
    draw_scrollbar(surf, tw, list_y, sb_w, list_h, ui.scroll_row, rows.len(), vis_rows, pal, ui.hover_xy, hits);
    if layout.has_hscroll {
        draw_hscrollbar(surf, 0, list_y + list_h, tw, hsb_h, ui.h_scroll, layout.total_w_log, layout.view_w_log, pal, ui.hover_xy, hits);
        surf.fill_rect(tw, list_y + list_h, sb_w, hsb_h, pal.scroll_bg);
    }
}

enum FlatUserRow<'a> {
    User(&'a crate::telemetry::UserRow),
    Group { uid: u32, g: &'a ProcGroup },
    Proc { proc: &'a ProcEntry },
}

fn build_users_flat<'a>(tel: &'a Telemetry, ui: &UiState) -> Vec<FlatUserRow<'a>> {
    let cmp_group = |a: &&ProcGroup, b: &&ProcGroup| -> std::cmp::Ordering {
        directed(cmp_group_metric(a, b, ui.sort_col), ui.sort_asc).then_with(|| cmp_group_name(a, b))
    };

    let mut flat: Vec<FlatUserRow> = Vec::new();
    for u in &tel.users {
        flat.push(FlatUserRow::User(u));
        if ui.expanded_users.contains(&u.uid) {
            let mut groups: Vec<&ProcGroup> = u.groups.iter().collect();
            groups.sort_by(cmp_group);
            for g in groups {
                flat.push(FlatUserRow::Group { uid: u.uid, g });
                if g.children.len() > 1 && ui.expanded_user_groups.contains(&g.key) {
                    for c in &g.children {
                        flat.push(FlatUserRow::Proc { proc: c });
                    }
                }
            }
        }
    }
    flat
}

#[allow(clippy::too_many_arguments)]
fn render_users(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    tel: &Telemetry,
    cfg: &TaskMgrConfig,
    ui: &mut UiState,
    pal: &TmPalette,
    body_y: i32,
    body_h: i32,
    scale: f32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pw = surf.width() as i32;
    let sb_w = s(17);
    let tw = (pw - sb_w).max(s(320));
    let hdr_h = s(48);

    // Auto-expand logged-in users on first fill (matching C++ `view->expandToDepth(0)`)!
    if !ui.users_auto_expanded && !tel.users.is_empty() {
        for u in &tel.users {
            ui.expanded_users.insert(u.uid);
        }
        ui.users_auto_expanded = true;
    }

    let layout = compute_table_layout(ui, TableKind::Users, tw, scale);
    let x_user = layout.xs[0];
    let c_user = layout.ws[0];
    let x_status = layout.xs[1];
    let c_status = layout.ws[1];
    let x_cpu = layout.xs[2];
    let c_cpu = layout.ws[2];
    let x_mem = layout.xs[3];
    let c_mem = layout.ws[3];
    let x_disk = layout.xs[4];
    let c_disk = layout.ws[4];
    let x_net = layout.xs[5];
    let c_net = layout.ws[5];

    surf.fill_rect(0, body_y, pw, hdr_h, pal.bg);
    surf.fill_rect(0, body_y + hdr_h - 1, pw, 1, pal.line);

    let (tot_a, _, _) = text.line_metrics(12.0, scale * PT_TO_PX, FontRole::UiRegular);
    let (lbl_a, _, _) = text.line_metrics(8.8, scale * PT_TO_PX, FontRole::UiRegular);
    let (ra, _, rlh) = text.line_metrics(9.2, scale * PT_TO_PX, FontRole::UiRegular);

    let cols: [(i32, i32, &str, Option<String>, SortCol); 6] = [
        (x_user, c_user, "User", None, SortCol::Name),
        (x_status, c_status, "Status", None, SortCol::Status),
        (x_cpu, c_cpu, "CPU", Some(format!("{}%", tel.cpu_pct.round() as u32)), SortCol::Cpu),
        (x_mem, c_mem, "Memory", Some(format!("{}%", tel.total_mem_pct())), SortCol::Memory),
        (x_disk, c_disk, "Disk", Some(format!("{}%", tel.total_disk_pct())), SortCol::Disk),
        (x_net, c_net, "Network", Some(format!("{}%", tel.total_net_pct())), SortCol::Network),
    ];
    for (col_idx, (cx, cw, lbl, top_val, scol)) in cols.into_iter().enumerate() {
        if let Some((vx, vw)) = clip_rect_x(cx, cw, 0, tw) {
            let hov = ui.hover_col_divider.is_none()
                && ui.active_col_drag.is_none()
                && pt_in(ui.hover_xy.0, ui.hover_xy.1, vx, body_y, vw, hdr_h);
            if hov {
                let hw = if cx + cw <= tw { (vw - 1).max(0) } else { vw };
                surf.fill_rect(vx, body_y, hw, hdr_h - 1, pal.hover_soft);
            }
            if ui.sort_col == scol {
                let chev_x = cx + cw / 2;
                if chev_x > s(4) && chev_x < tw - s(4) {
                    draw_chevron(surf, chev_x, body_y + s(5), s(6), if ui.sort_asc { 2 } else { 1 }, pal.grey);
                }
            }
            if let Some(tv) = top_val {
                draw_cell_text_right(surf, text, cx + cw - s(8), body_y + s(11) + tot_a, cx + s(2), cx + cw - s(2), tw, &tv, 12.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                draw_cell_text_right(surf, text, cx + cw - s(8), body_y + s(31) + lbl_a, cx + s(2), cx + cw - s(2), tw, lbl, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.dim);
            } else {
                draw_cell_text_left(surf, text, cx + s(8), body_y + s(31) + lbl_a, cx + cw - s(4), tw, lbl, 8.8, scale * PT_TO_PX, FontRole::UiRegular, pal.dim);
            }
            hits.push(HitRect { x: vx, y: body_y, w: vw, h: hdr_h, target: HitTarget::SortCol(scol) });
        }
        draw_col_divider_line(surf, ui, pal, TableKind::Users, col_idx, cx + cw, body_y, hdr_h, tw);
    }
    push_col_divider_hits(TableKind::Users, &layout, body_y, hdr_h, tw, scale, hits);

    let flat = build_users_flat(tel, ui);

    let hsb_h = if layout.has_hscroll { s(17) } else { 0 };
    let list_y = body_y + hdr_h;
    let list_h = (body_h - hdr_h - hsb_h).max(1);
    let row_h = s(22);
    let vis_rows = (list_h / row_h).max(1) as usize;
    ui.last_total_rows = flat.len();
    ui.last_vis_rows = vis_rows;
    ui.scroll_track_y = list_y;
    ui.scroll_track_h = list_h;
    ui.hscroll_track_x = 0;
    ui.hscroll_track_w = tw;
    ui.scroll_row = ui.scroll_row.min(flat.len().saturating_sub(vis_rows));

    let mem_tot_kb = (tel.mem_total_kb.max(1)) as f64;
    let user_col_r = (x_user + c_user).min(tw);
    for (slot, row) in flat.iter().skip(ui.scroll_row).take(vis_rows + 1).enumerate() {
        let ry = list_y + (slot as i32) * row_h;
        if ry >= list_y + list_h {
            break;
        }
        let rh = row_h.min(list_y + list_h - ry);
        let by = ry + (row_h - rlh) / 2 + ra;
        let hov = pt_in(ui.hover_xy.0, ui.hover_xy.1, 0, ry, tw, rh);

        match row {
            FlatUserRow::User(u) => {
                let sel = ui.selected_user_uid == Some(u.uid) && ui.selected_user_group.is_none();
                if let Some((bx, bw)) = clip_rect_x(x_user, c_user + c_status, 0, tw) {
                    if sel {
                        surf.fill_rect(bx, ry, bw, rh, pal.sel_active);
                    } else if hov {
                        surf.fill_rect(bx, ry, bw, rh, pal.hover);
                    }
                }
                let exp = ui.expanded_users.contains(&u.uid);
                let chev_x = x_user + s(12);
                if chev_x - s(4) >= 0 && chev_x + s(4) < user_col_r {
                    draw_chevron(surf, chev_x, ry + row_h / 2, s(6), if exp { 1 } else { 0 }, pal.grey);
                }
                if let Some((chx, chw)) = clip_rect_x(x_user, s(24), 0, user_col_r) {
                    hits.push(HitRect { x: chx, y: ry, w: chw, h: rh, target: HitTarget::UserChevron(u.uid) });
                }
                let ic_x = x_user + s(24);
                let ic_sz = s(16);
                if ic_x + ic_sz > 0 && ic_x + ic_sz <= user_col_r {
                    draw_user_icon(surf, ic_x, ry + (row_h - ic_sz) / 2, ic_sz, pal.dim);
                }
                draw_cell_text_left(surf, text, x_user + s(46), by, x_status - s(6), tw, &format!("{} ({})", u.user, u.proc_count), 9.2, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                draw_cell_text_left(surf, text, x_status + s(6), by, x_cpu - s(4), tw, &u.status, 9.2, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                for (cx, cw, hf, val) in [
                    (x_cpu, c_cpu, u.cpu_pct as f64 / 50.0, format!("{:.1}%", u.cpu_pct)),
                    (x_mem, c_mem, (u.mem_kb as f64 / mem_tot_kb) * 4.0, format!("{:.1} MB", u.mem_kb as f64 / 1024.0)),
                    (x_disk, c_disk, u.disk_bps / (60.0 * 1024.0 * 1024.0), format!("{:.1} MB/s", u.disk_bps / (1024.0 * 1024.0))),
                    (x_net, c_net, u.net_bps / (6.0 * 1024.0 * 1024.0), fmt_net_col(u.net_bps, cfg.net_unit)),
                ] {
                    let bg = pal.heat_mod(pal.heat(hf), sel, hov);
                    if let Some((bx, bw)) = clip_rect_x(cx, (cw - 1).max(0), 0, tw) {
                        surf.fill_rect(bx, ry, bw, (rh - 1).max(1), bg);
                    }
                    draw_cell_text_right(surf, text, cx + cw - s(7), by, cx + s(2), cx + cw - s(2), tw, &val, 9.2, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                }
                let row_hit_x = (x_user + s(24)).max(0).min(tw);
                if tw > row_hit_x {
                    hits.push(HitRect { x: row_hit_x, y: ry, w: tw - row_hit_x, h: rh, target: HitTarget::UserRow(u.uid) });
                }
            }
            FlatUserRow::Group { uid, g } => {
                let first_pid = g.children.first().map(|c| c.pid).unwrap_or(0);
                let sel = ui.selected_user_group.as_deref() == Some(g.key.as_str());
                if let Some((bx, bw)) = clip_rect_x(x_user, c_user + c_status, 0, tw) {
                    if sel {
                        surf.fill_rect(bx, ry, bw, rh, pal.sel_active);
                    } else if hov {
                        surf.fill_rect(bx, ry, bw, rh, pal.hover);
                    }
                }
                if g.children.len() > 1 {
                    let exp = ui.expanded_user_groups.contains(&g.key);
                    let chev_x = x_user + s(26);
                    if chev_x - s(4) >= 0 && chev_x + s(4) < user_col_r {
                        draw_chevron(surf, chev_x, ry + row_h / 2, s(6), if exp { 1 } else { 0 }, pal.grey);
                    }
                    if let Some((chx, chw)) = clip_rect_x(x_user + s(14), s(22), 0, user_col_r) {
                        hits.push(HitRect { x: chx, y: ry, w: chw, h: rh, target: HitTarget::UserGroupChevron(g.key.clone()) });
                    }
                }
                let ic_x = x_user + s(38);
                let ic_sz = s(16);
                if ic_x + ic_sz > 0 && ic_x + ic_sz <= user_col_r {
                    draw_item_icon(surf, icons, &g.icon_key, &g.display_name, ic_x, ry + (row_h - ic_sz) / 2, ic_sz, pal);
                }
                let lbl = if g.children.len() > 1 {
                    format!("{} ({})", g.display_name, g.children.len())
                } else {
                    g.display_name.clone()
                };
                draw_cell_text_left(surf, text, x_user + s(60), by, x_status - s(6), tw, &lbl, 9.2, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                for (cx, cw, hf, val) in [
                    (x_cpu, c_cpu, g.cpu_pct as f64 / 50.0, format!("{:.1}%", g.cpu_pct)),
                    (x_mem, c_mem, (g.mem_kb as f64 / mem_tot_kb) * 4.0, format!("{:.1} MB", g.mem_kb as f64 / 1024.0)),
                    (x_disk, c_disk, g.disk_bps / (60.0 * 1024.0 * 1024.0), format!("{:.1} MB/s", g.disk_bps / (1024.0 * 1024.0))),
                    (x_net, c_net, g.net_bps / (6.0 * 1024.0 * 1024.0), fmt_net_col(g.net_bps, cfg.net_unit)),
                ] {
                    let bg = pal.heat_mod(pal.heat(hf), sel, hov);
                    if let Some((bx, bw)) = clip_rect_x(cx, (cw - 1).max(0), 0, tw) {
                        surf.fill_rect(bx, ry, bw, (rh - 1).max(1), bg);
                    }
                    draw_cell_text_right(surf, text, cx + cw - s(7), by, cx + s(2), cx + cw - s(2), tw, &val, 9.2, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                }
                let row_hit_x = (x_user + s(36)).max(0).min(tw);
                if tw > row_hit_x {
                    hits.push(HitRect {
                        x: row_hit_x,
                        y: ry,
                        w: tw - row_hit_x,
                        h: rh,
                        target: HitTarget::UserGroupRow { uid: *uid, key: g.key.clone(), pid: first_pid },
                    });
                }
            }
            FlatUserRow::Proc { proc: c } => {
                let sel = ui.selected_pid == Some(c.pid) && ui.selected_user_group.is_none();
                if let Some((bx, bw)) = clip_rect_x(x_user, c_user + c_status, 0, tw) {
                    if sel {
                        surf.fill_rect(bx, ry, bw, rh, pal.sel_active);
                    } else if hov {
                        surf.fill_rect(bx, ry, bw, rh, pal.hover);
                    }
                }
                let ic_x = x_user + s(54);
                let ic_sz = s(14);
                if ic_x + ic_sz > 0 && ic_x + ic_sz <= user_col_r {
                    draw_item_icon(surf, icons, &c.icon_key, &c.name, ic_x, ry + (row_h - ic_sz) / 2, ic_sz, pal);
                }
                draw_cell_text_left(surf, text, x_user + s(74), by, x_status - s(6), tw, &format!("{} ({})", c.name, c.pid), 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.dim);
                for (cx, cw, hf, val) in [
                    (x_cpu, c_cpu, c.cpu_pct as f64 / 50.0, format!("{:.1}%", c.cpu_pct)),
                    (x_mem, c_mem, (c.mem_kb as f64 / mem_tot_kb) * 4.0, format!("{:.1} MB", c.mem_kb as f64 / 1024.0)),
                    (x_disk, c_disk, c.disk_bps / (60.0 * 1024.0 * 1024.0), format!("{:.1} MB/s", c.disk_bps / (1024.0 * 1024.0))),
                    (x_net, c_net, c.net_bps / (6.0 * 1024.0 * 1024.0), fmt_net_col(c.net_bps, cfg.net_unit)),
                ] {
                    let bg = pal.heat_mod(pal.heat(hf), sel, hov);
                    if let Some((bx, bw)) = clip_rect_x(cx, (cw - 1).max(0), 0, tw) {
                        surf.fill_rect(bx, ry, bw, (rh - 1).max(1), bg);
                    }
                    draw_cell_text_right(surf, text, cx + cw - s(7), by, cx + s(2), cx + cw - s(2), tw, &val, 9.0, scale * PT_TO_PX, FontRole::UiRegular, pal.text);
                }
                hits.push(HitRect {
                    x: 0,
                    y: ry,
                    w: tw,
                    h: rh,
                    target: HitTarget::UserProcRow { pid: c.pid },
                });
            }
        }
    }
    draw_scrollbar(surf, tw, list_y, sb_w, list_h, ui.scroll_row, flat.len(), vis_rows, pal, ui.hover_xy, hits);
    if layout.has_hscroll {
        draw_hscrollbar(surf, 0, list_y + list_h, tw, hsb_h, ui.h_scroll, layout.total_w_log, layout.view_w_log, pal, ui.hover_xy, hits);
        surf.fill_rect(tw, list_y + list_h, sb_w, hsb_h, pal.scroll_bg);
    }
}

/// Auto-fit a single column `col` on table `tab` to fit its header and visible cell text cleanly with padding.
pub fn auto_fit_column(
    text: &mut TextEngine,
    tel: &Telemetry,
    cfg: &TaskMgrConfig,
    ui: &mut UiState,
    tab: TableKind,
    col: usize,
    scale: f32,
) -> bool {
    if col >= tab.col_count() {
        return false;
    }
    let sc = scale.max(0.5);
    let s = |v: i32| ((v as f32) * sc).round() as i32;
    let mut meas = |txt: &str, pt: f32| -> i32 {
        if txt.is_empty() {
            0
        } else {
            text.measure_width(txt, pt, sc * PT_TO_PX, FontRole::UiRegular)
        }
    };
    let vis_n = ui.last_vis_rows.max(24) + 1;
    let pad = s(18);
    let mut max_px = s(COL_MIN_LOGICAL);

    match tab {
        TableKind::Processes => {
            let hdrs = [
                "Name",
                "Status",
                "CPU",
                "Memory",
                "Disk",
                "Network",
                "GPU",
                "GPU engine",
                "Power usage",
                "Power usage trend",
            ];
            max_px = max_px.max(meas(hdrs[col], 9.0) + pad);
            match col {
                2 => {
                    let tot = format!("{}%", tel.cpu_pct.round() as u32);
                    max_px = max_px.max(meas(&tot, 12.0) + pad);
                }
                3 => {
                    let tot = format!("{}%", tel.total_mem_pct());
                    max_px = max_px.max(meas(&tot, 12.0) + pad);
                }
                4 => {
                    let tot = format!("{}%", tel.total_disk_pct());
                    max_px = max_px.max(meas(&tot, 12.0) + pad);
                }
                5 => {
                    let tot = format!("{}%", tel.total_net_pct());
                    max_px = max_px.max(meas(&tot, 12.0) + pad);
                }
                6 => {
                    let g = tel
                        .primary_gpu()
                        .map(|g| g.sample.util_3d.max(g.sample.util_enc).max(g.sample.util_dec).round() as u32)
                        .unwrap_or(0);
                    max_px = max_px.max(meas(&format!("{g}%"), 12.0) + pad);
                }
                _ => {}
            }
            let flat = build_processes_flat(tel, cfg, ui);
            for row in flat.iter().skip(ui.scroll_row).take(vis_n) {
                match row {
                    FlatProcRow::Group(g) => {
                        let w = match col {
                            0 => {
                                let lbl = if g.children.len() > 1 {
                                    format!("{} ({})", g.display_name, g.children.len())
                                } else {
                                    g.display_name.clone()
                                };
                                s(52) + meas(&lbl, 9.2)
                            }
                            2 => pad + meas(&format!("{:.1}%", g.cpu_pct), 9.2),
                            3 => pad + meas(&format!("{:.1} MB", g.mem_kb as f64 / 1024.0), 9.2),
                            4 => pad + meas(&format!("{:.1} MB/s", g.disk_bps / (1024.0 * 1024.0)), 9.2),
                            5 => pad + meas(&fmt_net_col(g.net_bps, cfg.net_unit), 9.2),
                            6 => pad + meas(&format!("{}%", g.gpu_pct.round() as u32), 9.2),
                            7 => pad + meas(&g.gpu_engine, 9.0),
                            8 | 9 => pad + meas(fmt_power_label(g.power_score), 9.0),
                            _ => 0,
                        };
                        max_px = max_px.max(w);
                    }
                    FlatProcRow::Child(c) => {
                        let w = match col {
                            0 => s(66) + meas(&format!("{} ({})", c.name, c.pid), 9.0),
                            2 => pad + meas(&format!("{:.1}%", c.cpu_pct), 9.0),
                            3 => pad + meas(&format!("{:.1} MB", c.mem_kb as f64 / 1024.0), 9.0),
                            4 => pad + meas(&format!("{:.1} MB/s", c.disk_bps / (1024.0 * 1024.0)), 9.0),
                            5 => pad + meas("0.0 Mbps", 9.0),
                            6 => pad + meas(&format!("{}%", c.gpu_pct.round() as u32), 9.0),
                            8 | 9 => pad + meas(fmt_power_label(c.power_score), 8.8),
                            _ => 0,
                        };
                        max_px = max_px.max(w);
                    }
                    _ => {}
                }
            }
        }
        TableKind::AppHistory => {
            let hdrs = ["Name", "CPU time", "Network", "GPU time", "Last used"];
            max_px = max_px.max(meas(hdrs[col], 9.0) + s(28));
            let rows = build_app_history_rows(tel, ui);
            for (_, r) in rows.iter().skip(ui.scroll_row).take(vis_n) {
                let w = match col {
                    0 => s(40) + meas(&r.name, 9.0),
                    1 => pad + meas(&fmt_hms(r.cpu_secs), 9.0),
                    2 => pad + meas(&fmt_total_bytes(r.net_bytes), 9.0),
                    3 => pad + meas(&fmt_hms(r.gpu_secs), 9.0),
                    4 if r.last_seen > 0 => pad + meas(&fmt_epoch_local(r.last_seen), 9.0),
                    _ => 0,
                };
                max_px = max_px.max(w);
            }
        }
        TableKind::Startup => {
            let hdrs = ["Name", "Publisher", "Status", "Startup impact"];
            max_px = max_px.max(meas(hdrs[col], 9.0) + pad);
            let rows = build_startup_rows(tel, ui);
            for (_, it) in rows.iter().skip(ui.scroll_row).take(vis_n) {
                let w = match col {
                    0 => s(40) + meas(&it.name, 9.0),
                    1 => pad + meas(&it.publisher, 9.0),
                    2 => pad + meas(if it.enabled { "Enabled" } else { "Disabled" }, 9.0),
                    3 => pad + meas(&it.impact, 9.0),
                    _ => 0,
                };
                max_px = max_px.max(w);
            }
        }
        TableKind::Users => {
            let hdrs = ["User", "Status", "CPU", "Memory", "Disk", "Network"];
            max_px = max_px.max(meas(hdrs[col], 8.8) + pad);
            match col {
                2 => max_px = max_px.max(meas(&format!("{}%", tel.cpu_pct.round() as u32), 12.0) + pad),
                3 => max_px = max_px.max(meas(&format!("{}%", tel.total_mem_pct()), 12.0) + pad),
                4 => max_px = max_px.max(meas(&format!("{}%", tel.total_disk_pct()), 12.0) + pad),
                5 => max_px = max_px.max(meas(&format!("{}%", tel.total_net_pct()), 12.0) + pad),
                _ => {}
            }
            let flat = build_users_flat(tel, ui);
            for row in flat.iter().skip(ui.scroll_row).take(vis_n) {
                let w = match row {
                    FlatUserRow::User(u) => match col {
                        0 => s(54) + meas(&format!("{} ({})", u.user, u.proc_count), 9.2),
                        1 => pad + meas(&u.status, 9.2),
                        2 => pad + meas(&format!("{:.1}%", u.cpu_pct), 9.2),
                        3 => pad + meas(&format!("{:.1} MB", u.mem_kb as f64 / 1024.0), 9.2),
                        4 => pad + meas(&format!("{:.1} MB/s", u.disk_bps / (1024.0 * 1024.0)), 9.2),
                        5 => pad + meas(&fmt_net_col(u.net_bps, cfg.net_unit), 9.2),
                        _ => 0,
                    },
                    FlatUserRow::Group { g, .. } => match col {
                        0 => {
                            let lbl = if g.children.len() > 1 {
                                format!("{} ({})", g.display_name, g.children.len())
                            } else {
                                g.display_name.clone()
                            };
                            s(68) + meas(&lbl, 9.2)
                        }
                        2 => pad + meas(&format!("{:.1}%", g.cpu_pct), 9.2),
                        3 => pad + meas(&format!("{:.1} MB", g.mem_kb as f64 / 1024.0), 9.2),
                        4 => pad + meas(&format!("{:.1} MB/s", g.disk_bps / (1024.0 * 1024.0)), 9.2),
                        5 => pad + meas(&fmt_net_col(g.net_bps, cfg.net_unit), 9.2),
                        _ => 0,
                    },
                    FlatUserRow::Proc { proc: c } => match col {
                        0 => s(82) + meas(&format!("{} ({})", c.name, c.pid), 9.0),
                        2 => pad + meas(&format!("{:.1}%", c.cpu_pct), 9.0),
                        3 => pad + meas(&format!("{:.1} MB", c.mem_kb as f64 / 1024.0), 9.0),
                        4 => pad + meas(&format!("{:.1} MB/s", c.disk_bps / (1024.0 * 1024.0)), 9.0),
                        5 => pad + meas(&fmt_net_col(c.net_bps, cfg.net_unit), 9.0),
                        _ => 0,
                    },
                };
                max_px = max_px.max(w);
            }
        }
        TableKind::Details => {
            let hdrs = [
                "Name",
                "PID",
                "Status",
                "User name",
                "CPU",
                "Memory (private)",
                "Threads",
                "Priority",
                "Command line",
            ];
            max_px = max_px.max(meas(hdrs[col], 9.0) + pad);
            let rows = build_details_rows(tel, ui);
            for p in rows.iter().skip(ui.scroll_row).take(vis_n) {
                let w = match col {
                    0 => s(34) + meas(crate::telemetry::full_process_name(&p.name, &p.cmdline), 9.0),
                    1 => pad + meas(&p.pid.to_string(), 9.0),
                    2 => pad + meas(&p.status, 9.0),
                    3 => pad + meas(&p.user, 9.0),
                    4 => pad + meas(&format!("{:.1}", p.cpu_pct), 9.0),
                    5 => pad + meas(&format!("{} K", p.mem_kb), 9.0),
                    6 => pad + meas(&p.threads.to_string(), 9.0),
                    7 => pad + meas(&p.priority, 9.0),
                    8 => pad + meas(&p.cmdline, 9.0),
                    _ => 0,
                };
                max_px = max_px.max(w);
            }
        }
        TableKind::Services => {
            let hdrs = ["Name", "PID", "Description", "Status", "Group", "Startup type"];
            max_px = max_px.max(meas(hdrs[col], 9.0) + pad);
            let rows = build_services_rows(tel, ui);
            for (_, sv) in rows.iter().skip(ui.scroll_row).take(vis_n) {
                let w = match col {
                    0 => s(34) + meas(&sv.name, 9.0),
                    1 => sv.pid.map_or(0, |pid| pad + meas(&pid.to_string(), 9.0)),
                    2 => pad + meas(&sv.description, 9.0),
                    3 => pad + meas(&sv.status, 9.0),
                    4 => pad + meas(&sv.group, 9.0),
                    5 => pad + meas(&sv.startup_type, 9.0),
                    _ => 0,
                };
                max_px = max_px.max(w);
            }
        }
    }

    let fit_log = ((max_px as f32) / sc)
        .ceil()
        .clamp(COL_MIN_LOGICAL as f32, COL_MAX_LOGICAL as f32) as i32;
    let tw_log = ui.last_table_view_w_log.max(320);
    ui.col_widths.set_col(tab, col, fit_log, tw_log)
}

#[allow(clippy::too_many_arguments)]
fn render_footer(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &TmPalette,
    cfg: &TaskMgrConfig,
    ui: &UiState,
    pw: i32,
    ph: i32,
    foot_h: i32,
    scale: f32,
    hits: &mut Vec<HitRect>,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let fy = ph - foot_h;
    surf.fill_rect(0, fy, pw, foot_h, pal.bg);
    surf.fill_rect(0, fy, pw, 1, pal.line);

    let (fa, _, flh) = text.line_metrics(9.5, scale * PT_TO_PX, FontRole::UiRegular);
    let mid_y = fy + (foot_h - flh) / 2 + fa;

    // Left: "^ Fewer details" / "v More details"
    let mode_lbl = if ui.fewer { "v  More details" } else { "^  Fewer details" };
    let mw = text.measure_width(mode_lbl, 9.5, scale * PT_TO_PX, FontRole::UiRegular) + s(16);
    let mhov = pt_in(ui.hover_xy.0, ui.hover_xy.1, s(8), fy + s(4), mw, foot_h - s(8));
    surf.draw_text(text, s(12), mid_y, s(12) + mw, mode_lbl, 9.5, scale * PT_TO_PX, FontRole::UiRegular, if mhov { pal.link } else { pal.text });
    hits.push(HitRect { x: s(8), y: fy + s(4), w: mw, h: foot_h - s(8), target: HitTarget::ToggleFewer });

    if !ui.fewer && ui.tab == MainTab::Performance {
        let rx = s(12) + mw + s(12);
        let rw = text.measure_width("Open Resource Monitor", 9.5, scale * PT_TO_PX, FontRole::UiRegular) + s(12);
        surf.draw_text(text, rx, mid_y, rx + rw, "Open Resource Monitor", 9.5, scale * PT_TO_PX, FontRole::UiRegular, pal.link);
        hits.push(HitRect { x: rx, y: fy + s(4), w: rw, h: foot_h - s(8), target: HitTarget::FooterResmon });

        // Right-aligned Span & Speed pills matching cpp_performance_cpu.png!
        let sp_lbl = if cfg.span < 120 { format!("Span: {}s ▾", cfg.span) } else { format!("Span: {}m ▾", cfg.span / 60) };
        let spd_name = ["2x", "1x", "Low", "Pause", "10x"][cfg.speed.min(4)];
        let spd_lbl = format!("Speed: {spd_name} ▾");
        let w2 = text.measure_width(&spd_lbl, 9.2, scale * PT_TO_PX, FontRole::UiRegular) + s(16);
        let w1 = text.measure_width(&sp_lbl, 9.2, scale * PT_TO_PX, FontRole::UiRegular) + s(16);
        let x2 = pw - w2 - s(10);
        let x1 = x2 - w1 - s(8);
        if pt_in(ui.hover_xy.0, ui.hover_xy.1, x1, fy + s(6), w1, foot_h - s(12)) {
            surf.fill_rect(x1, fy + s(6), w1, foot_h - s(12), pal.hover_soft);
        }
        surf.draw_text(text, x1 + s(6), mid_y, x1 + w1, &sp_lbl, 9.2, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
        hits.push(HitRect { x: x1, y: fy + s(6), w: w1, h: foot_h - s(12), target: HitTarget::FooterSpanPill });

        if pt_in(ui.hover_xy.0, ui.hover_xy.1, x2, fy + s(6), w2, foot_h - s(12)) {
            surf.fill_rect(x2, fy + s(6), w2, foot_h - s(12), pal.hover_soft);
        }
        surf.draw_text(text, x2 + s(6), mid_y, x2 + w2, &spd_lbl, 9.2, scale * PT_TO_PX, FontRole::UiRegular, pal.grey);
        hits.push(HitRect { x: x2, y: fy + s(6), w: w2, h: foot_h - s(12), target: HitTarget::FooterSpeedPill });
    } else if !ui.fewer && ui.tab == MainTab::Services {
        let sx = s(12) + mw + s(12);
        let sw = text.measure_width("Open Services", 9.5, scale * PT_TO_PX, FontRole::UiRegular) + s(12);
        surf.draw_text(text, sx, mid_y, sx + sw, "Open Services", 9.5, scale * PT_TO_PX, FontRole::UiRegular, pal.link);
        hits.push(HitRect { x: sx, y: fy + s(4), w: sw, h: foot_h - s(8), target: HitTarget::FooterServices });
    } else if ui.fewer || matches!(ui.tab, MainTab::Processes | MainTab::Details | MainTab::Startup) {
        let (btn_lbl, enabled) = if !ui.fewer && ui.tab == MainTab::Startup {
            ("Disable / Enable", ui.selected_startup.is_some())
        } else {
            ("End task", ui.selected_pid.is_some() || ui.selected_proc_key.is_some())
        };
        let bw = text.measure_width(btn_lbl, 9.5, scale * PT_TO_PX, FontRole::UiRegular).max(s(66)) + s(28);
        let bh = s(24);
        let bx = pw - bw - s(10);
        let by = fy + (foot_h - bh) / 2;
        let bhov = enabled && pt_in(ui.hover_xy.0, ui.hover_xy.1, bx, by, bw, bh);
        surf.fill_rect(bx, by, bw, bh, if bhov { pal.btn_hover } else { pal.btn_bg });
        surf.stroke_rect(bx, by, bw, bh, 1, if enabled { pal.btn_border } else { pal.line });
        let tw = text.measure_width(btn_lbl, 9.0, scale * PT_TO_PX, FontRole::UiRegular);
        surf.draw_text(
            text,
            bx + (bw - tw) / 2,
            by + (bh - flh) / 2 + fa,
            bx + bw,
            btn_lbl,
            9.0,
            scale * PT_TO_PX,
            FontRole::UiRegular,
            if enabled { pal.text } else { pal.disabled },
        );
        if enabled {
            hits.push(HitRect { x: bx, y: by, w: bw, h: bh, target: HitTarget::FooterAction });
        }
    }
}
