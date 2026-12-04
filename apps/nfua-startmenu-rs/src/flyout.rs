//! Non-blocking hover flyout state machine, layout, and 200% HiDPI renderer for `nfua-startmenu-rs`.
//!
//! Works seamlessly alongside the Start Menu's active X11 pointer + keyboard grab
//! (`owner_events = true`) using unified root-coordinate hit testing so moving
//! diagonally from a Start Menu row into its flyout never drops hover or leaks grabs.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use nfua_common_rs::session::Leave;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::ThemeMode;

use crate::catalog::{
    app_sub_entries, ordered_folder_apps, ControlPanelEntry, DesktopApp, IconCache, RecentFile,
    Rgb, NFUA_OS_LINKS,
};
use crate::gfx::{
    blend_rgb, draw_app_icon, draw_link_icon, draw_text_centered_v, draw_vertical_gradient,
};
use crate::render_classic::{build_classic_palette, HitAction, HitBox, PageMode};
use crate::settings::{MenuLayout, MenuSettings};

/// Power action definition shared by Start Menu main button & Power flyout.
#[derive(Debug, Clone, Copy)]
pub struct PowerDef {
    pub key: &'static str,
    pub label: &'static str,
    pub first_group: bool,
    pub run: PowerRun,
}

/// What a power entry starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerRun {
    Command(&'static [&'static str]),
    /// End the session through whoever runs it.
    Leave(Leave),
}

pub const POWER_DEFS: &[PowerDef] = &[
    PowerDef {
        key: "switch",
        label: "Switch user",
        first_group: true,
        run: PowerRun::Command(&["dm-tool", "switch-to-greeter"]),
    },
    PowerDef {
        key: "lock",
        label: "Lock",
        first_group: true,
        run: PowerRun::Command(&["loginctl", "lock-session"]),
    },
    PowerDef {
        key: "logoff",
        label: "Log off",
        first_group: true,
        run: PowerRun::Leave(Leave::Logout),
    },
    PowerDef {
        key: "restart",
        label: "Restart",
        first_group: false,
        run: PowerRun::Leave(Leave::Reboot),
    },
    PowerDef {
        key: "shutdown",
        label: "Shut down",
        first_group: false,
        run: PowerRun::Leave(Leave::Poweroff),
    },
    PowerDef {
        key: "sleep",
        label: "Sleep",
        first_group: false,
        run: PowerRun::Command(&["systemctl", "suspend"]),
    },
];

/// Identifies which Start Menu trigger owns an open flyout popup window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlyoutKind {
    RecentItems,
    ControlPanel,
    Power { exclude_main: bool },
    AppJumpList(String),
    AllProgramsFolder(String),
}

impl FlyoutKind {
    pub fn key_name(&self) -> String {
        match self {
            Self::RecentItems => "recent_items".into(),
            Self::ControlPanel => "control_panel".into(),
            Self::Power { .. } => "power".into(),
            Self::AppJumpList(id) => format!("app:{id}"),
            Self::AllProgramsFolder(cat) => format!("folder:{cat}"),
        }
    }

    pub fn is_left_style(&self) -> bool {
        matches!(self, Self::AppJumpList(_) | Self::AllProgramsFolder(_))
    }

    pub fn matches_hit_action(&self, action: &HitAction, page: PageMode) -> bool {
        match (self, action) {
            (Self::RecentItems, HitAction::RecentItemsMenu) => true,
            (Self::ControlPanel, HitAction::ControlPanelMenu) => true,
            (Self::Power { .. }, HitAction::PowerMenu) => true,
            (Self::AppJumpList(id), HitAction::LaunchApp(aid)) => {
                page == PageMode::Home && id == aid
            }
            (Self::AllProgramsFolder(cat), HitAction::ToggleCategory(c)) => {
                page == PageMode::AllPrograms && cat == c
            }
            _ => false,
        }
    }
}

/// What resting the pointer on a Start Menu row for `hover_ms` triggers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HoverTrigger {
    ToggleAllPrograms,
    Flyout(FlyoutKind),
}

/// Action executed when a flyout row is clicked or activated via Enter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlyoutAction {
    LaunchApp(String),
    LaunchDesktopAction { app_id: String, action_idx: usize },
    OpenRecentFile(String),
    RunControlPanel(String),
    PowerAction(String),
    OpenLink(&'static str),
}

#[derive(Debug, Clone)]
pub struct FlyoutItem {
    pub label: String,
    pub icon: Option<String>,
    pub link_idx: Option<usize>,
    pub enabled: bool,
    pub danger: bool,
    pub is_separator: bool,
    pub action: Option<FlyoutAction>,
}

impl FlyoutItem {
    pub fn action(label: impl Into<String>, action: FlyoutAction) -> Self {
        Self {
            label: label.into(),
            icon: None,
            link_idx: None,
            enabled: true,
            danger: false,
            is_separator: false,
            action: Some(action),
        }
    }

    pub fn disabled(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            icon: None,
            link_idx: None,
            enabled: false,
            danger: false,
            is_separator: false,
            action: None,
        }
    }

    pub fn separator() -> Self {
        Self {
            label: String::new(),
            icon: None,
            link_idx: None,
            enabled: false,
            danger: false,
            is_separator: true,
            action: None,
        }
    }

    pub fn with_icon(mut self, ic: impl Into<String>) -> Self {
        let s = ic.into();
        if !s.is_empty() {
            self.icon = Some(s);
        }
        self
    }

    pub fn with_link_idx(mut self, idx: usize) -> Self {
        self.link_idx = Some(idx);
        self
    }

    pub fn with_danger(mut self) -> Self {
        self.danger = true;
        self
    }

    pub fn is_selectable(&self) -> bool {
        !self.is_separator && self.enabled && self.action.is_some()
    }
}

/// Currently open flyout model + exact root-coordinate screen geometry.
#[derive(Debug, Clone)]
pub struct OpenFlyout {
    pub kind: FlyoutKind,
    pub rect: [i32; 4],
    pub item_rects: Vec<[i32; 4]>,
    pub items: Vec<FlyoutItem>,
    pub hovered_idx: Option<usize>,
    pub selected_idx: Option<usize>,
    pub pressed_idx: Option<usize>,
    pub left_style: bool,
    pub has_icons: bool,
    pub cols: usize,
    pub col_w: i32,
    pub col_gap: i32,
    pub pad: i32,
}

impl OpenFlyout {
    pub fn contains_root(&self, rx: i32, ry: i32) -> bool {
        rx >= self.rect[0]
            && rx < self.rect[0] + self.rect[2]
            && ry >= self.rect[1]
            && ry < self.rect[1] + self.rect[3]
    }

    /// Hit-test a root-space coordinate against selectable items inside this flyout.
    pub fn hit_test_root(&self, rx: i32, ry: i32) -> Option<usize> {
        if !self.contains_root(rx, ry) {
            return None;
        }
        let lx = rx - self.rect[0];
        let ly = ry - self.rect[1];
        for (idx, r) in self.item_rects.iter().enumerate() {
            if lx >= r[0] && lx < r[0] + r[2] && ly >= r[1] && ly < r[1] + r[3] {
                if self.items.get(idx).map(|it| it.is_selectable()).unwrap_or(false) {
                    return Some(idx);
                }
                return None;
            }
        }
        None
    }

    pub fn active_idx(&self) -> Option<usize> {
        self.hovered_idx.or(self.selected_idx)
    }

    pub fn select_first(&mut self) {
        self.selected_idx = self.items.iter().position(|it| it.is_selectable());
    }

    pub fn step_selection(&mut self, down: bool) -> bool {
        let selectables: Vec<usize> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, it)| it.is_selectable().then_some(i))
            .collect();
        if selectables.is_empty() {
            return false;
        }
        let cur = self.selected_idx.or(self.hovered_idx);
        let next = match cur.and_then(|c| selectables.iter().position(|&s| s == c)) {
            None => {
                if down {
                    selectables[0]
                } else {
                    *selectables.last().unwrap()
                }
            }
            Some(pos) => {
                if down {
                    selectables[(pos + 1) % selectables.len()]
                } else {
                    selectables[(pos + selectables.len() - 1) % selectables.len()]
                }
            }
        };
        let changed = self.selected_idx != Some(next) || self.hovered_idx != Some(next);
        self.selected_idx = Some(next);
        self.hovered_idx = Some(next);
        changed
    }
}

/// Pending hover transition scheduled for `hover_ms`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingHoverOp {
    ToggleAllPrograms,
    OpenFlyout {
        kind: FlyoutKind,
        anchor_root: [i32; 4],
    },
    CloseFlyout,
}

#[derive(Debug, Clone)]
pub struct PendingHover {
    pub op: PendingHoverOp,
    pub started_at: Instant,
    pub delay: Duration,
}

/// Outcome of processing pointer motion across Start Menu + optional open Flyout.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MotionEffect {
    pub repaint_main: bool,
    pub repaint_flyout: bool,
}

/// Pure, unit-testable hover state machine controlling `hover_ms` flyovers,
/// diagonal flyout entry, `All Programs`/`Back` one-switch-per-visit arming,
/// and Modern layout hover tooltips.
#[derive(Debug)]
pub struct HoverController {
    pub pending: Option<PendingHover>,
    pub all_programs_armed: bool,
    pub tooltip_hover: Option<(usize, Instant)>,
    pub active_tooltip: Option<(usize, String)>,
}

impl Default for HoverController {
    fn default() -> Self {
        Self::new()
    }
}

impl HoverController {
    pub fn new() -> Self {
        Self {
            pending: None,
            all_programs_armed: true,
            tooltip_hover: None,
            active_tooltip: None,
        }
    }

    pub fn reset(&mut self) {
        self.pending = None;
        self.all_programs_armed = true;
        self.tooltip_hover = None;
        self.active_tooltip = None;
    }

    /// Disarm `All Programs` / `Back` hover switching until the pointer leaves that row.
    pub fn disarm_all_programs(&mut self) {
        self.all_programs_armed = false;
        if matches!(
            self.pending.as_ref().map(|p| &p.op),
            Some(PendingHoverOp::ToggleAllPrograms)
        ) {
            self.pending = None;
        }
    }

    /// Maximum poll timeout in ms when any hover or tooltip timer is pending (`<= 16 ms`).
    pub fn poll_timeout_ms(&self, now: Instant) -> Option<i32> {
        let mut min_rem: Option<u64> = None;
        if let Some(ref p) = self.pending {
            let elapsed = now.saturating_duration_since(p.started_at);
            let rem = p.delay.saturating_sub(elapsed).as_millis() as u64;
            min_rem = Some(rem.clamp(1, 16));
        }
        if let Some((_, t0)) = self.tooltip_hover {
            if self.active_tooltip.is_none() {
                let delay = Duration::from_millis(250);
                let elapsed = now.saturating_duration_since(t0);
                let rem = delay.saturating_sub(elapsed).as_millis() as u64;
                let cap = rem.clamp(1, 16);
                min_rem = Some(min_rem.map(|m| m.min(cap)).unwrap_or(cap));
            }
        }
        min_rem.map(|v| v as i32)
    }

    /// Pop and return a pending hover operation if its `hover_ms` delay has elapsed.
    pub fn take_due_op(&mut self, now: Instant) -> Option<PendingHoverOp> {
        let due = self
            .pending
            .as_ref()
            .map(|p| now.saturating_duration_since(p.started_at) >= p.delay)
            .unwrap_or(false);
        if due {
            self.pending.take().map(|p| p.op)
        } else {
            None
        }
    }

    /// Activate Modern tooltip after hovering steadily on a hitbox with a tooltip.
    pub fn check_tooltip_due(&mut self, now: Instant, hit_boxes: &[HitBox]) -> bool {
        let Some((idx, t0)) = self.tooltip_hover else {
            return false;
        };
        if self.active_tooltip.as_ref().map(|(i, _)| *i) == Some(idx) {
            return false;
        }
        if now.saturating_duration_since(t0) < Duration::from_millis(250) {
            return false;
        }
        if let Some(tip) = hit_boxes.get(idx).and_then(|hb| hb.tooltip.as_ref()) {
            self.active_tooltip = Some((idx, tip.clone()));
            return true;
        }
        false
    }

    /// Schedule a pending hover op without resetting the timer if the exact same op is already pending.
    fn schedule(&mut self, op: PendingHoverOp, now: Instant, hover_ms: u64) {
        let same = self.pending.as_ref().map(|p| &p.op) == Some(&op);
        if !same {
            self.pending = Some(PendingHover {
                op,
                started_at: now,
                delay: Duration::from_millis(hover_ms),
            });
        }
    }

    /// Process pointer motion in root coordinates across BOTH the open flyout (if any)
    /// and the main Start Menu window.
    #[allow(clippy::too_many_arguments)]
    pub fn on_pointer_motion(
        &mut self,
        root_x: i32,
        root_y: i32,
        now: Instant,
        layout: MenuLayout,
        hover_ms: u64,
        win_rect: [i32; 4],
        hit_boxes: &[HitBox],
        hover_idx: &mut Option<usize>,
        open_flyout: &mut Option<OpenFlyout>,
        trigger_for_hb: impl Fn(&HitBox) -> Option<HoverTrigger>,
    ) -> MotionEffect {
        let mut eff = MotionEffect::default();

        // 1. Flyout sits ABOVE main window in Z-order: check flyout bounds FIRST!
        if let Some(ref mut fly) = open_flyout {
            if fly.contains_root(root_x, root_y) {
                // Entering/moving inside flyout cancels any pending close/switch immediately!
                self.pending = None;
                self.all_programs_armed = true;
                let new_fly_hov = fly.hit_test_root(root_x, root_y);
                if fly.hovered_idx != new_fly_hov {
                    fly.hovered_idx = new_fly_hov;
                    fly.selected_idx = new_fly_hov;
                    eff.repaint_flyout = true;
                }
                if hover_idx.take().is_some() {
                    eff.repaint_main = true;
                }
                if self.active_tooltip.take().is_some() {
                    eff.repaint_main = true;
                }
                self.tooltip_hover = None;
                return eff;
            }
        }

        // 2. Check main Start Menu window bounds in root coordinates
        let in_main = root_x >= win_rect[0]
            && root_x < win_rect[0] + win_rect[2]
            && root_y >= win_rect[1]
            && root_y < win_rect[1] + win_rect[3];

        if in_main {
            let mx = root_x - win_rect[0];
            let my = root_y - win_rect[1];
            let new_hover = hit_boxes.iter().rposition(|b| b.contains(mx, my));
            if *hover_idx != new_hover {
                *hover_idx = new_hover;
                eff.repaint_main = true;
            }

            // Clear hover inside flyout once pointer returned to main window
            if let Some(ref mut fly) = open_flyout {
                if fly.hovered_idx.take().is_some() {
                    eff.repaint_flyout = true;
                }
            }

            // Modern tooltip hover tracking
            if layout == MenuLayout::Modern {
                let has_tip = new_hover
                    .and_then(|i| hit_boxes.get(i))
                    .and_then(|hb| hb.tooltip.as_ref())
                    .is_some();
                match (new_hover, has_tip) {
                    (Some(idx), true) => {
                        if self.tooltip_hover.map(|(i, _)| i) != Some(idx) {
                            self.tooltip_hover = Some((idx, now));
                            if self.active_tooltip.take().is_some() {
                                eff.repaint_main = true;
                            }
                        }
                    }
                    _ => {
                        self.tooltip_hover = None;
                        if self.active_tooltip.take().is_some() {
                            eff.repaint_main = true;
                        }
                    }
                }
            }

            let trigger = new_hover
                .and_then(|i| hit_boxes.get(i))
                .and_then(&trigger_for_hb);

            if !matches!(trigger, Some(HoverTrigger::ToggleAllPrograms)) {
                self.all_programs_armed = true;
            }

            match trigger {
                Some(HoverTrigger::ToggleAllPrograms) => {
                    if self.all_programs_armed {
                        self.schedule(PendingHoverOp::ToggleAllPrograms, now, hover_ms);
                    } else if open_flyout.is_some() {
                        self.schedule(PendingHoverOp::CloseFlyout, now, hover_ms);
                    } else {
                        self.pending = None;
                    }
                }
                Some(HoverTrigger::Flyout(kind)) => {
                    if open_flyout.as_ref().map(|f| &f.kind) == Some(&kind) {
                        // Pointer returned to the owning trigger row: keep flyout alive!
                        self.pending = None;
                    } else if let Some(hb) = new_hover.and_then(|i| hit_boxes.get(i)) {
                        let anchor_root = [win_rect[0] + hb.x, win_rect[1] + hb.y, hb.w, hb.h];
                        self.schedule(
                            PendingHoverOp::OpenFlyout { kind, anchor_root },
                            now,
                            hover_ms,
                        );
                    }
                }
                None => {
                    if open_flyout.is_some() {
                        // Diagonal grace: wait `hover_ms` before closing so diagonal sweeps
                        // from a row into its flyout don't prematurely dismiss it!
                        self.schedule(PendingHoverOp::CloseFlyout, now, hover_ms);
                    } else {
                        self.pending = None;
                    }
                }
            }
            return eff;
        }

        // 3. Outside BOTH flyout and main window
        self.all_programs_armed = true;
        self.tooltip_hover = None;
        // Never open a new flyout or flip All Programs after pointer has already left the menu!
        if !matches!(
            self.pending.as_ref().map(|p| &p.op),
            Some(PendingHoverOp::CloseFlyout)
        ) {
            self.pending = None;
        }
        if hover_idx.take().is_some() {
            eff.repaint_main = true;
        }
        if self.active_tooltip.take().is_some() {
            eff.repaint_main = true;
        }
        if let Some(ref mut fly) = open_flyout {
            if fly.hovered_idx.take().is_some() {
                eff.repaint_flyout = true;
            }
        }
        eff
    }
}

// ---------------------------------------------------------------------------
// Flyout Item Builders
// ---------------------------------------------------------------------------

pub fn build_recent_items_flyout(recent_files: &[RecentFile]) -> Vec<FlyoutItem> {
    let mut items: Vec<FlyoutItem> = recent_files
        .iter()
        .take(15)
        .map(|f| {
            let mut label = f.title.clone();
            if label.chars().count() > 52 {
                let start: String = label.chars().take(30).collect();
                let end: String = label
                    .chars()
                    .rev()
                    .take(20)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                label = format!("{start}\u{2026}{end}");
            }
            FlyoutItem::action(
                label,
                FlyoutAction::OpenRecentFile(f.path.to_string_lossy().to_string()),
            )
            .with_icon("text-x-generic")
        })
        .collect();
    if items.is_empty() {
        items.push(FlyoutItem::disabled("(Empty)"));
    }
    items
}

pub fn build_control_panel_flyout(cp_items: &[ControlPanelEntry]) -> Vec<FlyoutItem> {
    let mut items: Vec<FlyoutItem> = cp_items
        .iter()
        .map(|cp| {
            FlyoutItem::action(&cp.name, FlyoutAction::RunControlPanel(cp.id.clone()))
                .with_icon(&cp.icon)
        })
        .collect();
    if items.is_empty() {
        items.push(FlyoutItem::disabled("(Empty)"));
    }
    items
}

pub fn build_power_flyout(exclude_key: Option<&str>) -> Vec<FlyoutItem> {
    let mut items = Vec::new();
    let mut had_first = false;
    for d in POWER_DEFS {
        if Some(d.key) == exclude_key || !d.first_group {
            continue;
        }
        items.push(FlyoutItem::action(
            d.label,
            FlyoutAction::PowerAction(d.key.to_string()),
        ));
        had_first = true;
    }
    let second: Vec<&PowerDef> = POWER_DEFS
        .iter()
        .filter(|d| Some(d.key) != exclude_key && !d.first_group)
        .collect();
    if had_first && !second.is_empty() {
        items.push(FlyoutItem::separator());
    }
    for d in second {
        let mut it = FlyoutItem::action(d.label, FlyoutAction::PowerAction(d.key.to_string()));
        if d.key == "shutdown" {
            it = it.with_danger();
        }
        items.push(it);
    }
    items
}

pub fn build_app_jump_list_flyout(app: &DesktopApp, all_apps: &[DesktopApp]) -> Vec<FlyoutItem> {
    let (kids, acts) = app_sub_entries(app, all_apps);
    let mut items = Vec::new();
    for b in &kids {
        items.push(
            FlyoutItem::action(&b.name, FlyoutAction::LaunchApp(b.id.clone())).with_icon(&b.icon),
        );
    }
    if !kids.is_empty() && !acts.is_empty() {
        items.push(FlyoutItem::separator());
    }
    for (idx, act) in acts.iter().enumerate() {
        let ic = if act.icon.is_empty() {
            app.icon.as_str()
        } else {
            act.icon.as_str()
        };
        items.push(
            FlyoutItem::action(
                &act.name,
                FlyoutAction::LaunchDesktopAction {
                    app_id: app.id.clone(),
                    action_idx: idx,
                },
            )
            .with_icon(ic),
        );
    }
    if items.is_empty() {
        items.push(FlyoutItem::disabled("(Empty)"));
    }
    items
}

pub fn build_folder_flyout(
    category: &str,
    all_apps: &[DesktopApp],
    folder_order: &HashMap<String, Vec<String>>,
) -> Vec<FlyoutItem> {
    if category == "NFUA OS Links" {
        return NFUA_OS_LINKS
            .iter()
            .enumerate()
            .map(|(idx, lk)| {
                FlyoutItem::action(lk.label, FlyoutAction::OpenLink(lk.url)).with_link_idx(idx)
            })
            .collect();
    }
    let mut items: Vec<FlyoutItem> = ordered_folder_apps(category, all_apps, folder_order)
        .into_iter()
        .map(|a| {
            FlyoutItem::action(&a.name, FlyoutAction::LaunchApp(a.id.clone())).with_icon(&a.icon)
        })
        .collect();
    if items.is_empty() {
        items.push(FlyoutItem::disabled("(Empty)"));
    }
    items
}

// ---------------------------------------------------------------------------
// Flyout Layout & Exact Screen Clamping (Single + Multi-Column)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn layout_flyout(
    kind: FlyoutKind,
    items: Vec<FlyoutItem>,
    anchor_root: [i32; 4],
    win_rect: [i32; 4],
    scr_w: i32,
    scr_h: i32,
    scale: f32,
    font_px: i32,
    icon_size: i32,
    text_engine: &mut Option<TextEngine>,
) -> OpenFlyout {
    let p = |v: i32| ((v as f32) * scale).round() as i32;
    let left_style = kind.is_left_style();
    let has_icons = items
        .iter()
        .any(|it| it.icon.is_some() || it.link_idx.is_some());

    let pad = p(4);
    let col_gap = p(5);
    let row_h = if left_style {
        p(icon_size.max(20) + 6)
    } else {
        p(26)
    };
    let sep_h = p(8);
    let f_lpx = font_px.clamp(11, 16) as f32;
    let ico_pad = if has_icons {
        if left_style {
            p(icon_size.clamp(16, 28) + 14)
        } else {
            p(16 + 14)
        }
    } else {
        p(10)
    };

    let min_col_w = if matches!(kind, FlyoutKind::Power { .. }) {
        p(148)
    } else {
        p(205)
    };
    let max_col_w = p(320);

    let mut col_w = min_col_w;
    for it in &items {
        if it.is_separator {
            continue;
        }
        let tw = match text_engine.as_mut() {
            Some(eng) => eng.measure_width(&it.label, f_lpx, scale, FontRole::UiRegular),
            None => (it.label.chars().count() as f32 * f_lpx * 0.56 * scale).round() as i32,
        };
        let need = ico_pad + tw + p(18);
        col_w = col_w.max(need.min(max_col_w));
    }

    // Work-area bottom = Start Menu bottom edge (top of taskbar), never covering the taskbar!
    let work_bottom = if win_rect[3] > 0 {
        (win_rect[1] + win_rect[3]).min(scr_h.max(1))
    } else {
        scr_h.max(1)
    };

    // Clamp total height to <= 85% of available screen height, splitting cleanly into balanced columns!
    let max_h = (((work_bottom.max(240) as f32) * 0.85).round() as i32).max(row_h + pad * 2);
    let mut item_rects = Vec::with_capacity(items.len());
    let has_seps = items.iter().any(|it| it.is_separator);
    let (cols, max_used_y) = if !has_seps && !items.is_empty() {
        let max_rows_per_col = ((max_h - pad * 2) / row_h).max(1) as usize;
        let needed_cols = items.len().div_ceil(max_rows_per_col).max(1);
        let rpc = items.len().div_ceil(needed_cols).max(1);
        let mut max_y = pad;
        for (idx, _) in items.iter().enumerate() {
            let c_idx = idx / rpc;
            let r_idx = idx % rpc;
            let ix = pad + (c_idx as i32) * (col_w + col_gap);
            let iy = pad + (r_idx as i32) * row_h;
            item_rects.push([ix, iy, col_w, row_h]);
            max_y = max_y.max(iy + row_h);
        }
        (needed_cols, max_y)
    } else {
        let mut cols = 1usize;
        let mut cur_x = pad;
        let mut cur_y = pad;
        let mut max_used_y = pad;
        for it in &items {
            let ih = if it.is_separator { sep_h } else { row_h };
            if cur_y > pad && cur_y + ih + pad > max_h {
                cols += 1;
                cur_x += col_w + col_gap;
                cur_y = pad;
            }
            item_rects.push([cur_x, cur_y, col_w, ih]);
            cur_y += ih;
            max_used_y = max_used_y.max(cur_y);
        }
        (cols, max_used_y)
    };

    let fw = (pad * 2 + cols as i32 * col_w + (cols.saturating_sub(1) as i32) * col_gap)
        .min(scr_w.max(1));
    let fh = (max_used_y + pad).min(work_bottom.max(1));

    // Exact 1:1 positioning flush with owning edge (zero gap to cross, clamped above taskbar)!
    let (fx, fy) = match &kind {
        FlyoutKind::Power { exclude_main: false } => {
            // Modern Power button in footer: right-aligned directly above Power button
            let x = (anchor_root[0] + anchor_root[2] - fw).clamp(0, (scr_w - fw).max(0));
            let y = (anchor_root[1] - fh - p(4)).clamp(0, (work_bottom - fh).max(0));
            (x, y)
        }
        FlyoutKind::Power { exclude_main: true } => {
            // Classic Power `▸` split arrow: flush to the right edge of the `▸` button itself (1:1 Python!)
            let pref_x = anchor_root[0] + anchor_root[2];
            let x = if pref_x + fw <= scr_w {
                pref_x
            } else {
                (anchor_root[0] - fw).max(0)
            };
            let y = anchor_root[1].clamp(0, (work_bottom - fh).max(0));
            (x, y)
        }
        FlyoutKind::AppJumpList(_) | FlyoutKind::AllProgramsFolder(_) => {
            // Left-pane program/folder flyout: flush to right edge of left pane list (zero gap!)
            let pref_x = anchor_root[0] + anchor_root[2] + 1;
            let x = if pref_x + fw <= scr_w {
                pref_x
            } else {
                (anchor_root[0] - fw).max(0)
            };
            let pref_y = anchor_root[1] - p(2);
            let y = pref_y.clamp(0, (work_bottom - fh).max(0));
            (x, y)
        }
        FlyoutKind::RecentItems | FlyoutKind::ControlPanel => {
            // Classic Right-column Places: flush to right edge of Start Menu, clamped above taskbar!
            let pref_x = win_rect[0] + win_rect[2];
            let x = if pref_x + fw <= scr_w {
                pref_x
            } else {
                (win_rect[0] - fw).max(0)
            };
            let y = anchor_root[1].clamp(0, (work_bottom - fh).max(0));
            (x, y)
        }
    };

    OpenFlyout {
        kind,
        rect: [fx, fy, fw, fh],
        item_rects,
        items,
        hovered_idx: None,
        selected_idx: None,
        pressed_idx: None,
        left_style,
        has_icons,
        cols,
        col_w,
        col_gap,
        pad,
    }
}

// ---------------------------------------------------------------------------
// 200% HiDPI Flyout Renderer (Exact Dark + Light + Left-Pane Theme Parity)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn paint_flyout(
    surface: &mut ShmSurface,
    flyout: &OpenFlyout,
    engine: &mut Option<TextEngine>,
    icons: &mut IconCache,
    cfg: &MenuSettings,
    theme_mode: ThemeMode,
    accent: Rgb,
    scale: f32,
) {
    let p = |v: i32| ((v as f32) * scale).round() as i32;
    let w = surface.width() as i32;
    let h = surface.height() as i32;
    let dark = theme_mode == ThemeMode::Dark;
    let pal = build_classic_palette(theme_mode, &cfg.left_theme, accent);

    // Exact Python RIGHT_LOOKS / LEFT_LOOKS menu colors
    let (bg, border, fg, dis_fg, sep_col, sel_bg, sel_border, light_grad) = if flyout.left_style {
        let menu_border = if pal.is_light_left {
            (0x97, 0x97, 0x97)
        } else if cfg.left_theme == "black" {
            (0xa0, 0xa0, 0xa0)
        } else {
            (0x4a, 0x4a, 0x4a)
        };
        let dis = if pal.is_light_left {
            (0x8a, 0x8a, 0x8a)
        } else {
            (0x9a, 0x9a, 0x9a)
        };
        (
            pal.left_bg,
            menu_border,
            pal.left_text,
            dis,
            pal.left_line,
            pal.left_sel,
            pal.left_sel_border,
            pal.is_light_left,
        )
    } else if dark {
        (
            (0x23, 0x23, 0x23),
            (0x5a, 0x5a, 0x5a),
            (0xff, 0xff, 0xff),
            (0x8a, 0x8a, 0x8a),
            (0x3c, 0x3c, 0x3c),
            (0x38, 0x38, 0x38),
            (0x7a, 0x7a, 0x7a),
            false,
        )
    } else {
        (
            (0xff, 0xff, 0xff),
            (0x97, 0x97, 0x97),
            (0x00, 0x00, 0x00),
            (0x6d, 0x6d, 0x6d),
            (0xd0, 0xd0, 0xd0),
            (0xcc, 0xe8, 0xff),
            (0x99, 0xd1, 0xff),
            false,
        )
    };

    surface.clear(bg);
    surface.stroke_rect(0, 0, w, h, 1, border);
    if flyout.cols > 1 {
        for c in 1..flyout.cols {
            let div_x =
                flyout.pad + (c as i32) * flyout.col_w + (c as i32 - 1) * flyout.col_gap + flyout.col_gap / 2;
            surface.fill_rect(div_x, flyout.pad, 1, (h - flyout.pad * 2).max(1), sep_col);
        }
    }

    let f_lpx = cfg.font_px.clamp(11, 16) as f32;
    let ico_sz = if flyout.left_style {
        p(cfg.icon_size.clamp(16, 26))
    } else {
        p(16)
    };
    let active = flyout.active_idx();

    for (idx, (item, rect)) in flyout.items.iter().zip(flyout.item_rects.iter()).enumerate() {
        let [rx, ry, rw, rh] = *rect;
        if item.is_separator {
            surface.fill_rect(rx + p(4), ry + rh / 2, (rw - p(8)).max(1), 1, sep_col);
            continue;
        }

        let is_pressed =
            flyout.pressed_idx == Some(idx) && flyout.hovered_idx == Some(idx) && item.is_selectable();
        let is_hot = active == Some(idx) && item.is_selectable();
        if is_pressed {
            if light_grad {
                let pt = blend_rgb(pal.hl_top, pal.hl_border, 0.28);
                let pb = blend_rgb(pal.hl_bottom, pal.hl_border, 0.34);
                draw_vertical_gradient(
                    surface,
                    rx + 1,
                    ry + 1,
                    (rw - 2).max(1),
                    (rh - 2).max(1),
                    pt,
                    pb,
                );
                surface.stroke_rect(rx, ry, rw, rh, 1, pal.hl_border);
            } else {
                let p_fill = blend_rgb(sel_bg, sel_border, 0.32);
                surface.fill_rect(rx, ry, rw, rh, p_fill);
                surface.stroke_rect(rx, ry, rw, rh, 1, sel_border);
            }
        } else if is_hot {
            if light_grad {
                draw_vertical_gradient(
                    surface,
                    rx + 1,
                    ry + 1,
                    (rw - 2).max(1),
                    (rh - 2).max(1),
                    pal.hl_top,
                    pal.hl_bottom,
                );
                surface.stroke_rect(rx, ry, rw, rh, 1, pal.hl_border);
            } else {
                surface.fill_rect(rx, ry, rw, rh, sel_bg);
                surface.stroke_rect(rx, ry, rw, rh, 1, sel_border);
            }
        }

        let mut tx = rx + p(8);
        if flyout.has_icons {
            let ix = rx + p(6);
            let iy = ry + (rh - ico_sz) / 2;
            if let Some(lidx) = item.link_idx {
                if let Some(link) = NFUA_OS_LINKS.get(lidx) {
                    draw_link_icon(surface, icons, engine, link, ix, iy, ico_sz, scale);
                }
            } else if let Some(ref ic_name) = item.icon {
                draw_app_icon(surface, icons, engine, ic_name, &item.label, ix, iy, ico_sz, scale);
            }
            tx = ix + ico_sz + p(8);
        }

        let text_col = if !item.enabled {
            dis_fg
        } else if item.danger && is_hot {
            if dark {
                (0xff, 0x7b, 0x7b)
            } else {
                (0xc4, 0x2b, 0x1c)
            }
        } else {
            fg
        };

        draw_text_centered_v(
            surface,
            engine,
            tx,
            ry,
            rh,
            rx + rw - p(8),
            &item.label,
            f_lpx,
            scale,
            FontRole::UiRegular,
            text_col,
        );
    }
}

// ---------------------------------------------------------------------------
// Unit Tests (Hover Timers, Diagonal Entry, Switching, Dismissal, Keyboard)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render_classic::HitCursor;
    use std::path::PathBuf;

    fn sample_classic_hitboxes() -> Vec<HitBox> {
        vec![
            HitBox::new(10, 10, 500, 64, HitAction::LaunchApp("app.desktop".into()), HitCursor::Arrow),
            HitBox::new(10, 74, 500, 64, HitAction::LaunchApp("plain.desktop".into()), HitCursor::Arrow),
            HitBox::new(10, 790, 500, 64, HitAction::ToggleAllPrograms, HitCursor::Arrow),
            HitBox::new(520, 12, 290, 64, HitAction::RightItem("user".into()), HitCursor::Arrow),
            HitBox::new(520, 300, 290, 64, HitAction::RecentItemsMenu, HitCursor::Arrow),
            HitBox::new(520, 364, 290, 64, HitAction::RightItem("My PC".into()), HitCursor::Arrow),
            HitBox::new(520, 436, 290, 64, HitAction::ControlPanelMenu, HitCursor::Arrow),
            HitBox::new(520, 500, 290, 64, HitAction::RightItem("Settings".into()), HitCursor::Arrow),
            HitBox::new(522, 812, 170, 58, HitAction::PowerMain, HitCursor::Arrow),
            HitBox::new(692, 812, 42, 58, HitAction::PowerMenu, HitCursor::Arrow),
        ]
    }

    fn classic_trigger(hb: &HitBox) -> Option<HoverTrigger> {
        match &hb.action {
            HitAction::ToggleAllPrograms => Some(HoverTrigger::ToggleAllPrograms),
            HitAction::RecentItemsMenu => Some(HoverTrigger::Flyout(FlyoutKind::RecentItems)),
            HitAction::ControlPanelMenu => Some(HoverTrigger::Flyout(FlyoutKind::ControlPanel)),
            HitAction::PowerMenu => {
                Some(HoverTrigger::Flyout(FlyoutKind::Power { exclude_main: true }))
            }
            HitAction::LaunchApp(id) if id == "app.desktop" => {
                Some(HoverTrigger::Flyout(FlyoutKind::AppJumpList(id.clone())))
            }
            HitAction::ToggleCategory(c) => {
                Some(HoverTrigger::Flyout(FlyoutKind::AllProgramsFolder(c.clone())))
            }
            _ => None,
        }
    }

    #[test]
    fn test_hover_timer_all_programs_and_arming() {
        let mut hc = HoverController::new();
        let hbs = sample_classic_hitboxes();
        let win_rect = [0, 1000, 814, 980];
        let mut hover_idx = None;
        let mut flyout = None;
        let t0 = Instant::now();

        // Hover over `All Programs` row (local x=100, y=820 -> root x=100, y=1820)
        hc.on_pointer_motion(
            100,
            1820,
            t0,
            MenuLayout::Classic,
            50,
            win_rect,
            &hbs,
            &mut hover_idx,
            &mut flyout,
            classic_trigger,
        );
        assert_eq!(hover_idx, Some(2));
        assert!(hc.poll_timeout_ms(t0).unwrap() <= 16);
        assert_eq!(hc.take_due_op(t0 + Duration::from_millis(30)), None);
        assert_eq!(
            hc.take_due_op(t0 + Duration::from_millis(55)),
            Some(PendingHoverOp::ToggleAllPrograms)
        );

        // Once switched, disarm prevents immediate bounce-back while pointer stays on the row
        hc.disarm_all_programs();
        let t1 = t0 + Duration::from_millis(60);
        hc.on_pointer_motion(
            105,
            1820,
            t1,
            MenuLayout::Classic,
            50,
            win_rect,
            &hbs,
            &mut hover_idx,
            &mut flyout,
            classic_trigger,
        );
        assert_eq!(hc.take_due_op(t1 + Duration::from_millis(100)), None);

        // Leaving row re-arms it so hovering Back later works!
        let t2 = t1 + Duration::from_millis(120);
        hc.on_pointer_motion(
            100,
            1090,
            t2,
            MenuLayout::Classic,
            50,
            win_rect,
            &hbs,
            &mut hover_idx,
            &mut flyout,
            classic_trigger,
        );
        assert!(hc.all_programs_armed);
        let t3 = t2 + Duration::from_millis(10);
        hc.on_pointer_motion(
            100,
            1820,
            t3,
            MenuLayout::Classic,
            50,
            win_rect,
            &hbs,
            &mut hover_idx,
            &mut flyout,
            classic_trigger,
        );
        assert_eq!(
            hc.take_due_op(t3 + Duration::from_millis(55)),
            Some(PendingHoverOp::ToggleAllPrograms)
        );
    }

    #[test]
    fn test_hover_timer_places_control_panel_recent_and_power_flyouts() {
        let mut hc = HoverController::new();
        let hbs = sample_classic_hitboxes();
        let win_rect = [0, 1000, 814, 980];
        let mut hover_idx = None;
        let mut flyout = None;
        let t0 = Instant::now();

        // 1. Control Panel ▸ hover
        hc.on_pointer_motion(
            600,
            1450,
            t0,
            MenuLayout::Classic,
            50,
            win_rect,
            &hbs,
            &mut hover_idx,
            &mut flyout,
            classic_trigger,
        );
        let op = hc.take_due_op(t0 + Duration::from_millis(55));
        assert!(matches!(
            op,
            Some(PendingHoverOp::OpenFlyout {
                kind: FlyoutKind::ControlPanel,
                ..
            })
        ));

        // 2. Recent Items ▸ hover
        let t1 = t0 + Duration::from_millis(80);
        hc.on_pointer_motion(
            600,
            1320,
            t1,
            MenuLayout::Classic,
            50,
            win_rect,
            &hbs,
            &mut hover_idx,
            &mut flyout,
            classic_trigger,
        );
        let op2 = hc.take_due_op(t1 + Duration::from_millis(55));
        assert!(matches!(
            op2,
            Some(PendingHoverOp::OpenFlyout {
                kind: FlyoutKind::RecentItems,
                ..
            })
        ));

        // 3. Power ▸ split arrow hover
        let t2 = t1 + Duration::from_millis(80);
        hc.on_pointer_motion(
            710,
            1840,
            t2,
            MenuLayout::Classic,
            50,
            win_rect,
            &hbs,
            &mut hover_idx,
            &mut flyout,
            classic_trigger,
        );
        let op3 = hc.take_due_op(t2 + Duration::from_millis(55));
        assert!(matches!(
            op3,
            Some(PendingHoverOp::OpenFlyout {
                kind: FlyoutKind::Power { exclude_main: true },
                ..
            })
        ));
    }

    #[test]
    fn test_diagonal_move_into_flyout_keeps_flyout_alive_and_tracks_row_hover() {
        let mut hc = HoverController::new();
        let hbs = sample_classic_hitboxes();
        let win_rect = [0, 1000, 814, 980];
        let mut hover_idx = Some(6);
        let items = build_control_panel_flyout(&crate::catalog::load_control_panel());
        let mut no_eng = None;
        let open = layout_flyout(
            FlyoutKind::ControlPanel,
            items,
            [520, 1436, 290, 64],
            win_rect,
            3840,
            2160,
            2.0,
            12,
            24,
            &mut no_eng,
        );
        // Must be flush to right edge of Start Menu (x = 814) and clamped inside 3840x2160!
        assert_eq!(open.rect[0], 814);
        assert!(open.rect[1] + open.rect[3] <= 2160);
        let fly_rx = open.rect[0] + 40;
        let fly_ry = open.rect[1] + open.item_rects[2][1] + 10;
        let mut flyout = Some(open);

        let t0 = Instant::now();
        // Diagonal sweep briefly crosses "Settings" row on main menu (15 ms < 50 ms hover_ms)
        hc.on_pointer_motion(
            780,
            1520,
            t0,
            MenuLayout::Classic,
            50,
            win_rect,
            &hbs,
            &mut hover_idx,
            &mut flyout,
            classic_trigger,
        );
        assert!(matches!(
            hc.pending.as_ref().map(|p| &p.op),
            Some(PendingHoverOp::CloseFlyout)
        ));

        // 15 ms later pointer arrives inside the flyout -> CloseFlyout cancelled, row 2 hovered!
        let t1 = t0 + Duration::from_millis(15);
        let eff = hc.on_pointer_motion(
            fly_rx,
            fly_ry,
            t1,
            MenuLayout::Classic,
            50,
            win_rect,
            &hbs,
            &mut hover_idx,
            &mut flyout,
            classic_trigger,
        );
        assert!(hc.pending.is_none(), "entering flyout must cancel CloseFlyout");
        assert!(eff.repaint_flyout);
        assert_eq!(flyout.as_ref().unwrap().hovered_idx, Some(2));
        assert_eq!(hc.take_due_op(t1 + Duration::from_millis(200)), None);
    }

    #[test]
    fn test_moving_to_non_flyout_row_dismisses_flyout_after_hover_ms() {
        let mut hc = HoverController::new();
        let hbs = sample_classic_hitboxes();
        let win_rect = [0, 1000, 814, 980];
        let mut hover_idx = None;
        let mut no_eng = None;
        let open = layout_flyout(
            FlyoutKind::ControlPanel,
            build_control_panel_flyout(&crate::catalog::load_control_panel()),
            [520, 1436, 290, 64],
            win_rect,
            3840,
            2160,
            2.0,
            12,
            24,
            &mut no_eng,
        );
        let mut flyout = Some(open);
        let t0 = Instant::now();

        // Move onto "Settings" (non-flyout row) and rest for > 50 ms
        hc.on_pointer_motion(
            600,
            1520,
            t0,
            MenuLayout::Classic,
            50,
            win_rect,
            &hbs,
            &mut hover_idx,
            &mut flyout,
            classic_trigger,
        );
        assert_eq!(hc.take_due_op(t0 + Duration::from_millis(20)), None);
        assert_eq!(
            hc.take_due_op(t0 + Duration::from_millis(55)),
            Some(PendingHoverOp::CloseFlyout)
        );
    }

    #[test]
    fn test_flyout_keyboard_navigation_skips_separators() {
        let items = build_power_flyout(Some("shutdown"));
        let mut no_eng = None;
        let mut fly = layout_flyout(
            FlyoutKind::Power { exclude_main: true },
            items,
            [692, 1812, 42, 58],
            [0, 1000, 814, 980],
            3840,
            2160,
            2.0,
            12,
            24,
            &mut no_eng,
        );
        fly.select_first();
        assert_eq!(fly.selected_idx, Some(0)); // Switch user
        assert!(fly.step_selection(true));
        assert_eq!(fly.selected_idx, Some(1)); // Lock
        assert!(fly.step_selection(true));
        assert_eq!(fly.selected_idx, Some(2)); // Log off
        assert!(fly.step_selection(true));
        // Index 3 is Separator -> must skip directly to index 4 (Restart)!
        assert_eq!(fly.selected_idx, Some(4));
        assert!(fly.step_selection(false));
        assert_eq!(fly.selected_idx, Some(2));
    }

    #[test]
    fn test_recent_items_and_jump_list_builders() {
        let rf = vec![RecentFile {
            path: PathBuf::from("/tmp/report.txt"),
            title: "report.txt".into(),
            subtitle: "Documents".into(),
        }];
        let items = build_recent_items_flyout(&rf);
        assert_eq!(items.len(), 1);
        assert!(items[0].is_selectable());

        let empty = build_recent_items_flyout(&[]);
        assert_eq!(empty.len(), 1);
        assert!(!empty[0].is_selectable());
        assert_eq!(empty[0].label, "(Empty)");
    }

    #[test]
    fn test_app_jump_list_and_all_programs_folder_flyouts() {
        use crate::catalog::{app_has_sub, DesktopAction};
        let apps = vec![
            DesktopApp {
                id: "steam.desktop".into(),
                name: "Steam".into(),
                generic: "Games".into(),
                exec: "/usr/bin/steam %U".into(),
                icon: "steam".into(),
                category: "Games".into(),
                categories: vec!["Game".into()],
                comment: String::new(),
                keywords: String::new(),
                path: PathBuf::from("/tmp/steam.desktop"),
                workdir: String::new(),
                terminal: false,
                actions: vec![DesktopAction {
                    name: "Friends".into(),
                    exec: "steam steam://open/friends".into(),
                    icon: String::new(),
                }],
            },
            DesktopApp {
                id: "game1.desktop".into(),
                name: "Space Arena".into(),
                generic: "Game".into(),
                exec: "steam steam://rungameid/12345".into(),
                icon: "applications-games".into(),
                category: "Games".into(),
                categories: vec!["Game".into()],
                comment: String::new(),
                keywords: String::new(),
                path: PathBuf::from("/tmp/game1.desktop"),
                workdir: String::new(),
                terminal: false,
                actions: Vec::new(),
            },
        ];
        assert!(app_has_sub(&apps[0], &apps));
        assert!(!app_has_sub(&apps[1], &apps));

        let jl = build_app_jump_list_flyout(&apps[0], &apps);
        // [Space Arena, Separator, Friends]
        assert_eq!(jl.len(), 3);
        assert_eq!(jl[0].label, "Space Arena");
        assert!(jl[1].is_separator);
        assert_eq!(jl[2].label, "Friends");

        let no_order = HashMap::new();
        let games_folder = build_folder_flyout("Games", &apps, &no_order);
        assert_eq!(games_folder.len(), 2);

        let links_folder = build_folder_flyout("NFUA OS Links", &apps, &no_order);
        assert_eq!(links_folder.len(), NFUA_OS_LINKS.len());
    }

    #[test]
    fn test_switching_between_flyouts_after_hover_ms() {
        let mut hc = HoverController::new();
        let hbs = sample_classic_hitboxes();
        let win_rect = [0, 1000, 814, 980];
        let mut hover_idx = None;
        let mut no_eng = None;
        let cp_open = layout_flyout(
            FlyoutKind::ControlPanel,
            build_control_panel_flyout(&crate::catalog::load_control_panel()),
            [520, 1436, 290, 64],
            win_rect,
            3840,
            2160,
            2.0,
            12,
            24,
            &mut no_eng,
        );
        let mut flyout = Some(cp_open);
        let t0 = Instant::now();

        // Hover over Recent Items ▸ while Control Panel flyout is open
        hc.on_pointer_motion(
            600,
            1320,
            t0,
            MenuLayout::Classic,
            50,
            win_rect,
            &hbs,
            &mut hover_idx,
            &mut flyout,
            classic_trigger,
        );
        assert_eq!(hc.take_due_op(t0 + Duration::from_millis(25)), None);
        assert!(matches!(
            hc.take_due_op(t0 + Duration::from_millis(55)),
            Some(PendingHoverOp::OpenFlyout {
                kind: FlyoutKind::RecentItems,
                ..
            })
        ));
    }

    #[test]
    fn test_modern_tooltip_hover_timer_and_clear() {
        let mut hc = HoverController::new();
        let hbs = vec![
            HitBox::new(100, 600, 72, 72, HitAction::PowerMenu, HitCursor::Pointer)
                .with_tooltip("Power"),
            HitBox::new(20, 20, 100, 40, HitAction::FocusSearch, HitCursor::Text),
        ];
        let win_rect = [100, 200, 700, 720];
        let mut hover_idx = None;
        let mut flyout = None;
        let t0 = Instant::now();

        hc.on_pointer_motion(
            220,
            820,
            t0,
            MenuLayout::Modern,
            50,
            win_rect,
            &hbs,
            &mut hover_idx,
            &mut flyout,
            |_| None,
        );
        assert_eq!(hover_idx, Some(0));
        assert!(hc.poll_timeout_ms(t0).unwrap() <= 16);
        assert!(!hc.check_tooltip_due(t0 + Duration::from_millis(100), &hbs));
        assert!(hc.check_tooltip_due(t0 + Duration::from_millis(260), &hbs));
        assert_eq!(
            hc.active_tooltip.as_ref().map(|(i, s)| (*i, s.as_str())),
            Some((0, "Power"))
        );

        // Moving to non-tooltip search box clears active tooltip immediately
        let eff = hc.on_pointer_motion(
            140,
            230,
            t0 + Duration::from_millis(300),
            MenuLayout::Modern,
            50,
            win_rect,
            &hbs,
            &mut hover_idx,
            &mut flyout,
            |_| None,
        );
        assert!(eff.repaint_main);
        assert!(hc.active_tooltip.is_none());
    }
}
