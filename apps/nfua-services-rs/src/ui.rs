//! Modern dark/light NFUA Services UI renderer, layout engine, and hit-tester.
//!
//! Layout:
//! - Modern top chrome bar: "Services" title + live count pills (Running / Failed / Stopped),
//!   rounded live search box (`Ctrl+F`), scope & status filter pills (`All | Running | Failed |
//!   Stopped | System | User`), crisp `Refresh` (`F5`) & overflow menu.
//! - Main split workspace:
//!   - Left/Main sleek service table card (`34 lpx` rows with colored status dot + pill, bold
//!     display name + subtle unit name, scope pill, startup badge, hover & selected accent bar).
//!   - Right-hand inspector drawer (`~320 lpx` resizable card): full service summary, PID &
//!     memory usage, safety banner, prominent modern action pills (`Start`, `Stop`, `Restart`,
//!     `Properties / Recovery`), Startup Type segmented selector, and monospace dark Recent
//!     Journal Logs preview card (`journalctl -n 8 -u <unit>`).

use std::time::{Duration, Instant};

use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

use crate::draw::{
    clamp_lines, draw_ellipsized, fill_circle, fill_round_rect, mix_rgb, restore_band, save_band,
    scale_px as s, stroke_round_rect, wrap_text,
};
use crate::icons::{Glyph, IconCache};
use crate::model::Service;
use crate::palette::{Palette, ON_STATUS};
use crate::protect::Scope;

pub const ROW_H_LOGICAL: i32 = 34;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeFilter {
    All,
    System,
    User,
    Shell,
}

impl ScopeFilter {
    pub fn as_node_str(self) -> &'static str {
        match self {
            ScopeFilter::All => "all",
            ScopeFilter::System => "system",
            ScopeFilter::User => "user",
            ScopeFilter::Shell => "shell",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusFilter {
    All,
    Running,
    Failed,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    Extended,
    Standard,
}

impl ViewMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ViewMode::Extended => "extended",
            ViewMode::Standard => "standard",
        }
    }

    pub fn from_str(s_val: &str) -> Self {
        if s_val.eq_ignore_ascii_case("standard") {
            ViewMode::Standard
        } else {
            ViewMode::Extended
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusPane {
    List,
    Search,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HitTarget {
    None,
    CountPill(StatusFilter),
    FilterAll,
    FilterStatus(StatusFilter),
    FilterScope(ScopeFilter),
    SearchBox,
    SearchClear,
    RefreshBtn,
    InspectorToggle,
    OverflowMenu,
    ColHeader(usize),
    TableRow(usize),
    VScrollTrack,
    VScrollThumb,
    LogVScrollTrack,
    LogVScrollThumb,
    SplitterInspector,
    ResetFilters,
    InspectorAction(&'static str),
    InspectorStartup(&'static str),
    InspectorCopyUnit,
    InspectorCopyLogs,
    InspectorRefreshLogs,
    InspectorLogsBox,
}

#[derive(Debug, Clone, Default)]
pub struct FrameLayout {
    pub count_pills: Vec<(StatusFilter, Rect)>,
    pub filter_all_rect: Rect,
    pub status_pills: Vec<(StatusFilter, Rect)>,
    pub scope_pills: Vec<(ScopeFilter, Rect)>,
    pub search_rect: Rect,
    pub search_clear_rect: Rect,
    pub refresh_rect: Rect,
    pub inspector_toggle_rect: Rect,
    pub overflow_rect: Rect,
    pub col_headers: Vec<(usize, Rect)>,
    pub table_body_rect: Rect,
    pub row_rects: Vec<(usize, Rect)>,
    pub vscroll_track: Rect,
    pub vscroll_thumb: Rect,
    pub vscroll: Option<VScrollbar>,
    pub log_vscroll: Option<VScrollbar>,
    pub reset_filters_rect: Rect,
    pub splitter_rect: Rect,
    pub inspector_actions: Vec<(&'static str, Rect, bool)>,
    pub inspector_startup_segs: Vec<(&'static str, Rect, bool)>,
    pub inspector_copy_unit: Rect,
    pub inspector_copy_logs: Rect,
    pub inspector_refresh_logs: Rect,
    pub inspector_logs_box: Rect,
}

impl FrameLayout {
    pub fn hit_test(&self, x: i32, y: i32) -> HitTarget {
        if self.search_clear_rect.w > 0 && self.search_clear_rect.contains(x, y) {
            return HitTarget::SearchClear;
        }
        if self.search_rect.w > 0 && self.search_rect.contains(x, y) {
            return HitTarget::SearchBox;
        }
        if self.overflow_rect.w > 0 && self.overflow_rect.contains(x, y) {
            return HitTarget::OverflowMenu;
        }
        if self.refresh_rect.w > 0 && self.refresh_rect.contains(x, y) {
            return HitTarget::RefreshBtn;
        }
        if self.inspector_toggle_rect.w > 0 && self.inspector_toggle_rect.contains(x, y) {
            return HitTarget::InspectorToggle;
        }
        for &(sf, r) in &self.count_pills {
            if r.contains(x, y) {
                return HitTarget::CountPill(sf);
            }
        }
        if self.filter_all_rect.w > 0 && self.filter_all_rect.contains(x, y) {
            return HitTarget::FilterAll;
        }
        for &(sf, r) in &self.status_pills {
            if r.contains(x, y) {
                return HitTarget::FilterStatus(sf);
            }
        }
        for &(sc, r) in &self.scope_pills {
            if r.contains(x, y) {
                return HitTarget::FilterScope(sc);
            }
        }
        if self.splitter_rect.w > 0 && self.splitter_rect.contains(x, y) {
            return HitTarget::SplitterInspector;
        }
        for &(ci, r) in &self.col_headers {
            if r.contains(x, y) {
                return HitTarget::ColHeader(ci);
            }
        }
        if let Some(sb) = self.vscroll {
            if sb.hit_thumb(x, y) {
                return HitTarget::VScrollThumb;
            }
            if sb.hit_track(x, y) {
                return HitTarget::VScrollTrack;
            }
        }
        if self.reset_filters_rect.w > 0 && self.reset_filters_rect.contains(x, y) {
            return HitTarget::ResetFilters;
        }
        for &(idx, r) in &self.row_rects {
            if r.contains(x, y) {
                return HitTarget::TableRow(idx);
            }
        }
        if self.inspector_copy_unit.w > 0 && self.inspector_copy_unit.contains(x, y) {
            return HitTarget::InspectorCopyUnit;
        }
        if self.inspector_copy_logs.w > 0 && self.inspector_copy_logs.contains(x, y) {
            return HitTarget::InspectorCopyLogs;
        }
        if self.inspector_refresh_logs.w > 0 && self.inspector_refresh_logs.contains(x, y) {
            return HitTarget::InspectorRefreshLogs;
        }
        for &(act, r, _) in &self.inspector_actions {
            if r.contains(x, y) {
                return HitTarget::InspectorAction(act);
            }
        }
        for &(kind, r, _) in &self.inspector_startup_segs {
            if r.contains(x, y) {
                return HitTarget::InspectorStartup(kind);
            }
        }
        if let Some(sb) = self.log_vscroll {
            if sb.hit_thumb(x, y) {
                return HitTarget::LogVScrollThumb;
            }
            if sb.hit_track(x, y) {
                return HitTarget::LogVScrollTrack;
            }
        }
        if self.inspector_logs_box.w > 0 && self.inspector_logs_box.contains(x, y) {
            return HitTarget::InspectorLogsBox;
        }
        HitTarget::None
    }
}

#[derive(Debug, Clone, Default)]
pub struct JournalPreview {
    pub unit_id: String,
    pub loading: bool,
    pub dry_run: bool,
    pub lines: Vec<String>,
    pub scroll: i32,
}

pub struct UiState {
    pub scope_filter: ScopeFilter,
    pub status_filter: StatusFilter,
    pub view: ViewMode,
    pub show_inspector: bool,
    pub inspector_w_logical: i32,
    pub sort_col: usize,
    pub sort_asc: bool,
    pub selected_id: Option<String>,
    pub scroll_y: i32,
    pub search_query: String,
    pub focus: FocusPane,
    pub hover: HitTarget,
    pub vscroll_dragging: bool,
    pub log_vscroll_dragging: bool,
    pub embedded: bool,
    pub journal: JournalPreview,
    pub copied_tag: Option<(&'static str, Instant)>,
}

impl UiState {
    pub fn new(view: ViewMode, show_inspector: bool, embedded: bool) -> Self {
        Self {
            scope_filter: ScopeFilter::All,
            status_filter: StatusFilter::All,
            view,
            show_inspector,
            inspector_w_logical: 320,
            sort_col: 1, // Service Name ascending
            sort_asc: true,
            selected_id: None,
            scroll_y: 0,
            search_query: String::new(),
            focus: FocusPane::List,
            hover: HitTarget::None,
            vscroll_dragging: false,
            log_vscroll_dragging: false,
            embedded,
            journal: JournalPreview::default(),
            copied_tag: None,
        }
    }

    pub fn copied_active(&self, tag: &'static str) -> bool {
        self.copied_tag
            .is_some_and(|(t, at)| t == tag && at.elapsed() < Duration::from_millis(1400))
    }
}

fn is_service_running(svc: &Service) -> bool {
    matches!(svc.status(), "Running" | "Starting" | "Stopping" | "Paused")
}

fn is_service_failed(svc: &Service) -> bool {
    svc.status() == "Failed" || svc.active == "failed"
}

fn is_service_stopped(svc: &Service) -> bool {
    !is_service_running(svc) && !is_service_failed(svc)
}

fn matches_scope(svc: &Service, scope: ScopeFilter) -> bool {
    match scope {
        ScopeFilter::All => true,
        ScopeFilter::System => svc.scope == Scope::System,
        ScopeFilter::User => svc.scope == Scope::User,
        ScopeFilter::Shell => svc.is_shell,
    }
}

fn status_sort_rank(svc: &Service) -> u8 {
    match svc.status() {
        "Failed" => 0,
        "Running" => 1,
        "Paused" => 2,
        "Starting" | "Stopping" => 3,
        _ => 4,
    }
}

/// Filter and sort services for the active scope/status pills and live search query.
pub fn visible_services<'a>(all: &'a [Service], ui: &UiState) -> Vec<&'a Service> {
    let q = ui.search_query.trim().to_ascii_lowercase();
    let mut rows: Vec<&Service> = all
        .iter()
        .filter(|svc| matches_scope(svc, ui.scope_filter))
        .filter(|svc| match ui.status_filter {
            StatusFilter::All => true,
            StatusFilter::Running => is_service_running(svc),
            StatusFilter::Failed => is_service_failed(svc),
            StatusFilter::Stopped => is_service_stopped(svc),
        })
        .filter(|svc| {
            if q.is_empty() {
                return true;
            }
            let st_label = if svc.status().is_empty() {
                "stopped"
            } else {
                svc.status()
            };
            svc.display.to_ascii_lowercase().contains(&q)
                || svc.name.to_ascii_lowercase().contains(&q)
                || svc.description.to_ascii_lowercase().contains(&q)
                || svc.long_desc.to_ascii_lowercase().contains(&q)
                || st_label.to_ascii_lowercase().contains(&q)
                || svc.startup().to_ascii_lowercase().contains(&q)
                || svc.scope.as_str().contains(&q)
        })
        .collect();

    rows.sort_by(|a, b| {
        let ord = match ui.sort_col {
            0 => status_sort_rank(a).cmp(&status_sort_rank(b)),
            1 => a
                .display
                .to_ascii_lowercase()
                .cmp(&b.display.to_ascii_lowercase()),
            2 => a.scope.as_str().cmp(b.scope.as_str()),
            _ => a
                .startup_base()
                .to_ascii_lowercase()
                .cmp(&b.startup_base().to_ascii_lowercase()),
        };
        // Only the clicked column flips with the sort direction; ties always fall back to
        // display name A→Z (then unit name), so a descending Status sort still lists the
        // running services alphabetically instead of Z→A.
        let ord = if ui.sort_asc { ord } else { ord.reverse() };
        ord.then_with(|| {
            a.display
                .to_ascii_lowercase()
                .cmp(&b.display.to_ascii_lowercase())
                .then_with(|| a.name.cmp(&b.name))
        })
    });
    rows
}

/// The selected service, but only while it is visible under the current filters / search.
/// A selection hidden by a filter must not drive the inspector, Enter, Ctrl+C or the action
/// buttons: they would act on a row the user cannot see.
pub fn visible_selection<'a>(all: &'a [Service], ui: &UiState) -> Option<&'a Service> {
    let id = ui.selected_id.as_deref()?;
    visible_services(all, ui).into_iter().find(|sv| sv.id() == id)
}

fn status_visuals(svc: &Service, pal: &Palette) -> (&'static str, (u8, u8, u8), (u8, u8, u8), (u8, u8, u8)) {
    match svc.status() {
        "Running" => ("Running", pal.emerald, pal.emerald_bg, pal.emerald_border),
        "Failed" => ("Failed", pal.crimson, pal.crimson_bg, pal.crimson_border),
        "Paused" => ("Paused", pal.amber, pal.amber_bg, pal.amber_border),
        "Starting" => ("Starting", pal.accent, pal.accent_soft, pal.accent_border),
        "Stopping" => ("Stopping", pal.amber, pal.amber_bg, pal.amber_border),
        _ => ("Stopped", pal.muted_pill_text, pal.muted_pill_bg, pal.hairline),
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_status_pill(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    h: i32,
    max_w: i32,
    label: &str,
    dot_col: (u8, u8, u8),
    bg_col: (u8, u8, u8),
    bdr_col: (u8, u8, u8),
    scale: f32,
) -> i32 {
    let b1 = s(1, scale).max(1);
    let dot_r = (3.0 * scale).max(2.5);
    let pad_l = s(8, scale);
    let dot_gap = s(6, scale);
    let pad_r = s(9, scale);
    let tw = text.measure_width(label, 11.0, scale, FontRole::UiBold);
    let pill_w = (pad_l + (dot_r * 2.0).round() as i32 + dot_gap + tw + pad_r).min(max_w);
    if pill_w < s(32, scale) {
        return 0;
    }
    let rad = h / 2;
    fill_round_rect(surf, x, y, pill_w, h, rad, bg_col);
    stroke_round_rect(surf, x, y, pill_w, h, rad, b1, bdr_col);
    let dcx = x as f32 + pad_l as f32 + dot_r;
    let dcy = y as f32 + h as f32 * 0.5;
    fill_circle(surf, dcx, dcy, dot_r, dot_col);
    let tx = x + pad_l + (dot_r * 2.0).round() as i32 + dot_gap;
    let baseline = y + (h + s(8, scale)) / 2;
    draw_ellipsized(
        surf,
        text,
        tx,
        baseline,
        (x + pill_w - s(5, scale) - tx).max(0),
        label,
        11.0,
        scale,
        FontRole::UiBold,
        dot_col,
    );
    pill_w
}

#[allow(clippy::too_many_arguments)]
fn draw_badge_pill(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    h: i32,
    radius: i32,
    label: &str,
    fg: (u8, u8, u8),
    bg: (u8, u8, u8),
    bdr: Option<(u8, u8, u8)>,
    lpx: f32,
    role: FontRole,
    scale: f32,
) -> i32 {
    let tw = text.measure_width(label, lpx, scale, role);
    let pw = tw + s(14, scale);
    fill_round_rect(surf, x, y, pw, h, radius, bg);
    if let Some(bc) = bdr {
        stroke_round_rect(surf, x, y, pw, h, radius, s(1, scale).max(1), bc);
    }
    let baseline = y + (h + s(8, scale)) / 2;
    surf.draw_text(text, x + s(7, scale), baseline, x + pw - s(4, scale), label, lpx, scale, role, fg);
    pw
}

#[allow(clippy::too_many_arguments)]
pub fn render_main_window(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut IconCache,
    pal: &Palette,
    scale: f32,
    ui: &mut UiState,
    services: &[Service],
    scope_error: Option<&str>,
) -> FrameLayout {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let b1 = s(1, scale).max(1);
    let mut layout = FrameLayout::default();

    surf.clear(pal.canvas);

    // Live counts across currently active scope (or all scopes)
    let mut cnt_running = 0usize;
    let mut cnt_failed = 0usize;
    let mut cnt_stopped = 0usize;
    let mut scope_total = 0usize;
    for sv in services {
        if !matches_scope(sv, ui.scope_filter) {
            continue;
        }
        scope_total += 1;
        if is_service_failed(sv) {
            cnt_failed += 1;
        } else if is_service_running(sv) {
            cnt_running += 1;
        } else {
            cnt_stopped += 1;
        }
    }

    let rows = visible_services(services, ui);
    let selected_svc: Option<&Service> = ui
        .selected_id
        .as_deref()
        .and_then(|id| rows.iter().copied().find(|sv| sv.id() == id));

    let pad = s(14, scale);
    let top_bar_h = if ui.embedded { s(44, scale) } else { s(92, scale) };

    // ================================================================ 1. Modern Top Bar
    surf.fill_rect(0, 0, w, top_bar_h, pal.chrome);
    surf.fill_rect(0, top_bar_h - b1, w, b1, pal.hairline);

    if !ui.embedded {
        // ---- Row 1: Title + Live Count Summary Pills (Left) | Search + Refresh + Overflow (Right)
        let r1_h = s(50, scale);
        let ctrl_h = s(30, scale);
        let ctrl_y = (r1_h - ctrl_h) / 2;
        let rad_ctrl = s(7, scale);

        // Right-side controls laid out right-to-left
        let mut rx = w - pad;

        // Overflow menu button (`⋯`)
        let more_w = ctrl_h;
        rx -= more_w;
        let r_more = Rect::new(rx, ctrl_y, more_w, ctrl_h);
        layout.overflow_rect = r_more;
        let more_hov = ui.hover == HitTarget::OverflowMenu;
        fill_round_rect(
            surf,
            r_more.x,
            r_more.y,
            r_more.w,
            r_more.h,
            rad_ctrl,
            if more_hov { pal.btn_hover } else { pal.btn_bg },
        );
        stroke_round_rect(
            surf,
            r_more.x,
            r_more.y,
            r_more.w,
            r_more.h,
            rad_ctrl,
            b1,
            if more_hov { pal.border_strong } else { pal.hairline },
        );
        let ico14 = s(14, scale);
        icons.draw(
            surf,
            Glyph::More,
            r_more.x + (r_more.w - ico14) / 2,
            r_more.y + (r_more.h - ico14) / 2,
            ico14,
            pal,
            true,
        );
        rx -= s(8, scale);

        // Refresh button (`F5`)
        let ref_lbl = "Refresh";
        let ref_tw = text.measure_width(ref_lbl, 12.0, scale, FontRole::UiRegular);
        let ref_w = s(12, scale) + ico14 + s(6, scale) + ref_tw + s(12, scale);
        rx -= ref_w;
        let r_ref = Rect::new(rx, ctrl_y, ref_w, ctrl_h);
        layout.refresh_rect = r_ref;
        let ref_hov = ui.hover == HitTarget::RefreshBtn;
        fill_round_rect(
            surf,
            r_ref.x,
            r_ref.y,
            r_ref.w,
            r_ref.h,
            rad_ctrl,
            if ref_hov { pal.btn_hover } else { pal.btn_bg },
        );
        stroke_round_rect(
            surf,
            r_ref.x,
            r_ref.y,
            r_ref.w,
            r_ref.h,
            rad_ctrl,
            b1,
            if ref_hov { pal.border_strong } else { pal.hairline },
        );
        icons.draw(
            surf,
            Glyph::Refresh,
            r_ref.x + s(10, scale),
            r_ref.y + (r_ref.h - ico14) / 2,
            ico14,
            pal,
            true,
        );
        surf.draw_text(
            text,
            r_ref.x + s(10, scale) + ico14 + s(6, scale),
            r_ref.y + (r_ref.h + s(9, scale)) / 2,
            r_ref.x + r_ref.w - s(6, scale),
            ref_lbl,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        rx -= s(10, scale);

        // Rounded live Search box
        let search_max_w = s(310, scale);
        let search_min_w = s(170, scale);
        let search_w = ((w as f32 * 0.28).round() as i32).clamp(search_min_w, search_max_w);
        rx -= search_w;
        let r_search = Rect::new(rx, ctrl_y, search_w, ctrl_h);
        layout.search_rect = r_search;
        let s_foc = ui.focus == FocusPane::Search;
        let s_rad = s(8, scale);
        fill_round_rect(surf, r_search.x, r_search.y, r_search.w, r_search.h, s_rad, pal.input_bg);
        stroke_round_rect(
            surf,
            r_search.x,
            r_search.y,
            r_search.w,
            r_search.h,
            s_rad,
            if s_foc { s(2, scale).max(2) } else { b1 },
            if s_foc {
                pal.accent
            } else if ui.hover == HitTarget::SearchBox {
                pal.border_strong
            } else {
                pal.hairline
            },
        );
        icons.draw(
            surf,
            Glyph::Search,
            r_search.x + s(9, scale),
            r_search.y + (r_search.h - ico14) / 2,
            ico14,
            pal,
            true,
        );
        let clear_w = if !ui.search_query.is_empty() {
            s(24, scale)
        } else {
            0
        };
        let stx = r_search.x + s(9, scale) + ico14 + s(7, scale);
        let stw = (r_search.w - (stx - r_search.x) - clear_w - s(8, scale)).max(20);
        let s_base = r_search.y + (r_search.h + s(9, scale)) / 2;
        if ui.search_query.is_empty() {
            let ph = if stw >= s(220, scale) {
                "Search services by name or description..."
            } else {
                "Search services..."
            };
            draw_ellipsized(
                surf,
                text,
                stx,
                s_base,
                stw,
                ph,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.text_muted,
            );
            if s_foc {
                surf.fill_rect(stx, r_search.y + s(6, scale), s(1, scale).max(1), r_search.h - s(12, scale), pal.accent);
            }
        } else {
            let tw = draw_ellipsized(
                surf,
                text,
                stx,
                s_base,
                stw,
                &ui.search_query,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            if s_foc {
                let cx = (stx + tw + s(2, scale)).min(stx + stw);
                surf.fill_rect(cx, r_search.y + s(6, scale), s(1, scale).max(1), r_search.h - s(12, scale), pal.accent);
            }
            let cr = Rect::new(r_search.x + r_search.w - clear_w, r_search.y, clear_w, r_search.h);
            layout.search_clear_rect = cr;
            surf.draw_x_mark(
                cr.x + s(7, scale),
                cr.y + (cr.h - s(10, scale)) / 2,
                s(10, scale),
                s(10, scale),
                s(1, scale),
                b1,
                if ui.hover == HitTarget::SearchClear {
                    pal.text
                } else {
                    pal.text_muted
                },
            );
        }

        // Left side: Gear + "Services" + Live Count Summary Pills
        let mut lx = pad;
        let ico20 = s(20, scale);
        icons.draw(surf, Glyph::Service, lx, (r1_h - ico20) / 2, ico20, pal, true);
        lx += ico20 + s(9, scale);
        let title_w = surf.draw_text(
            text,
            lx,
            r1_h / 2 + s(6, scale),
            rx - s(10, scale),
            "Services",
            17.0,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        lx += title_w + s(16, scale);

        let pill_h = s(24, scale);
        let pill_y = (r1_h - pill_h) / 2;
        let count_specs = [
            (
                StatusFilter::Running,
                format!("Running: {cnt_running}"),
                pal.emerald,
                pal.emerald_bg,
                pal.emerald_border,
            ),
            (
                StatusFilter::Failed,
                format!("Failed: {cnt_failed}"),
                if cnt_failed > 0 { pal.crimson } else { pal.text_muted },
                if cnt_failed > 0 { pal.crimson_bg } else { pal.muted_pill_bg },
                if cnt_failed > 0 { pal.crimson_border } else { pal.hairline },
            ),
            (
                StatusFilter::Stopped,
                format!("Stopped: {cnt_stopped}"),
                pal.muted_pill_text,
                pal.muted_pill_bg,
                pal.hairline,
            ),
        ];
        for (sf, lbl, fg, bg, bdr) in count_specs {
            let avail = rx - s(12, scale) - lx;
            if avail < s(70, scale) {
                break;
            }
            let pw = draw_status_pill(surf, text, lx, pill_y, pill_h, avail, &lbl, fg, bg, bdr, scale);
            if pw > 0 {
                layout.count_pills.push((sf, Rect::new(lx, pill_y, pw, pill_h)));
                lx += pw + s(8, scale);
            }
        }

        // ---- Row 2: Scope & Status Filter Pills + Showing count + Inspector toggle
        let r2_y = r1_h;
        let r2_h = top_bar_h - r1_h - b1;
        let fp_h = s(26, scale);
        let fp_y = r2_y + (r2_h - fp_h) / 2;
        let fp_rad = fp_h / 2;
        let mut fx = pad;

        // `All` pill
        let all_active = ui.status_filter == StatusFilter::All && ui.scope_filter == ScopeFilter::All;
        let all_hov = ui.hover == HitTarget::FilterAll;
        let all_w = draw_badge_pill(
            surf,
            text,
            fx,
            fp_y,
            fp_h,
            fp_rad,
            "All",
            if all_active { pal.on_accent } else { pal.text_secondary },
            if all_active {
                pal.accent
            } else if all_hov {
                pal.btn_hover
            } else {
                pal.btn_bg
            },
            if all_active { None } else { Some(pal.hairline) },
            11.5,
            if all_active { FontRole::UiBold } else { FontRole::UiRegular },
            scale,
        );
        layout.filter_all_rect = Rect::new(fx, fp_y, all_w, fp_h);
        fx += all_w + s(6, scale);

        // Status filter pills: Running | Failed | Stopped
        let st_specs = [
            (StatusFilter::Running, "Running", pal.emerald, pal.emerald_bg, pal.emerald_border),
            (StatusFilter::Failed, "Failed", pal.crimson, pal.crimson_bg, pal.crimson_border),
            (StatusFilter::Stopped, "Stopped", pal.muted_pill_text, pal.muted_pill_bg, pal.border_strong),
        ];
        for (sf, lbl, col, bg_on, bdr_on) in st_specs {
            let active = ui.status_filter == sf;
            let hov = ui.hover == HitTarget::FilterStatus(sf);
            let pw = draw_status_pill(
                surf,
                text,
                fx,
                fp_y,
                fp_h,
                s(120, scale),
                lbl,
                if active { col } else { pal.text_secondary },
                if active {
                    bg_on
                } else if hov {
                    pal.btn_hover
                } else {
                    pal.btn_bg
                },
                if active { bdr_on } else { pal.hairline },
                scale,
            );
            layout.status_pills.push((sf, Rect::new(fx, fp_y, pw, fp_h)));
            fx += pw + s(6, scale);
        }

        // Subtle divider between Status and Scope pills
        fx += s(4, scale);
        surf.fill_rect(fx, fp_y + s(5, scale), b1, fp_h - s(10, scale), pal.hairline);
        fx += b1 + s(10, scale);

        // Scope filter pills: System | User (+ Shell if active via embed)
        let mut sc_specs = vec![
            (ScopeFilter::System, "System", pal.scope_sys_text, pal.scope_sys_bg),
            (ScopeFilter::User, "User", pal.scope_usr_text, pal.scope_usr_bg),
        ];
        if ui.scope_filter == ScopeFilter::Shell {
            sc_specs.push((ScopeFilter::Shell, "Shell", pal.accent, pal.accent_soft));
        }
        for (sc, lbl, fg_on, bg_on) in sc_specs {
            let active = ui.scope_filter == sc;
            let hov = ui.hover == HitTarget::FilterScope(sc);
            let pw = draw_badge_pill(
                surf,
                text,
                fx,
                fp_y,
                fp_h,
                fp_rad,
                lbl,
                if active { fg_on } else { pal.text_secondary },
                if active {
                    bg_on
                } else if hov {
                    pal.btn_hover
                } else {
                    pal.btn_bg
                },
                Some(if active { fg_on } else { pal.hairline }),
                11.5,
                if active { FontRole::UiBold } else { FontRole::UiRegular },
                scale,
            );
            layout.scope_pills.push((sc, Rect::new(fx, fp_y, pw, fp_h)));
            fx += pw + s(6, scale);
        }

        // Right side of Row 2: Inspector toggle pill + Showing count
        let insp_lbl = "Inspector";
        let insp_tw = text.measure_width(insp_lbl, 11.5, scale, FontRole::UiRegular);
        let insp_w = s(10, scale) + ico14 + s(6, scale) + insp_tw + s(10, scale);
        let r_insp = Rect::new(w - pad - insp_w, fp_y, insp_w, fp_h);
        layout.inspector_toggle_rect = r_insp;
        let insp_hov = ui.hover == HitTarget::InspectorToggle;
        fill_round_rect(
            surf,
            r_insp.x,
            r_insp.y,
            r_insp.w,
            r_insp.h,
            fp_rad,
            if ui.show_inspector {
                pal.accent_soft
            } else if insp_hov {
                pal.btn_hover
            } else {
                pal.btn_bg
            },
        );
        stroke_round_rect(
            surf,
            r_insp.x,
            r_insp.y,
            r_insp.w,
            r_insp.h,
            fp_rad,
            b1,
            if ui.show_inspector { pal.accent_border } else { pal.hairline },
        );
        icons.draw(
            surf,
            Glyph::Pane,
            r_insp.x + s(9, scale),
            r_insp.y + (r_insp.h - ico14) / 2,
            ico14,
            pal,
            true,
        );
        surf.draw_text(
            text,
            r_insp.x + s(9, scale) + ico14 + s(5, scale),
            r_insp.y + (r_insp.h + s(8, scale)) / 2,
            r_insp.x + r_insp.w - s(6, scale),
            insp_lbl,
            11.5,
            scale,
            FontRole::UiRegular,
            if ui.show_inspector { pal.accent } else { pal.text_secondary },
        );

        let info_right = r_insp.x - s(12, scale);
        if info_right > fx + s(70, scale) {
            let info_txt = if let Some(err) = scope_error {
                format!("Read error: {err}")
            } else if rows.len() == scope_total {
                format!("{} services", rows.len())
            } else {
                format!("Showing {} of {}", rows.len(), scope_total)
            };
            let itw = text.measure_width(&info_txt, 11.5, scale, FontRole::UiRegular);
            let ix = (info_right - itw).max(fx + s(8, scale));
            draw_ellipsized(
                surf,
                text,
                ix,
                fp_y + (fp_h + s(8, scale)) / 2,
                info_right - ix,
                &info_txt,
                11.5,
                scale,
                FontRole::UiRegular,
                if scope_error.is_some() {
                    pal.crimson
                } else {
                    pal.text_muted
                },
            );
        }
    } else {
        // Embedded compact top bar (Computer Management slot)
        let ctrl_h = s(28, scale);
        let ctrl_y = (top_bar_h - b1 - ctrl_h) / 2;
        let fp_rad = ctrl_h / 2;
        let mut fx = pad;
        let ico14 = s(14, scale);

        let all_active = ui.status_filter == StatusFilter::All && ui.scope_filter == ScopeFilter::All;
        let all_w = draw_badge_pill(
            surf,
            text,
            fx,
            ctrl_y,
            ctrl_h,
            fp_rad,
            "All",
            if all_active { pal.on_accent } else { pal.text_secondary },
            if all_active { pal.accent } else { pal.btn_bg },
            if all_active { None } else { Some(pal.hairline) },
            11.5,
            FontRole::UiRegular,
            scale,
        );
        layout.filter_all_rect = Rect::new(fx, ctrl_y, all_w, ctrl_h);
        fx += all_w + s(6, scale);

        for (sf, lbl, col, bg_on, bdr_on) in [
            (StatusFilter::Running, "Running", pal.emerald, pal.emerald_bg, pal.emerald_border),
            (StatusFilter::Failed, "Failed", pal.crimson, pal.crimson_bg, pal.crimson_border),
            (StatusFilter::Stopped, "Stopped", pal.muted_pill_text, pal.muted_pill_bg, pal.border_strong),
        ] {
            let active = ui.status_filter == sf;
            let pw = draw_status_pill(
                surf,
                text,
                fx,
                ctrl_y,
                ctrl_h,
                s(110, scale),
                lbl,
                if active { col } else { pal.text_secondary },
                if active { bg_on } else { pal.btn_bg },
                if active { bdr_on } else { pal.hairline },
                scale,
            );
            layout.status_pills.push((sf, Rect::new(fx, ctrl_y, pw, ctrl_h)));
            fx += pw + s(6, scale);
        }

        // Right-aligned Refresh + Search
        let mut rx = w - pad;
        let ref_w = ctrl_h;
        rx -= ref_w;
        let r_ref = Rect::new(rx, ctrl_y, ref_w, ctrl_h);
        layout.refresh_rect = r_ref;
        fill_round_rect(surf, r_ref.x, r_ref.y, r_ref.w, r_ref.h, s(6, scale), pal.btn_bg);
        stroke_round_rect(surf, r_ref.x, r_ref.y, r_ref.w, r_ref.h, s(6, scale), b1, pal.hairline);
        icons.draw(
            surf,
            Glyph::Refresh,
            r_ref.x + (r_ref.w - ico14) / 2,
            r_ref.y + (r_ref.h - ico14) / 2,
            ico14,
            pal,
            true,
        );
        rx -= s(8, scale);

        let sw = (rx - fx - s(8, scale)).clamp(s(120, scale), s(240, scale));
        if rx - sw >= fx + s(6, scale) {
            let sr = Rect::new(rx - sw, ctrl_y, sw, ctrl_h);
            layout.search_rect = sr;
            let s_foc = ui.focus == FocusPane::Search;
            fill_round_rect(surf, sr.x, sr.y, sr.w, sr.h, s(7, scale), pal.input_bg);
            stroke_round_rect(
                surf,
                sr.x,
                sr.y,
                sr.w,
                sr.h,
                s(7, scale),
                if s_foc { s(2, scale).max(2) } else { b1 },
                if s_foc { pal.accent } else { pal.hairline },
            );
            let txt = if ui.search_query.is_empty() {
                "Search services..."
            } else {
                &ui.search_query
            };
            draw_ellipsized(
                surf,
                text,
                sr.x + s(9, scale),
                sr.y + (sr.h + s(8, scale)) / 2,
                sr.w - s(18, scale),
                txt,
                11.5,
                scale,
                FontRole::UiRegular,
                if ui.search_query.is_empty() {
                    pal.text_muted
                } else {
                    pal.text
                },
            );
        }
    }

    // ================================================================ 2. Main Split Workspace
    let ws_x = pad;
    let ws_y = top_bar_h + s(12, scale);
    let ws_w = (w - pad * 2).max(s(280, scale));
    let ws_h = (h - ws_y - s(12, scale)).max(s(160, scale));
    let gap = s(12, scale);
    let card_rad = s(8, scale);

    let insp_w = if ui.show_inspector && ws_w >= s(540, scale) {
        s(ui.inspector_w_logical, scale).clamp(s(260, scale), (ws_w * 42 / 100).max(s(260, scale)))
    } else {
        0
    };
    let tbl_w = if insp_w > 0 {
        (ws_w - insp_w - gap).max(s(240, scale))
    } else {
        ws_w
    };
    let tbl_x = ws_x;
    let insp_x = tbl_x + tbl_w + gap;

    if insp_w > 0 {
        layout.splitter_rect = Rect::new(tbl_x + tbl_w, ws_y, gap, ws_h);
    }

    // ================================================================ 2A. Sleek Service Table Card
    fill_round_rect(surf, tbl_x, ws_y, tbl_w, ws_h, card_rad, pal.card);

    let hdr_h = s(32, scale);
    let row_h = s(ROW_H_LOGICAL, scale).max(28);
    let sb_w = s(10, scale);
    let need_v = (rows.len() as i32 * row_h) > (ws_h - hdr_h - s(4, scale));
    let vp_w = if need_v { tbl_w - sb_w - s(4, scale) } else { tbl_w - b1 * 2 };
    let vp_x = tbl_x + b1;
    let vp_y = ws_y + hdr_h;
    let vp_h = (ws_h - hdr_h - s(4, scale)).max(row_h);

    let max_scroll_y = ((rows.len() as i32 * row_h) - vp_h).max(0);
    ui.scroll_y = ui.scroll_y.clamp(0, max_scroll_y);
    layout.table_body_rect = Rect::new(vp_x, vp_y, vp_w, vp_h);

    // Responsive column widths (Status | Service | Scope | Startup)
    let show_scope = vp_w >= s(360, scale);
    let show_startup = vp_w >= s(440, scale);
    let c_status_w = if vp_w >= s(520, scale) { s(102, scale) } else { s(88, scale) };
    let c_scope_w = if show_scope { s(74, scale) } else { 0 };
    let c_startup_w = if show_startup { s(104, scale) } else { 0 };
    let c_service_w = (vp_w - c_status_w - c_scope_w - c_startup_w).max(s(120, scale));

    let cols: &[(usize, &str, i32)] = &[
        (0, "Status", c_status_w),
        (1, "Service", c_service_w),
        (2, "Scope", c_scope_w),
        (3, "Startup", c_startup_w),
    ];

    // Table Header Bar
    surf.fill_rect(tbl_x + b1, ws_y + b1, tbl_w - b1 * 2, hdr_h - b1, pal.card_elevated);
    surf.fill_rect(tbl_x + b1, ws_y + hdr_h - b1, tbl_w - b1 * 2, b1, pal.hairline);

    let mut cx = vp_x;
    for &(ci, cname, cw) in cols {
        if cw <= 0 {
            continue;
        }
        let hr = Rect::new(cx, ws_y + b1, cw, hdr_h - b1 * 2);
        layout.col_headers.push((ci, hr));
        if ui.hover == HitTarget::ColHeader(ci) {
            surf.fill_rect(hr.x, hr.y, hr.w, hr.h, pal.row_hover);
        }
        let tx = cx + s(12, scale);
        let tw = draw_ellipsized(
            surf,
            text,
            tx,
            ws_y + (hdr_h + s(8, scale)) / 2,
            (cw - s(24, scale)).max(12),
            cname,
            11.0,
            scale,
            FontRole::UiBold,
            if ui.sort_col == ci { pal.text } else { pal.text_secondary },
        );
        if ui.sort_col == ci {
            let tri = if ui.sort_asc { "▾" } else { "▴" };
            surf.draw_text(
                text,
                tx + tw + s(4, scale),
                ws_y + (hdr_h + s(7, scale)) / 2,
                cx + cw - s(4, scale),
                tri,
                10.0,
                scale,
                FontRole::UiRegular,
                pal.accent,
            );
        }
        cx += cw;
    }

    // Table Rows or Empty State
    let row_sep = mix_rgb(pal.card, pal.hairline, 60, 100);
    if rows.is_empty() {
        let mid_y = vp_y + vp_h / 2 - s(16, scale);
        let msg = "No services match the current filter.";
        let mw = text.measure_width(msg, 12.5, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            vp_x + (vp_w - mw) / 2,
            mid_y,
            vp_x + vp_w - s(10, scale),
            msg,
            12.5,
            scale,
            FontRole::UiRegular,
            pal.text_muted,
        );
        let reset_lbl = "Reset filters";
        let rw = text.measure_width(reset_lbl, 11.5, scale, FontRole::UiBold) + s(24, scale);
        let rh = s(28, scale);
        let rx = vp_x + (vp_w - rw) / 2;
        let ry = mid_y + s(16, scale);
        let rr = Rect::new(rx, ry, rw, rh);
        layout.reset_filters_rect = rr;
        let hov = ui.hover == HitTarget::ResetFilters;
        fill_round_rect(
            surf,
            rr.x,
            rr.y,
            rr.w,
            rr.h,
            rh / 2,
            if hov { pal.accent } else { pal.accent_soft },
        );
        stroke_round_rect(surf, rr.x, rr.y, rr.w, rr.h, rh / 2, b1, pal.accent_border);
        surf.draw_text(
            text,
            rr.x + s(12, scale),
            rr.y + (rr.h + s(8, scale)) / 2,
            rr.x + rr.w - s(6, scale),
            reset_lbl,
            11.5,
            scale,
            FontRole::UiBold,
            if hov { pal.on_accent } else { pal.accent },
        );
    } else {
        let first_row = (ui.scroll_y / row_h).max(0) as usize;
        let vis_rows = (vp_h / row_h + 2) as usize;
        let accent_bar_w = s(3, scale).max(3);
        let ico12 = s(12, scale);
        // Rows cut by the viewport edge are painted whole, then the header above and the
        // card edge below are put back, so a half-scrolled row shows clipped content instead
        // of an empty strip.
        let band_above = save_band(surf, tbl_x, vp_y - row_h, tbl_w, row_h);
        let band_below = save_band(surf, tbl_x, vp_y + vp_h, tbl_w, row_h);

        for idx in first_row..(first_row + vis_rows).min(rows.len()) {
            let sv = rows[idx];
            let ry = vp_y + (idx as i32 * row_h) - ui.scroll_y;
            if ry + row_h <= vp_y || ry >= vp_y + vp_h {
                continue;
            }
            let vis_top = ry.max(vp_y);
            let vis_bot = (ry + row_h).min(vp_y + vp_h);
            let rr = Rect::new(vp_x, vis_top, vp_w, (vis_bot - vis_top).max(0));
            layout.row_rects.push((idx, rr));

            let selected = ui.selected_id.as_deref() == Some(sv.id().as_str());
            let hov = ui.hover == HitTarget::TableRow(idx);

            if selected {
                surf.fill_rect(rr.x, rr.y, rr.w, rr.h, pal.row_selected);
                surf.fill_rect(rr.x, rr.y, accent_bar_w, rr.h, pal.accent);
            } else if hov {
                surf.fill_rect(rr.x, rr.y, rr.w, rr.h, pal.row_hover);
            }

            // Bottom subtle row hairline
            if ry + row_h - b1 >= vp_y && ry + row_h <= vp_y + vp_h {
                surf.fill_rect(vp_x + s(10, scale), ry + row_h - b1, vp_w - s(20, scale), b1, row_sep);
            }

            let mut rx = vp_x;

            // Col 0: Colored status dot + pill
            {
                let (st_lbl, st_fg, st_bg, st_bdr) = status_visuals(sv, pal);
                let ph = s(21, scale);
                let py = ry + (row_h - ph) / 2;
                draw_status_pill(
                    surf,
                    text,
                    rx + s(10, scale),
                    py,
                    ph,
                    c_status_w - s(14, scale),
                    st_lbl,
                    st_fg,
                    st_bg,
                    st_bdr,
                    scale,
                );
                rx += c_status_w;
            }

            // Col 1: Bold service display name + subtle unit name (`sshd.service`)
            {
                let mut tx = rx + s(8, scale);
                let right_lim = rx + c_service_w - s(8, scale);
                if sv.protected.is_some() || !sv.blocks.is_empty() {
                    icons.draw(surf, Glyph::Shield, tx, ry + s(4, scale), ico12, pal, true);
                    tx += ico12 + s(5, scale);
                }
                draw_ellipsized(
                    surf,
                    text,
                    tx,
                    ry + s(14, scale),
                    (right_lim - tx).max(16),
                    &sv.display,
                    11.5,
                    scale,
                    FontRole::UiBold,
                    pal.text,
                );
                let sub_txt = if !sv.long_desc.is_empty() && c_service_w >= s(260, scale) {
                    format!("{}  ·  {}", sv.name, sv.long_desc)
                } else {
                    sv.name.clone()
                };
                draw_ellipsized(
                    surf,
                    text,
                    rx + s(8, scale),
                    ry + s(27, scale),
                    (right_lim - (rx + s(8, scale))).max(16),
                    &sub_txt,
                    10.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_muted,
                );
                rx += c_service_w;
            }

            // Col 2: Scope pill (`System` / `User`)
            if show_scope {
                let ph = s(20, scale);
                let py = ry + (row_h - ph) / 2;
                let (lbl, fg, bg) = match sv.scope {
                    Scope::System => ("System", pal.scope_sys_text, pal.scope_sys_bg),
                    Scope::User => ("User", pal.scope_usr_text, pal.scope_usr_bg),
                };
                draw_badge_pill(
                    surf,
                    text,
                    rx + s(8, scale),
                    py,
                    ph,
                    ph / 2,
                    lbl,
                    fg,
                    bg,
                    None,
                    10.5,
                    FontRole::UiBold,
                    scale,
                );
                rx += c_scope_w;
            }

            // Col 3: Startup type badge (`Automatic` / `Manual` / `Disabled`)
            if show_startup {
                let ph = s(20, scale);
                let py = ry + (row_h - ph) / 2;
                let base = sv.startup_base();
                let (fg, bg, bdr) = match base {
                    "Automatic" => (pal.accent, pal.accent_soft, Some(pal.accent_border)),
                    "Disabled" => (pal.crimson, pal.crimson_bg, Some(pal.crimson_border)),
                    _ => (pal.text_secondary, pal.muted_pill_bg, Some(pal.hairline)),
                };
                draw_badge_pill(
                    surf,
                    text,
                    rx + s(8, scale),
                    py,
                    ph,
                    s(5, scale),
                    base,
                    fg,
                    bg,
                    bdr,
                    10.5,
                    FontRole::UiRegular,
                    scale,
                );
            }
        }
        if let Some(b) = band_above {
            restore_band(surf, &b);
        }
        if let Some(b) = band_below {
            restore_band(surf, &b);
        }
    }

    // Slim rounded vertical scrollbar
    if need_v {
        let vt = Rect::new(
            tbl_x + tbl_w - sb_w - s(2, scale),
            vp_y + s(3, scale),
            sb_w,
            vp_h - s(6, scale),
        );
        let total_h = (rows.len() as i32 * row_h).max(1);
        let min_hit_w = (14.0 * scale).round() as i32;
        if let Some(sb) = VScrollbar::compute(
            vt.x,
            vt.y,
            vt.w,
            vt.h,
            vp_h,
            total_h,
            ui.scroll_y,
            s(28, scale),
            min_hit_w,
        ) {
            layout.vscroll = Some(sb);
            layout.vscroll_track = vt;
            fill_round_rect(surf, vt.x, vt.y, vt.w, vt.h, vt.w / 2, pal.scroll_track);
            let th = Rect::new(
                vt.x + s(2, scale),
                sb.thumb_y,
                (vt.w - s(4, scale)).max(4),
                sb.thumb_h,
            );
            layout.vscroll_thumb = th;
            let active = ui.vscroll_dragging
                || matches!(ui.hover, HitTarget::VScrollThumb | HitTarget::VScrollTrack);
            let col = if active {
                pal.scroll_thumb_hover
            } else {
                pal.scroll_thumb
            };
            fill_round_rect(surf, th.x, th.y, th.w, th.h, th.w / 2, col);
        }
    }

    // Crisp outer border of table card (drawn last so corners look razor-clean!)
    stroke_round_rect(surf, tbl_x, ws_y, tbl_w, ws_h, card_rad, b1, pal.hairline);

    // ================================================================ 2B. Right-Hand Inspector Card
    if insp_w > 0 {
        let ir = Rect::new(insp_x, ws_y, insp_w, ws_h);
        fill_round_rect(surf, ir.x, ir.y, ir.w, ir.h, card_rad, pal.card);

        let ip = s(14, scale);
        let ix = ir.x + ip;
        let iw = (ir.w - ip * 2).max(s(120, scale));
        let mut iy = ir.y + ip;
        let max_y = ir.y + ir.h - ip;

        if let Some(sv) = selected_svc {
            let al = sv.allowed();

            // 1. Service Display Title (bold 14.5 lpx, max 2 lines)
            let title_lines = clamp_lines(
                wrap_text(text, &sv.display, iw, 14.5, scale, FontRole::UiBold),
                2,
            );
            for line in title_lines.iter() {
                if iy + s(18, scale) > max_y {
                    break;
                }
                draw_ellipsized(
                    surf,
                    text,
                    ix,
                    iy + s(13, scale),
                    iw,
                    line,
                    14.5,
                    scale,
                    FontRole::UiBold,
                    pal.text,
                );
                iy += s(19, scale);
            }
            iy += s(4, scale);

            // 2. Unit Name chip (clickable to copy!) + Scope Pill + Live Status Badge
            let row_h_meta = s(22, scale);
            let unit_copied = ui.copied_active("unit");
            let unit_lbl = if unit_copied {
                "Copied!".to_string()
            } else {
                sv.name.clone()
            };
            let ico12 = s(12, scale);
            let max_unit_w = (iw - s(10, scale)).max(s(80, scale));
            let u_tw = text.measure_width(&unit_lbl, 10.5, scale, FontRole::Mono);
            let u_pw = (u_tw + ico12 + s(18, scale)).min(max_unit_w);
            let r_unit = Rect::new(ix, iy, u_pw, row_h_meta);
            layout.inspector_copy_unit = r_unit;
            let u_hov = ui.hover == HitTarget::InspectorCopyUnit;
            fill_round_rect(
                surf,
                r_unit.x,
                r_unit.y,
                r_unit.w,
                r_unit.h,
                s(5, scale),
                if unit_copied {
                    pal.emerald_bg
                } else if u_hov {
                    pal.btn_hover
                } else {
                    pal.input_bg
                },
            );
            stroke_round_rect(
                surf,
                r_unit.x,
                r_unit.y,
                r_unit.w,
                r_unit.h,
                s(5, scale),
                b1,
                if unit_copied { pal.emerald_border } else { pal.hairline },
            );
            draw_ellipsized(
                surf,
                text,
                r_unit.x + s(7, scale),
                r_unit.y + (r_unit.h + s(7, scale)) / 2,
                r_unit.w - ico12 - s(16, scale),
                &unit_lbl,
                10.5,
                scale,
                FontRole::Mono,
                if unit_copied { pal.emerald } else { pal.text_secondary },
            );
            icons.draw(
                surf,
                Glyph::Copy,
                r_unit.x + r_unit.w - ico12 - s(5, scale),
                r_unit.y + (r_unit.h - ico12) / 2,
                ico12,
                pal,
                true,
            );
            iy += row_h_meta + s(8, scale);

            // Live status badge + Scope badge + PID / Memory chips
            let mut bx = ix;
            let (st_lbl, st_fg, st_bg, st_bdr) = status_visuals(sv, pal);
            let st_w = draw_status_pill(surf, text, bx, iy, row_h_meta, iw, st_lbl, st_fg, st_bg, st_bdr, scale);
            bx += st_w + s(6, scale);

            let (sc_lbl, sc_fg, sc_bg) = match sv.scope {
                Scope::System => ("System", pal.scope_sys_text, pal.scope_sys_bg),
                Scope::User => ("User", pal.scope_usr_text, pal.scope_usr_bg),
            };
            let sc_w = draw_badge_pill(
                surf,
                text,
                bx,
                iy,
                row_h_meta,
                row_h_meta / 2,
                sc_lbl,
                sc_fg,
                sc_bg,
                None,
                10.5,
                FontRole::UiBold,
                scale,
            );
            bx += sc_w + s(6, scale);

            if sv.main_pid > 0 {
                let pid_lbl = format!("PID {}", sv.main_pid);
                let pid_need = text.measure_width(&pid_lbl, 10.5, scale, FontRole::Mono) + s(14, scale);
                if bx + pid_need <= ix + iw {
                    draw_badge_pill(
                        surf,
                        text,
                        bx,
                        iy,
                        row_h_meta,
                        s(5, scale),
                        &pid_lbl,
                        pal.text_secondary,
                        pal.muted_pill_bg,
                        Some(pal.hairline),
                        10.5,
                        FontRole::Mono,
                        scale,
                    );
                }
            }
            iy += row_h_meta + s(6, scale);

            // Secondary telemetry line (Memory, Log On As, Restarts / Exit status)
            let mut meta_parts: Vec<String> = Vec::new();
            if let Some(mem) = sv.memory_display() {
                meta_parts.push(format!("Mem {mem}"));
            }
            meta_parts.push(format!("Log on: {}", sv.logon()));
            if sv.n_restarts > 0 {
                meta_parts.push(format!("Restarts: {}", sv.n_restarts));
            }
            if sv.active == "failed" && sv.exec_main_status != 0 {
                meta_parts.push(format!("Exit: {}", sv.exec_main_status));
            }
            let meta_line = meta_parts.join("  ·  ");
            draw_ellipsized(
                surf,
                text,
                ix,
                iy + s(11, scale),
                iw,
                &meta_line,
                10.5,
                scale,
                FontRole::UiRegular,
                pal.text_muted,
            );
            iy += s(18, scale);

            // 3. Full Description (compact wrapped 2–3 lines)
            let mut desc_parts: Vec<String> = Vec::new();
            if !sv.long_desc.is_empty() {
                desc_parts.push(sv.long_desc.clone());
            }
            if !sv.description.is_empty() && sv.description != sv.display {
                desc_parts.push(sv.description.clone());
            }
            if !sv.package.is_empty() {
                desc_parts.push(format!("Package: {}", sv.package));
            }
            let desc_text = if desc_parts.is_empty() {
                "No additional description provided by this unit.".to_string()
            } else {
                desc_parts.join(" — ")
            };
            let dlines = wrap_text(text, &desc_text, iw, 11.5, scale, FontRole::UiRegular);
            let max_desc_lines = if sv.protected.is_some() || !sv.blocks.is_empty() { 2 } else { 3 };
            for line in dlines.iter().take(max_desc_lines) {
                if iy + s(15, scale) > max_y {
                    break;
                }
                surf.draw_text(
                    text,
                    ix,
                    iy + s(11, scale),
                    ix + iw,
                    line,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.text_secondary,
                );
                iy += s(15, scale);
            }
            iy += s(8, scale);

            // 4. Safety / Protection Callout (if protected or hard-blocked)
            if (sv.protected.is_some() || !sv.blocks.is_empty()) && iy + s(40, scale) < max_y {
                let is_blocked = !sv.blocks.is_empty();
                let banner_txt = if is_blocked {
                    let ks: Vec<&str> = sv.blocks.keys().map(|k| k.as_str()).collect();
                    let extra = sv.protected.as_deref().unwrap_or("critical session service");
                    format!("Protected ({} blocked): {extra}.", ks.join("/"))
                } else {
                    format!("Caution: {}.", sv.protected.as_deref().unwrap_or(""))
                };
                // Up to 3 lines when the drawer has room (the full reason of a protected
                // service used to be cut after 2 lines), else 2 with "…".
                let max_b = if iy + s(3 * 14 + 12 + 120, scale) < max_y { 3 } else { 2 };
                let blines = clamp_lines(
                    wrap_text(text, &banner_txt, iw - s(34, scale), 10.5, scale, FontRole::UiRegular),
                    max_b,
                );
                let show_b = blines.len().clamp(1, max_b);
                let bh = show_b as i32 * s(14, scale) + s(12, scale);
                let (bg, bdr, fg, glyph) = if is_blocked {
                    (pal.crimson_bg, pal.crimson_border, pal.crimson, Glyph::Blocked)
                } else {
                    (pal.amber_bg, pal.amber_border, pal.amber, Glyph::Shield)
                };
                fill_round_rect(surf, ix, iy, iw, bh, s(6, scale), bg);
                stroke_round_rect(surf, ix, iy, iw, bh, s(6, scale), b1, bdr);
                icons.draw(surf, glyph, ix + s(8, scale), iy + s(7, scale), s(14, scale), pal, true);
                for (li, line) in blines.iter().take(show_b).enumerate() {
                    draw_ellipsized(
                        surf,
                        text,
                        ix + s(27, scale),
                        iy + s(16, scale) + li as i32 * s(14, scale),
                        iw - s(34, scale),
                        line,
                        10.5,
                        scale,
                        FontRole::UiRegular,
                        fg,
                    );
                }
                iy += bh + s(10, scale);
            }

            // Divider
            surf.fill_rect(ix, iy, iw, b1, pal.hairline);
            iy += s(10, scale);

            // 5. Prominent Modern Action Pills (2x2 grid)
            let act_gap = s(8, scale);
            let act_w = (iw - act_gap) / 2;
            let act_h = s(30, scale);
            let act_rad = s(6, scale);
            let ico13 = s(13, scale);

            let primary_key = if sv.paused() { "resume" } else { "start" };
            let primary_lbl = if sv.paused() { "Resume" } else { "Start" };
            let primary_glyph = if sv.paused() { Glyph::Resume } else { Glyph::Start };

            let act_grid: [(&'static str, &str, Glyph, bool, u8); 4] = [
                (primary_key, primary_lbl, primary_glyph, al[primary_key].0, 0), // 0 = emerald solid
                ("stop", "Stop", Glyph::Stop, al["stop"].0, 1),                 // 1 = crimson outline
                ("restart", "Restart", Glyph::Restart, al["restart"].0, 2),     // 2 = accent outline
                ("properties", "Properties", Glyph::Properties, true, 3),       // 3 = neutral card
            ];

            for (idx, &(key, lbl, glyph, enabled, style)) in act_grid.iter().enumerate() {
                let col = (idx % 2) as i32;
                let row = (idx / 2) as i32;
                let bx = ix + col * (act_w + act_gap);
                let by = iy + row * (act_h + act_gap);
                if by + act_h > max_y {
                    continue;
                }
                let br = Rect::new(bx, by, act_w, act_h);
                layout.inspector_actions.push((key, br, enabled));
                let hov = enabled && ui.hover == HitTarget::InspectorAction(key);

                let (bg, bdr, fg) = if !enabled {
                    (pal.input_bg, pal.hairline, pal.text_muted)
                } else {
                    match style {
                        0 => {
                            let solid = if pal.light { (0x16, 0xa3, 0x4a) } else { (0x15, 0x80, 0x3d) };
                            let solid_hov = if pal.light { (0x15, 0x80, 0x3d) } else { (0x16, 0xa3, 0x4a) };
                            (if hov { solid_hov } else { solid }, solid, ON_STATUS)
                        }
                        1 => (
                            if hov { pal.crimson_bg } else { pal.card_elevated },
                            if hov { pal.crimson } else { pal.crimson_border },
                            pal.crimson,
                        ),
                        2 => (
                            if hov { pal.accent_soft } else { pal.card_elevated },
                            if hov { pal.accent } else { pal.accent_border },
                            pal.accent,
                        ),
                        _ => (
                            if hov { pal.btn_hover } else { pal.btn_bg },
                            if hov { pal.border_strong } else { pal.hairline },
                            pal.text,
                        ),
                    }
                };
                fill_round_rect(surf, br.x, br.y, br.w, br.h, act_rad, bg);
                stroke_round_rect(surf, br.x, br.y, br.w, br.h, act_rad, b1, bdr);

                let tw = text.measure_width(lbl, 11.5, scale, FontRole::UiBold);
                let content_w = ico13 + s(6, scale) + tw;
                let cx = br.x + ((br.w - content_w) / 2).max(s(6, scale));
                icons.draw(surf, glyph, cx, br.y + (br.h - ico13) / 2, ico13, pal, enabled);
                draw_ellipsized(
                    surf,
                    text,
                    cx + ico13 + s(6, scale),
                    br.y + (br.h + s(8, scale)) / 2,
                    (br.x + br.w - s(6, scale) - (cx + ico13 + s(6, scale))).max(10),
                    lbl,
                    11.5,
                    scale,
                    FontRole::UiBold,
                    fg,
                );
            }
            iy += act_h * 2 + act_gap + s(12, scale);

            // 6. Startup Type Segmented Selector
            if iy + s(50, scale) <= max_y {
                surf.draw_text(
                    text,
                    ix,
                    iy + s(10, scale),
                    ix + iw,
                    "STARTUP TYPE",
                    10.0,
                    scale,
                    FontRole::UiBold,
                    pal.text_muted,
                );
                let fs_txt = if sv.file_state.is_empty() {
                    "transient"
                } else {
                    sv.file_state.as_str()
                };
                let fstw = text.measure_width(fs_txt, 10.0, scale, FontRole::Mono);
                surf.draw_text(
                    text,
                    ix + iw - fstw,
                    iy + s(10, scale),
                    ix + iw,
                    fs_txt,
                    10.0,
                    scale,
                    FontRole::Mono,
                    pal.text_muted,
                );
                iy += s(16, scale);

                let seg_h = s(28, scale);
                let seg_pad = s(2, scale);
                fill_round_rect(surf, ix, iy, iw, seg_h, s(7, scale), pal.input_bg);
                stroke_round_rect(surf, ix, iy, iw, seg_h, s(7, scale), b1, pal.hairline);

                let choices = sv.startup_choices();
                let st_allowed = al["startup"].0;
                let cur_base = sv.startup_base();
                let seg_w = (iw - seg_pad * 2) / 3;
                let seg_names: [&'static str; 3] = ["Automatic", "Manual", "Disabled"];

                for (si, &kind) in seg_names.iter().enumerate() {
                    let sx = ix + seg_pad + si as i32 * seg_w;
                    let sw = if si == 2 {
                        ix + iw - seg_pad - sx
                    } else {
                        seg_w
                    };
                    let sr = Rect::new(sx, iy + seg_pad, sw, seg_h - seg_pad * 2);
                    let active = cur_base == kind;
                    let enabled = st_allowed && choices.get(kind).map(|(ok, _)| *ok).unwrap_or(false);
                    layout.inspector_startup_segs.push((kind, sr, enabled));
                    let hov = enabled && !active && ui.hover == HitTarget::InspectorStartup(kind);

                    if active {
                        let fill = if kind == "Disabled" {
                            pal.crimson
                        } else {
                            pal.accent
                        };
                        fill_round_rect(surf, sr.x, sr.y, sr.w, sr.h, s(5, scale), fill);
                    } else if hov {
                        fill_round_rect(surf, sr.x, sr.y, sr.w, sr.h, s(5, scale), pal.btn_hover);
                    }

                    let fg = if active {
                        if kind == "Disabled" { ON_STATUS } else { pal.on_accent }
                    } else if !enabled {
                        pal.text_muted
                    } else {
                        pal.text_secondary
                    };
                    let tw = text.measure_width(kind, 11.0, scale, if active { FontRole::UiBold } else { FontRole::UiRegular });
                    draw_ellipsized(
                        surf,
                        text,
                        sr.x + ((sr.w - tw) / 2).max(s(4, scale)),
                        sr.y + (sr.h + s(8, scale)) / 2,
                        sr.w - s(6, scale),
                        kind,
                        11.0,
                        scale,
                        if active { FontRole::UiBold } else { FontRole::UiRegular },
                        fg,
                    );
                }
                iy += seg_h + s(12, scale);
            }

            // 7. Recent Journal Logs Preview Box (fills remaining height!)
            if iy + s(64, scale) <= max_y {
                let hdr_row_h = s(20, scale);
                surf.draw_text(
                    text,
                    ix,
                    iy + s(13, scale),
                    ix + iw - s(76, scale),
                    "RECENT JOURNAL LOGS",
                    10.0,
                    scale,
                    FontRole::UiBold,
                    pal.text_muted,
                );

                // Refresh logs mini button + Copy logs mini pill
                let mini_h = s(20, scale);
                let ref_r = Rect::new(ix + iw - mini_h, iy, mini_h, mini_h);
                layout.inspector_refresh_logs = ref_r;
                if ui.hover == HitTarget::InspectorRefreshLogs {
                    fill_round_rect(surf, ref_r.x, ref_r.y, ref_r.w, ref_r.h, s(4, scale), pal.btn_hover);
                }
                icons.draw(
                    surf,
                    Glyph::Refresh,
                    ref_r.x + (ref_r.w - ico12) / 2,
                    ref_r.y + (ref_r.h - ico12) / 2,
                    ico12,
                    pal,
                    true,
                );

                let logs_copied = ui.copied_active("logs");
                let cp_lbl = if logs_copied { "Copied" } else { "Copy" };
                let cp_tw = text.measure_width(cp_lbl, 10.0, scale, FontRole::UiRegular);
                let cp_w = ico12 + s(4, scale) + cp_tw + s(10, scale);
                let cp_r = Rect::new(ref_r.x - s(4, scale) - cp_w, iy, cp_w, mini_h);
                layout.inspector_copy_logs = cp_r;
                let cp_hov = ui.hover == HitTarget::InspectorCopyLogs;
                fill_round_rect(
                    surf,
                    cp_r.x,
                    cp_r.y,
                    cp_r.w,
                    cp_r.h,
                    s(4, scale),
                    if logs_copied {
                        pal.emerald_bg
                    } else if cp_hov {
                        pal.btn_hover
                    } else {
                        pal.btn_bg
                    },
                );
                icons.draw(surf, Glyph::Copy, cp_r.x + s(5, scale), cp_r.y + (cp_r.h - ico12) / 2, ico12, pal, true);
                surf.draw_text(
                    text,
                    cp_r.x + s(5, scale) + ico12 + s(4, scale),
                    cp_r.y + (cp_r.h + s(7, scale)) / 2,
                    cp_r.x + cp_r.w - s(3, scale),
                    cp_lbl,
                    10.0,
                    scale,
                    FontRole::UiRegular,
                    if logs_copied { pal.emerald } else { pal.text_secondary },
                );

                iy += hdr_row_h + s(6, scale);

                let log_h = (max_y - iy).max(s(46, scale));
                let log_r = Rect::new(ix, iy, iw, log_h);
                layout.inspector_logs_box = log_r;
                fill_round_rect(surf, log_r.x, log_r.y, log_r.w, log_r.h, s(6, scale), pal.code_bg);
                stroke_round_rect(surf, log_r.x, log_r.y, log_r.w, log_r.h, s(6, scale), b1, pal.hairline);

                let lp = s(8, scale);
                let lh = s(14, scale);
                let max_lines = ((log_h - lp * 2) / lh).max(1) as usize;
                let lx = log_r.x + lp;
                let lw = (log_r.w - lp * 2).max(20);

                if ui.journal.loading && ui.journal.unit_id == sv.id() {
                    draw_ellipsized(
                        surf,
                        text,
                        lx,
                        log_r.y + lp + s(11, scale),
                        lw,
                        "Loading recent journal logs...",
                        10.0,
                        scale,
                        FontRole::Mono,
                        pal.text_muted,
                    );
                } else if ui.journal.dry_run {
                    let note = wrap_text(
                        text,
                        "Journal preview is paused in dry-run / test mode.",
                        lw,
                        10.0,
                        scale,
                        FontRole::Mono,
                    );
                    for (li, line) in note.iter().take(max_lines).enumerate() {
                        surf.draw_text(
                            text,
                            lx,
                            log_r.y + lp + s(11, scale) + li as i32 * lh,
                            lx + lw,
                            line,
                            10.0,
                            scale,
                            FontRole::Mono,
                            pal.text_muted,
                        );
                    }
                } else if ui.journal.lines.is_empty() {
                    draw_ellipsized(
                        surf,
                        text,
                        lx,
                        log_r.y + lp + s(11, scale),
                        lw,
                        "No recent journal entries.",
                        10.0,
                        scale,
                        FontRole::Mono,
                        pal.text_muted,
                    );
                } else {
                    let max_sc = ui.journal.lines.len().saturating_sub(max_lines) as i32;
                    ui.journal.scroll = ui.journal.scroll.clamp(0, max_sc);
                    let log_sb_w = s(8, scale);
                    let text_w = if max_sc > 0 {
                        (lw - log_sb_w - s(4, scale)).max(s(40, scale))
                    } else {
                        lw
                    };
                    let start = ui.journal.scroll as usize;
                    for (li, line) in ui.journal.lines.iter().skip(start).take(max_lines).enumerate() {
                        let low = line.to_ascii_lowercase();
                        let col = if low.contains("error")
                            || low.contains("failed")
                            || low.contains("fatal")
                            || low.contains("crit")
                        {
                            pal.code_err
                        } else if low.contains("warn") {
                            pal.code_warn
                        } else {
                            pal.code_text
                        };
                        draw_ellipsized(
                            surf,
                            text,
                            lx,
                            log_r.y + lp + s(11, scale) + li as i32 * lh,
                            text_w,
                            line,
                            9.8,
                            scale,
                            FontRole::Mono,
                            col,
                        );
                    }
                    if max_sc > 0 {
                        let min_hit_w = (14.0 * scale).round() as i32;
                        if let Some(sb) = VScrollbar::from_counts(
                            log_r.x + log_r.w - log_sb_w - s(2, scale),
                            log_r.y + s(4, scale),
                            log_sb_w,
                            (log_r.h - s(8, scale)).max(1),
                            max_lines as i32,
                            ui.journal.lines.len() as i32,
                            ui.journal.scroll,
                            s(20, scale),
                            min_hit_w,
                        ) {
                            layout.log_vscroll = Some(sb);
                            fill_round_rect(
                                surf,
                                sb.track_x,
                                sb.track_y,
                                sb.track_w,
                                sb.track_h,
                                sb.track_w / 2,
                                pal.scroll_track,
                            );
                            let active = ui.log_vscroll_dragging
                                || matches!(
                                    ui.hover,
                                    HitTarget::LogVScrollThumb | HitTarget::LogVScrollTrack
                                );
                            let col = if active {
                                pal.scroll_thumb_hover
                            } else {
                                pal.scroll_thumb
                            };
                            let tw = (sb.track_w - s(2, scale)).max(3);
                            fill_round_rect(
                                surf,
                                sb.track_x + (sb.track_w - tw) / 2,
                                sb.thumb_y,
                                tw,
                                sb.thumb_h,
                                tw / 2,
                                col,
                            );
                        }
                    }
                }
            }
        } else {
            // Empty Inspector State
            let cy = ir.y + ir.h / 2 - s(36, scale);
            let ico32 = s(32, scale);
            icons.draw(
                surf,
                Glyph::Service,
                ir.x + (ir.w - ico32) / 2,
                cy,
                ico32,
                pal,
                false,
            );
            let t1 = "Select a service";
            let t1w = text.measure_width(t1, 13.5, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                ir.x + (ir.w - t1w) / 2,
                cy + ico32 + s(20, scale),
                ir.x + ir.w - ip,
                t1,
                13.5,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            let hint_lines = wrap_text(
                text,
                "Click any service row to inspect its status, controls, startup type, and recent journal logs.",
                iw - s(12, scale),
                11.5,
                scale,
                FontRole::UiRegular,
            );
            let mut hy = cy + ico32 + s(40, scale);
            for line in hint_lines {
                let lw = text.measure_width(&line, 11.5, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    ir.x + (ir.w - lw) / 2,
                    hy,
                    ir.x + ir.w - ip,
                    &line,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.text_muted,
                );
                hy += s(16, scale);
            }
        }

        stroke_round_rect(surf, ir.x, ir.y, ir.w, ir.h, card_rad, b1, pal.hairline);
    }

    layout
}

#[cfg(test)]
mod qa_regression_tests {
    use super::*;
    use crate::icons::IconCache;

    fn svc(scope: Scope, name: &str, display: &str, running: bool) -> Service {
        let mut s = Service::new(scope, name.to_string());
        s.display = display.to_string();
        s.load = "loaded".into();
        if running {
            s.active = "active".into();
            s.sub = "running".into();
        }
        s
    }

    fn names(rows: &[&Service]) -> Vec<String> {
        rows.iter().map(|s| s.display.clone()).collect()
    }

    #[test]
    fn status_sort_descending_keeps_name_tiebreak_ascending() {
        let all = vec![
            svc(Scope::System, "b.service", "Bravo", false),
            svc(Scope::System, "a.service", "Alpha", false),
            svc(Scope::System, "d.service", "Delta", true),
            svc(Scope::System, "c.service", "Charlie", true),
        ];
        let mut ui = UiState::new(ViewMode::Extended, true, false);
        ui.sort_col = 0;
        ui.sort_asc = true;
        assert_eq!(
            names(&visible_services(&all, &ui)),
            ["Charlie", "Delta", "Alpha", "Bravo"]
        );
        ui.sort_asc = false;
        // Stopped first now, but each status group still reads A→Z.
        assert_eq!(
            names(&visible_services(&all, &ui)),
            ["Alpha", "Bravo", "Charlie", "Delta"]
        );
        // The name column itself still reverses.
        ui.sort_col = 1;
        assert_eq!(
            names(&visible_services(&all, &ui)),
            ["Delta", "Charlie", "Bravo", "Alpha"]
        );
    }

    #[test]
    fn selection_hidden_by_filter_or_search_is_not_actionable() {
        let all = vec![
            svc(Scope::User, "notes.service", "Notes", true),
            svc(Scope::System, "cups.service", "CUPS Scheduler", true),
        ];
        let mut ui = UiState::new(ViewMode::Extended, true, false);
        ui.selected_id = Some("user:notes.service".into());
        assert_eq!(
            visible_selection(&all, &ui).map(|s| s.name.as_str()),
            Some("notes.service")
        );
        ui.search_query = "cups".into();
        assert!(visible_selection(&all, &ui).is_none());
        ui.search_query.clear();
        ui.scope_filter = ScopeFilter::System;
        assert!(visible_selection(&all, &ui).is_none());
        ui.scope_filter = ScopeFilter::All;
        assert!(visible_selection(&all, &ui).is_some());
    }

    #[test]
    fn half_scrolled_rows_are_painted_and_header_is_kept() {
        let Some(mut text) = TextEngine::new(None) else {
            return; // no fonts in this environment
        };
        let mut icons = IconCache::new();
        let pal = Palette::for_mode(false, "#0078d7");
        let all: Vec<Service> = (0..40)
            .map(|i| svc(Scope::System, &format!("u{i:02}.service"), &format!("Unit {i:02}"), i % 2 == 0))
            .collect();
        let mut ui = UiState::new(ViewMode::Extended, false, false);
        let mut surf = ShmSurface::new_offscreen(1200, 700);
        let lay0 = render_main_window(&mut surf, &mut text, &mut icons, &pal, 1.0, &mut ui, &all, None);
        let vp = lay0.table_body_rect;
        assert!(vp.h > 0);
        let header_band = |surf: &ShmSurface| {
            let st = surf.width() as usize * 4;
            let y0 = (vp.y - ROW_H_LOGICAL).max(0) as usize;
            surf.pixels()[y0 * st..vp.y as usize * st].to_vec()
        };
        let head0 = header_band(&surf);

        // Scroll by half a row: row 0 is cut in half at the top edge.
        ui.scroll_y = ROW_H_LOGICAL / 2;
        let lay = render_main_window(&mut surf, &mut text, &mut icons, &pal, 1.0, &mut ui, &all, None);
        assert_eq!(header_band(&surf), head0, "header must not be overdrawn by the cut row");
        let (_, r0) = lay.row_rects.iter().find(|(i, _)| *i == 0).copied().expect("row 0 visible");
        assert!(r0.h > 0 && r0.h < ROW_H_LOGICAL);
        // The visible half of row 0 must carry content (pill / text), not a blank strip.
        let st = surf.width() as usize * 4;
        let mut colors = std::collections::HashSet::new();
        for y in r0.y..r0.y + r0.h {
            for x in r0.x..r0.x + r0.w {
                let o = y as usize * st + x as usize * 4;
                colors.insert((surf.pixels()[o], surf.pixels()[o + 1], surf.pixels()[o + 2]));
            }
        }
        assert!(colors.len() > 4, "cut row painted blank ({} colors)", colors.len());
    }

    /// Chaos: tiny / huge-ratio window sizes, empty lists, hostile strings, extreme scroll and
    /// splitter values must render in Dark and Light at 100 % and 200 % without panicking.
    #[test]
    fn chaos_render_never_panics_on_tiny_windows_or_hostile_data() {
        let Some(mut text) = TextEngine::new(None) else {
            return; // no fonts in this environment
        };
        let mut icons = IconCache::new();
        let long = "x".repeat(800);
        let mut hostile = svc(Scope::System, "\u{202e}evil\u{0}.service", &long, true);
        hostile.description = "tab\there\nnewline\r\n".repeat(50);
        hostile.protected = Some(format!("{long}/{long}"));
        hostile.blocks.insert("stop".into(), long.clone());
        let mut user = svc(Scope::User, "", "", false);
        user.sub = "\u{fffd}".into();
        let many: Vec<Service> = (0..300)
            .map(|i| svc(Scope::System, &format!("u{i}.service"), &format!("Unit {i}"), i % 3 == 0))
            .collect();
        let data_sets: [Vec<Service>; 3] = [Vec::new(), vec![hostile, user], many];
        let sizes = [(1u32, 1u32), (2, 2), (40, 30), (300, 120), (3840, 60), (90, 2160), (1600, 900)];
        for light in [false, true] {
            let pal = Palette::for_mode(light, "#0078d7");
            for scale in [1.0f32, 2.0] {
                for data in &data_sets {
                    for (w, h) in sizes {
                        let mut ui = UiState::new(ViewMode::Extended, true, false);
                        ui.selected_id = data.first().map(|s| s.id());
                        ui.scroll_y = i32::MAX / 2;
                        ui.inspector_w_logical = i32::MAX / 4;
                        ui.journal.lines = vec![long.clone(); 50];
                        ui.journal.scroll = i32::MAX / 2;
                        let mut surf = ShmSurface::new_offscreen(w, h);
                        let err = Some("Cannot reach the user service manager");
                        let _ = render_main_window(
                            &mut surf, &mut text, &mut icons, &pal, scale, &mut ui, data, err,
                        );
                        assert!(ui.scroll_y >= 0);
                        ui.scroll_y = -50;
                        ui.inspector_w_logical = -10;
                        let _ = render_main_window(
                            &mut surf, &mut text, &mut icons, &pal, scale, &mut ui, data, None,
                        );
                        assert!(ui.scroll_y >= 0);
                    }
                }
            }
        }
    }
}
