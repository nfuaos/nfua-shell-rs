//! Non-blocking hover flyout state machine, layout, and 200% HiDPI renderer for `nfua-startmenu-rs`.
//!
//! Works seamlessly alongside the Start Menu's active X11 pointer + keyboard grab
//! (`owner_events = true`) using unified root-coordinate hit testing so moving
//! diagonally from a Start Menu row into its flyout never drops hover or leaks grabs.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use nfua_common_rs::i18n::{self, MsgKey};
use nfua_common_rs::modern_ui::ModernTokens;
use nfua_common_rs::session::Leave;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{ThemeMode, UiStyle};

use crate::catalog::{
    app_sub_entries, ordered_folder_apps, ControlPanelEntry, DesktopApp, IconCache, RecentFile,
    Rgb, NFUA_OS_LINKS,
};
use crate::gfx::{
    blend_rgb, draw_app_icon, draw_link_icon, draw_rounded_rect, draw_text_centered_v,
    draw_vertical_gradient,
};
use crate::render_classic::{
    build_classic_palette_with_tokens, HitAction, HitBox, PageMode,
};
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
        run: PowerRun::Command(&["nfua-lockscreen", "--switch-user"]),
    },
    PowerDef {
        key: "lock",
        label: "Lock",
        first_group: true,
        run: PowerRun::Command(&["loginctl", "lock-session"]),
    },
    PowerDef {
        key: "logoff",
        label: "Sign out",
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

impl PowerDef {
    /// Localized display label for this power entry honoring the active NFUA OS locale.
    pub fn localized_label(&self) -> &'static str {
        match self.key {
            "switch" => i18n::tr("Switch user"),
            "lock" => i18n::t(MsgKey::Lock),
            "logoff" => i18n::t(MsgKey::SignOut),
            "restart" => i18n::t(MsgKey::Restart),
            "shutdown" => i18n::t(MsgKey::ShutDown),
            "sleep" => i18n::t(MsgKey::Sleep),
            _ => self.label,
        }
    }
}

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
    pub pinned: bool,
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

/// Padding (px) added above and below the open flyout's near edge when building the safe
/// triangle, so a glide aimed at the flyout's first / last row still counts.
pub const SAFE_TRIANGLE_PAD_PX: i32 = 6;

/// Exact 2D point-in-triangle test (barycentric sign test in integer-exact `i64` arithmetic;
/// points on an edge count as inside). Degenerate (zero-area) triangles contain only points on
/// their segment.
pub fn point_in_triangle(p: (i32, i32), a: (i32, i32), b: (i32, i32), c: (i32, i32)) -> bool {
    let cross = |o: (i32, i32), u: (i32, i32), v: (i32, i32)| -> i64 {
        (i64::from(u.0) - i64::from(o.0)) * (i64::from(v.1) - i64::from(o.1))
            - (i64::from(u.1) - i64::from(o.1)) * (i64::from(v.0) - i64::from(o.0))
    };
    let d1 = cross(a, b, p);
    let d2 = cross(b, c, p);
    let d3 = cross(c, a, p);
    let has_neg = d1 < 0 || d2 < 0 || d3 < 0;
    let has_pos = d1 > 0 || d2 > 0 || d3 > 0;
    if has_neg && has_pos {
        return false;
    }
    if d1 == 0 && d2 == 0 && d3 == 0 {
        // Degenerate triangle: inside only when on the bounding segment of the three points.
        let (xs, ys) = ([a.0, b.0, c.0], [a.1, b.1, c.1]);
        let (x0, x1) = (*xs.iter().min().unwrap(), *xs.iter().max().unwrap());
        let (y0, y1) = (*ys.iter().min().unwrap(), *ys.iter().max().unwrap());
        return (x0..=x1).contains(&p.0) && (y0..=y1).contains(&p.1);
    }
    true
}

/// The safe triangle from `apex` (where the pointer left the owning trigger row, or its previous
/// position while gliding) to the two near corners of the flyout `rect` (`[x, y, w, h]` in root
/// coordinates), padded vertically by [`SAFE_TRIANGLE_PAD_PX`]. The near edge is the flyout's left
/// edge when it opens to the right of the apex and its right edge when it opens to the left.
pub fn safe_triangle(apex: (i32, i32), rect: [i32; 4]) -> [(i32, i32); 3] {
    let near_x = if apex.0 <= rect[0] { rect[0] } else { rect[0] + rect[2] - 1 };
    let top = rect[1] - SAFE_TRIANGLE_PAD_PX;
    let bottom = rect[1] + rect[3] - 1 + SAFE_TRIANGLE_PAD_PX;
    [apex, (near_x, top), (near_x, bottom)]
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
///
/// **Safe triangle:** while a hover-opened flyout is open, the pointer may glide diagonally from
/// its owning trigger row across other rows towards the flyout. Each motion is tested against the
/// triangle from the previous pointer position (on the owning row, or already gliding) to the
/// flyout's near corners ([`safe_triangle`]); inside it nothing switches or closes. A move that
/// leaves the triangle (straight down the menu, away from the flyout) falls back to the normal
/// `hover_ms` switch / dismiss. Pinned (click-opened) flyouts never auto-close either way.
#[derive(Debug)]
pub struct HoverController {
    pub pending: Option<PendingHover>,
    pub all_programs_armed: bool,
    pub tooltip_hover: Option<(usize, Instant)>,
    pub active_tooltip: Option<(usize, String)>,
    /// Root position of the previous motion event.
    pub last_root_pos: Option<(i32, i32)>,
    /// Apex of the safe triangle: the last point on the owning trigger row (or the previous point
    /// of a glide still inside the triangle) and the flyout kind that row opens.
    pub safe_anchor: Option<((i32, i32), FlyoutKind)>,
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
            last_root_pos: None,
            safe_anchor: None,
        }
    }

    pub fn reset(&mut self) {
        self.pending = None;
        self.all_programs_armed = true;
        self.tooltip_hover = None;
        self.active_tooltip = None;
        self.last_root_pos = None;
        self.safe_anchor = None;
    }

    /// True while the pointer at `p` glides inside the safe triangle towards the hover-opened
    /// `fly` from the recorded anchor (only for the flyout the anchor's row owns).
    pub fn in_safe_triangle(&self, p: (i32, i32), fly: &OpenFlyout) -> bool {
        if fly.pinned {
            return false;
        }
        let Some((apex, kind)) = self.safe_anchor.as_ref() else { return false };
        if *kind != fly.kind || *apex == p {
            return false;
        }
        let [a, b, c] = safe_triangle(*apex, fly.rect);
        point_in_triangle(p, a, b, c)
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
        let eff = self.motion_inner(
            root_x,
            root_y,
            now,
            layout,
            hover_ms,
            win_rect,
            hit_boxes,
            hover_idx,
            open_flyout,
            trigger_for_hb,
        );
        self.last_root_pos = Some((root_x, root_y));
        eff
    }

    #[allow(clippy::too_many_arguments)]
    fn motion_inner(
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
        // Safe triangle: is this motion a glide from the anchor towards the hover-opened flyout?
        let gliding = open_flyout
            .as_ref()
            .filter(|f| !f.contains_root(root_x, root_y))
            .map(|f| self.in_safe_triangle((root_x, root_y), f))
            .unwrap_or(false);

        // 1. Flyout sits ABOVE main window in Z-order: check flyout bounds FIRST!
        if let Some(ref mut fly) = open_flyout {
            if fly.contains_root(root_x, root_y) {
                // Entering/moving inside flyout cancels any pending close/switch immediately!
                self.pending = None;
                self.safe_anchor = None;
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

            let fly_pinned = open_flyout.as_ref().map(|f| f.pinned).unwrap_or(false);

            // Remember the apex for the next motion: the point on a row that owns a flyout, or
            // the current point while the glide is still inside the triangle.
            let owner_kind = match &trigger {
                Some(HoverTrigger::Flyout(kind)) => Some(kind.clone()),
                _ => None,
            };
            let owns_open = owner_kind.is_some() && owner_kind.as_ref() == open_flyout.as_ref().map(|f| &f.kind);
            if gliding && !owns_open {
                // Gliding diagonally across other rows towards the hover-opened flyout: keep it
                // alive and never switch away mid-glide.
                if let Some((apex, _)) = self.safe_anchor.as_mut() {
                    *apex = (root_x, root_y);
                }
                self.pending = None;
                return eff;
            }
            self.safe_anchor = owner_kind.map(|k| ((root_x, root_y), k));

            match trigger {
                Some(HoverTrigger::ToggleAllPrograms) => {
                    if self.all_programs_armed {
                        self.schedule(PendingHoverOp::ToggleAllPrograms, now, hover_ms);
                    } else if open_flyout.is_some() && !fly_pinned {
                        self.schedule(PendingHoverOp::CloseFlyout, now, hover_ms);
                    } else {
                        self.pending = None;
                    }
                }
                Some(HoverTrigger::Flyout(kind)) => {
                    if open_flyout.as_ref().map(|f| &f.kind) == Some(&kind) {
                        // Pointer returned to the owning trigger row: keep flyout alive!
                        self.pending = None;
                    } else if !fly_pinned {
                        if let Some(hb) = new_hover.and_then(|i| hit_boxes.get(i)) {
                            let anchor_root = [win_rect[0] + hb.x, win_rect[1] + hb.y, hb.w, hb.h];
                            self.schedule(
                                PendingHoverOp::OpenFlyout { kind, anchor_root },
                                now,
                                hover_ms,
                            );
                        }
                    }
                }
                None => {
                    if open_flyout.is_some() && !fly_pinned {
                        // Diagonal grace: wait `hover_ms` before closing hover-opened flyouts.
                        // Click-opened (pinned) flyouts like Modern Power never auto-close on hover!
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
        if gliding {
            // Still on the way to the flyout (it may reach past the menu's edge): keep it alive.
            if matches!(self.pending.as_ref().map(|p| &p.op), Some(PendingHoverOp::CloseFlyout)) {
                self.pending = None;
            }
            if let Some((apex, _)) = self.safe_anchor.as_mut() {
                *apex = (root_x, root_y);
            }
        } else {
            self.safe_anchor = None;
        }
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
            .with_icon(f.kind.icon_name())
        })
        .collect();
    if items.is_empty() {
        items.push(FlyoutItem::disabled(i18n::tr("(Empty)")));
    }
    items
}

pub fn build_control_panel_flyout(cp_items: &[ControlPanelEntry]) -> Vec<FlyoutItem> {
    let mut items: Vec<FlyoutItem> = cp_items
        .iter()
        .map(|cp| {
            let label = i18n::tr_dyn(&cp.name);
            FlyoutItem::action(label.as_ref(), FlyoutAction::RunControlPanel(cp.id.clone()))
                .with_icon(&cp.icon)
        })
        .collect();
    if items.is_empty() {
        items.push(FlyoutItem::disabled(i18n::tr("(Empty)")));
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
            d.localized_label(),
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
        let mut it = FlyoutItem::action(
            d.localized_label(),
            FlyoutAction::PowerAction(d.key.to_string()),
        );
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
        items.push(FlyoutItem::disabled(i18n::tr("(Empty)")));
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
                FlyoutItem::action(i18n::tr(lk.label), FlyoutAction::OpenLink(lk.url))
                    .with_link_idx(idx)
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
        items.push(FlyoutItem::disabled(i18n::tr("(Empty)")));
    }
    items
}

// ---------------------------------------------------------------------------
// Flyout Layout & Exact Screen Clamping (Single + Multi-Column)
// ---------------------------------------------------------------------------

/// Classic geometry (sharp classic flyouts; unchanged 1:1 layout).
#[cfg(test)]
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
    layout_flyout_styled(
        kind, items, anchor_root, win_rect, scr_w, scr_h, scale, font_px, icon_size, text_engine,
        false,
    )
}

/// Gap (logical px) between the Modern Power popup's bottom edge and the footer bar top.
pub const MODERN_POWER_GAP_LPX: i32 = 8;
/// Corner radius (logical px) of Modern (Titanium Neon) flyout popups.
pub const MODERN_FLYOUT_RADIUS_LPX: i32 = 10;

/// Modern (Titanium Neon) flyouts are used only for the Modern layout under `UiStyle::Modern`;
/// the Classic layout and the Classic UI style keep their sharp 1:1 flyouts.
pub fn flyout_uses_modern(layout: MenuLayout, ui_style: UiStyle) -> bool {
    layout == MenuLayout::Modern && ui_style.is_modern()
}

/// X11 SHAPE radius in physical px for a flyout window (`0` = plain rectangle).
pub fn flyout_shape_radius_px(modern: bool, w: i32, h: i32, scale: f32) -> i32 {
    if modern {
        ModernTokens::radius_px(MODERN_FLYOUT_RADIUS_LPX, w, h, scale)
    } else {
        0
    }
}

/// Flyout colors (surface, hairline, ink, divider, hover pill).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlyoutColors {
    /// Color behind the rounded shape (anti-aliased edge blend target).
    pub outside: Rgb,
    pub bg: Rgb,
    pub border: Rgb,
    pub fg: Rgb,
    pub dis_fg: Rgb,
    pub sep: Rgb,
    pub sel_bg: Rgb,
    pub sel_border: Rgb,
    pub danger: Rgb,
}

/// Titanium Neon popup colors from the shared Modern design tokens, matching the
/// Modern Start Menu panel (and the shell-wide Modern context menus).
pub fn modern_flyout_colors(tok: &ModernTokens) -> FlyoutColors {
    FlyoutColors {
        outside: tok.canvas,
        bg: tok.card,
        border: tok.border_strong,
        fg: tok.text,
        dis_fg: tok.muted,
        sep: tok.border,
        sel_bg: tok.accent_soft,
        sel_border: nfua_common_rs::modern_ui::mix_rgb(tok.accent_soft, tok.accent, 0.55),
        danger: tok.danger,
    }
}

/// Modern geometry: anchored above the footer cell `anchor_root` (`[x, footer_top, w, h]`)
/// with a clean `MODERN_POWER_GAP_LPX` gap and zero overlap; roomier rounded rows.
#[allow(clippy::too_many_arguments)]
pub fn layout_flyout_styled(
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
    modern: bool,
) -> OpenFlyout {
    let p = |v: i32| ((v as f32) * scale).round() as i32;
    let left_style = kind.is_left_style();
    let has_icons = items
        .iter()
        .any(|it| it.icon.is_some() || it.link_idx.is_some());

    let pad = if modern { p(6) } else { p(4) };
    let col_gap = p(5);
    let row_h = if left_style {
        p(icon_size.max(20) + 6)
    } else if modern {
        p(30)
    } else {
        p(26)
    };
    let sep_h = if modern { p(9) } else { p(8) };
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
    let max_col_w = if matches!(kind, FlyoutKind::ControlPanel) {
        p(400)
    } else {
        p(320)
    };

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
            let gap = if modern { p(MODERN_POWER_GAP_LPX) } else { p(4) };
            let y = (anchor_root[1] - fh - gap).clamp(0, (work_bottom - fh).max(0));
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
        pinned: false,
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

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn paint_flyout(
    surface: &mut ShmSurface,
    flyout: &OpenFlyout,
    engine: &mut Option<TextEngine>,
    icons: &mut IconCache,
    cfg: &MenuSettings,
    theme_mode: ThemeMode,
    ui_style: UiStyle,
    accent: Rgb,
    scale: f32,
) {
    paint_flyout_with_tokens(
        surface, flyout, engine, icons, cfg, theme_mode, ui_style, accent, None, scale,
    );
}

#[allow(clippy::too_many_arguments)]
pub fn paint_flyout_with_tokens(
    surface: &mut ShmSurface,
    flyout: &OpenFlyout,
    engine: &mut Option<TextEngine>,
    icons: &mut IconCache,
    cfg: &MenuSettings,
    theme_mode: ThemeMode,
    ui_style: UiStyle,
    accent: Rgb,
    tokens: Option<&ModernTokens>,
    scale: f32,
) {
    if flyout_uses_modern(cfg.layout, ui_style) {
        if let Some(tok) = tokens {
            paint_flyout_modern(surface, flyout, engine, icons, cfg, tok, scale);
        } else {
            let accent_hex = crate::render_modern::rgb_to_hex(accent);
            let tok = crate::render_modern::resolve_shell_modern_tokens(
                theme_mode == ThemeMode::Light,
                &accent_hex,
            );
            paint_flyout_modern(surface, flyout, engine, icons, cfg, &tok, scale);
        }
        return;
    }
    let p = |v: i32| ((v as f32) * scale).round() as i32;
    let w = surface.width() as i32;
    let h = surface.height() as i32;
    let dark = theme_mode == ThemeMode::Dark;
    let pal = build_classic_palette_with_tokens(theme_mode, &cfg.left_theme, accent, tokens);

    // Exact Python RIGHT_LOOKS / LEFT_LOOKS menu colors (with 1-click theme override support)
    let (bg, border, fg, dis_fg, sep_col, sel_bg, sel_border, light_grad) = if flyout.left_style {
        (
            pal.left_bg,
            pal.flyout_left_border,
            pal.left_text,
            pal.flyout_left_dis,
            pal.left_line,
            pal.left_sel,
            pal.left_sel_border,
            pal.is_light_left,
        )
    } else {
        (
            pal.flyout_right_bg,
            pal.flyout_right_border,
            pal.flyout_right_fg,
            pal.flyout_right_dis,
            pal.flyout_right_sep,
            pal.flyout_right_sel,
            pal.flyout_right_sel_border,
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
            if let Some(tok) = tokens {
                nfua_common_rs::theme::ensure_visible_on_bg(tok.danger, sel_bg, 4.5)
            } else if dark {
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

/// Titanium Neon flyout renderer: rounded card + hairline, rounded hover pills, inset dividers.
/// The window itself gets a matching X11 SHAPE mask (`flyout_shape_radius_px`).
pub fn paint_flyout_modern(
    surface: &mut ShmSurface,
    flyout: &OpenFlyout,
    engine: &mut Option<TextEngine>,
    icons: &mut IconCache,
    cfg: &MenuSettings,
    tok: &ModernTokens,
    scale: f32,
) {
    let p = |v: i32| ((v as f32) * scale).round() as i32;
    let w = surface.width() as i32;
    let h = surface.height() as i32;
    let c = modern_flyout_colors(tok);
    let bw = scale.max(1.0);
    let r = flyout_shape_radius_px(true, w, h, scale) as f32;

    surface.clear(c.outside);
    draw_rounded_rect(surface, 0, 0, w, h, r, c.bg, Some((c.border, bw)));
    if flyout.cols > 1 {
        for col in 1..flyout.cols {
            let div_x = flyout.pad
                + (col as i32) * flyout.col_w
                + (col as i32 - 1) * flyout.col_gap
                + flyout.col_gap / 2;
            surface.fill_rect(div_x, flyout.pad + p(4), 1, (h - flyout.pad * 2 - p(8)).max(1), c.sep);
        }
    }

    let f_lpx = cfg.font_px.clamp(11, 16) as f32;
    let ico_sz = if flyout.left_style {
        p(cfg.icon_size.clamp(16, 26))
    } else {
        p(16)
    };
    let active = flyout.active_idx();
    let pill_r = p(6) as f32;

    for (idx, (item, rect)) in flyout.items.iter().zip(flyout.item_rects.iter()).enumerate() {
        let [rx, ry, rw, rh] = *rect;
        if item.is_separator {
            surface.fill_rect(rx + p(10), ry + rh / 2, (rw - p(20)).max(1), 1, c.sep);
            continue;
        }
        let is_pressed =
            flyout.pressed_idx == Some(idx) && flyout.hovered_idx == Some(idx) && item.is_selectable();
        let is_hot = active == Some(idx) && item.is_selectable();
        if is_pressed {
            let fill = blend_rgb(c.sel_border, c.sel_bg, 0.30);
            draw_rounded_rect(surface, rx, ry + p(1), rw, rh - p(2), pill_r, fill, Some((c.sel_border, bw)));
        } else if is_hot {
            draw_rounded_rect(surface, rx, ry + p(1), rw, rh - p(2), pill_r, c.sel_bg, Some((c.sel_border, bw)));
        }

        let mut tx = rx + p(12);
        if flyout.has_icons {
            let ix = rx + p(8);
            let iy = ry + (rh - ico_sz) / 2;
            if let Some(lidx) = item.link_idx {
                if let Some(link) = NFUA_OS_LINKS.get(lidx) {
                    draw_link_icon(surface, icons, engine, link, ix, iy, ico_sz, scale);
                }
            } else if let Some(ref ic_name) = item.icon {
                draw_app_icon(surface, icons, engine, ic_name, &item.label, ix, iy, ico_sz, scale);
            }
            tx = ix + ico_sz + p(10);
        }
        let text_col = if !item.enabled {
            c.dis_fg
        } else if item.danger && is_hot {
            c.danger
        } else {
            c.fg
        };
        draw_text_centered_v(
            surface,
            engine,
            tx,
            ry,
            rh,
            rx + rw - p(10),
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
        assert_eq!(fly.selected_idx, Some(2)); // Sign out
        assert!(fly.step_selection(true));
        // Index 3 is Separator -> must skip directly to index 4 (Restart)!
        assert_eq!(fly.selected_idx, Some(4));
        assert!(fly.step_selection(false));
        assert_eq!(fly.selected_idx, Some(2));
    }

    #[test]
    fn test_recent_items_and_jump_list_builders() {
        let rf = vec![RecentFile::new(
            PathBuf::from("/tmp/report.txt"),
            "Documents".into(),
            crate::catalog::FileKind::Document,
        )];
        let items = build_recent_items_flyout(&rf);
        assert_eq!(items.len(), 1);
        assert!(items[0].is_selectable());

        let mk = |p: &str| {
            let ext = p.rsplit('.').next().unwrap_or_default();
            RecentFile::new(PathBuf::from(p), String::new(), crate::catalog::FileKind::from_extension(ext))
        };
        let mixed = build_recent_items_flyout(&[
            mk("/tmp/Snip_20261205_230401_109.png"),
            mk("/tmp/clip.mp4"),
            mk("/tmp/report.txt"),
        ]);
        assert_eq!(mixed[0].icon.as_deref(), Some("image-x-generic"));
        assert_eq!(mixed[1].icon.as_deref(), Some("video-x-generic"));
        assert_eq!(mixed[2].icon.as_deref(), Some("text-x-generic"));

        let _lock = crate::settings::I18N_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev_locale = i18n::active_locale();
        let _ = i18n::set_active_locale("en");
        let empty = build_recent_items_flyout(&[]);
        assert_eq!(empty.len(), 1);
        assert!(!empty[0].is_selectable());
        assert_eq!(empty[0].label, "(Empty)");
        let _ = i18n::set_active_locale(&prev_locale);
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
                name_en: String::new(),
                search_alt: String::new(),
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
                name_en: String::new(),
                search_alt: String::new(),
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

    #[test]
    fn test_pinned_modern_power_flyout_never_auto_closes_on_motion() {
        let mut hc = HoverController::new();
        let hbs = vec![
            HitBox::new(500, 620, 44, 44, HitAction::PowerMenu, HitCursor::Arrow),
        ];
        let win_rect = [100, 100, 600, 700];
        let mut hover_idx = None;
        let mut no_eng = None;
        let mut open = layout_flyout_styled(
            FlyoutKind::Power { exclude_main: false },
            build_power_flyout(None),
            [600, 700, 44, 64],
            win_rect,
            3840,
            2160,
            2.0,
            12,
            24,
            &mut no_eng,
            true,
        );
        open.pinned = true;
        let mut flyout = Some(open);
        let t0 = Instant::now();

        // Moving pointer across the gap between Power button and Power popup in Modern mode
        // must NEVER schedule CloseFlyout (previously vanished after 50 ms!).
        hc.on_pointer_motion(
            620,
            715,
            t0,
            MenuLayout::Modern,
            50,
            win_rect,
            &hbs,
            &mut hover_idx,
            &mut flyout,
            |_| None,
        );
        assert_eq!(hc.take_due_op(t0 + Duration::from_millis(500)), None);
        assert!(flyout.is_some());

        // Moving pointer into the popup itself highlights the hovered item cleanly
        let fly_rect = flyout.as_ref().unwrap().rect;
        let eff = hc.on_pointer_motion(
            fly_rect[0] + fly_rect[2] / 2,
            fly_rect[1] + 24,
            t0 + Duration::from_millis(80),
            MenuLayout::Modern,
            50,
            win_rect,
            &hbs,
            &mut hover_idx,
            &mut flyout,
            |_| None,
        );
        assert!(eff.repaint_flyout);
        assert!(flyout.as_ref().unwrap().hovered_idx.is_some());
    }

    #[test]
    fn test_point_in_triangle_is_exact_on_edges_and_degenerate_cases() {
        let (a, b, c) = ((0, 0), (100, -50), (100, 150));
        assert!(point_in_triangle((50, 10), a, b, c));
        assert!(point_in_triangle((99, 140), a, b, c));
        assert!(point_in_triangle(a, a, b, c), "vertex");
        assert!(point_in_triangle((100, 0), a, b, c), "on the near edge");
        assert!(point_in_triangle((50, -25), a, b, c), "on the upper edge");
        assert!(!point_in_triangle((0, 10), a, b, c), "straight below the apex");
        assert!(!point_in_triangle((-1, 0), a, b, c), "behind the apex");
        assert!(!point_in_triangle((101, 0), a, b, c), "past the near edge");
        // Winding order does not matter.
        assert!(point_in_triangle((50, 10), a, c, b));
        // Degenerate: only the segment itself.
        assert!(point_in_triangle((5, 5), (0, 0), (10, 10), (20, 20)));
        assert!(!point_in_triangle((5, 6), (0, 0), (10, 10), (20, 20)));
        // Large root coordinates stay exact (i64 cross products).
        assert!(point_in_triangle((30_000, 1), (0, 0), (32_000, -32_000), (32_000, 32_000)));
        // Safe triangle uses the near edge on either side, padded by 6 px.
        let t = safe_triangle((600, 1460), [814, 1436, 400, 300]);
        assert_eq!(t, [(600, 1460), (814, 1430), (814, 1741)]);
        let t = safe_triangle((900, 500), [400, 450, 300, 200]);
        assert_eq!(t[1].0, 699, "flyout opening to the left: its right edge is near");
    }

    fn open_control_panel(win_rect: [i32; 4]) -> OpenFlyout {
        let mut no_eng = None;
        layout_flyout(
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
        )
    }

    #[test]
    fn test_safe_triangle_keeps_submenu_alive_on_slow_diagonal_glide() {
        let mut hc = HoverController::new();
        let hbs = sample_classic_hitboxes();
        let win_rect = [0, 1000, 814, 980];
        let mut hover_idx = None;
        let open = open_control_panel(win_rect);
        assert_eq!(open.rect[0], 814);
        let target = (open.rect[0] + 40, open.rect[1] + open.item_rects[3][1] + 10);
        let mut flyout = Some(open);
        let t0 = Instant::now();
        let motion = |hc: &mut HoverController, flyout: &mut Option<OpenFlyout>, hover_idx: &mut Option<usize>, x: i32, y: i32, t: Instant| {
            hc.on_pointer_motion(x, y, t, MenuLayout::Classic, 50, win_rect, &hbs, hover_idx, flyout, classic_trigger)
        };
        // Resting on the owning "Control Panel" row anchors the triangle.
        motion(&mut hc, &mut flyout, &mut hover_idx, 600, 1460, t0);
        assert!(hc.pending.is_none());
        assert_eq!(hc.last_root_pos, Some((600, 1460)));
        // Slow glide (40 ms per step, almost one hover_ms each) down-right across the
        // non-flyout "Settings" row towards the flyout: never a close, never a switch.
        let path = [(640, 1490), (680, 1515), (720, 1538), (760, 1552), (800, 1560)];
        let mut t = t0;
        for (i, &(x, y)) in path.iter().enumerate() {
            t += Duration::from_millis(40);
            motion(&mut hc, &mut flyout, &mut hover_idx, x, y, t);
            assert!(hc.pending.is_none(), "step {i} ({x},{y}): glide keeps the flyout alive");
            assert_eq!(hc.take_due_op(t + Duration::from_millis(500)), None);
            assert!(flyout.is_some());
        }
        assert_eq!(hover_idx, Some(7), "the row under the pointer still highlights");
        // Arriving in the flyout hovers its row; nothing is ever due.
        t += Duration::from_millis(40);
        motion(&mut hc, &mut flyout, &mut hover_idx, target.0, target.1, t);
        assert!(hc.pending.is_none());
        assert!(flyout.as_ref().unwrap().hovered_idx.is_some());
        assert_eq!(hc.take_due_op(t + Duration::from_secs(2)), None);
        assert!(hc.safe_anchor.is_none(), "inside the flyout the triangle is done");
    }

    #[test]
    fn test_vertical_move_outside_safe_triangle_switches_or_dismisses_after_hover_ms() {
        let hbs = sample_classic_hitboxes();
        let win_rect = [0, 1000, 814, 980];
        let t0 = Instant::now();

        // Straight down from the owning row onto "Settings": outside the triangle -> close.
        let mut hc = HoverController::new();
        let mut hover_idx = None;
        let mut flyout = Some(open_control_panel(win_rect));
        hc.on_pointer_motion(600, 1460, t0, MenuLayout::Classic, 50, win_rect, &hbs, &mut hover_idx, &mut flyout, classic_trigger);
        let t1 = t0 + Duration::from_millis(30);
        hc.on_pointer_motion(600, 1530, t1, MenuLayout::Classic, 50, win_rect, &hbs, &mut hover_idx, &mut flyout, classic_trigger);
        assert!(!hc.in_safe_triangle((600, 1530), flyout.as_ref().unwrap()));
        assert_eq!(hc.take_due_op(t1 + Duration::from_millis(20)), None, "still within hover_ms");
        assert_eq!(hc.take_due_op(t1 + Duration::from_millis(55)), Some(PendingHoverOp::CloseFlyout));

        // Straight up onto "Recent Items": outside the triangle -> switch to that flyout.
        let mut hc = HoverController::new();
        let mut hover_idx = None;
        let mut flyout = Some(open_control_panel(win_rect));
        hc.on_pointer_motion(600, 1460, t0, MenuLayout::Classic, 50, win_rect, &hbs, &mut hover_idx, &mut flyout, classic_trigger);
        hc.on_pointer_motion(600, 1420, t1, MenuLayout::Classic, 50, win_rect, &hbs, &mut hover_idx, &mut flyout, classic_trigger);
        let t2 = t1 + Duration::from_millis(30);
        hc.on_pointer_motion(600, 1330, t2, MenuLayout::Classic, 50, win_rect, &hbs, &mut hover_idx, &mut flyout, classic_trigger);
        assert_eq!(hc.take_due_op(t2 + Duration::from_millis(20)), None);
        assert!(matches!(
            hc.take_due_op(t2 + Duration::from_millis(55)),
            Some(PendingHoverOp::OpenFlyout { kind: FlyoutKind::RecentItems, .. })
        ));

        // A diagonal glide that turns away (back left, away from the flyout) leaves the triangle.
        let mut hc = HoverController::new();
        let mut hover_idx = None;
        let mut flyout = Some(open_control_panel(win_rect));
        hc.on_pointer_motion(600, 1460, t0, MenuLayout::Classic, 50, win_rect, &hbs, &mut hover_idx, &mut flyout, classic_trigger);
        hc.on_pointer_motion(650, 1510, t1, MenuLayout::Classic, 50, win_rect, &hbs, &mut hover_idx, &mut flyout, classic_trigger);
        assert!(hc.pending.is_none(), "first glide step is inside");
        hc.on_pointer_motion(560, 1530, t2, MenuLayout::Classic, 50, win_rect, &hbs, &mut hover_idx, &mut flyout, classic_trigger);
        assert_eq!(hc.take_due_op(t2 + Duration::from_millis(55)), Some(PendingHoverOp::CloseFlyout));
    }

    #[test]
    fn test_safe_triangle_never_applies_to_pinned_flyouts() {
        let hbs = sample_classic_hitboxes();
        let win_rect = [0, 1000, 814, 980];
        let mut hc = HoverController::new();
        let mut hover_idx = None;
        let mut open = open_control_panel(win_rect);
        open.pinned = true;
        let mut flyout = Some(open);
        let t0 = Instant::now();
        hc.on_pointer_motion(600, 1460, t0, MenuLayout::Classic, 50, win_rect, &hbs, &mut hover_idx, &mut flyout, classic_trigger);
        assert!(!hc.in_safe_triangle((650, 1505), flyout.as_ref().unwrap()));
        for (i, &(x, y)) in [(650, 1505), (600, 1530), (600, 1600)].iter().enumerate() {
            let t = t0 + Duration::from_millis(30 * (i as u64 + 1));
            hc.on_pointer_motion(x, y, t, MenuLayout::Classic, 50, win_rect, &hbs, &mut hover_idx, &mut flyout, classic_trigger);
            assert_ne!(hc.take_due_op(t + Duration::from_secs(1)), Some(PendingHoverOp::CloseFlyout));
        }
        assert!(flyout.is_some());
        hc.reset();
        assert!(hc.safe_anchor.is_none() && hc.last_root_pos.is_none());
    }

    #[test]
    fn control_panel_flyout_widens_up_to_400_lpx_for_long_ukrainian_labels() {
        let long_items = vec![FlyoutItem::action(
            "Центр мережевих підключень і спільного доступу",
            FlyoutAction::RunControlPanel("net.desktop".into()),
        )
        .with_icon("control-center")];
        let win_rect = [0, 500, 814, 980];
        let mut no_eng = None;
        let fly = layout_flyout(
            FlyoutKind::ControlPanel,
            long_items,
            [400, 700, 320, 64],
            win_rect,
            3840,
            2160,
            1.0,
            13,
            24,
            &mut no_eng,
        );
        assert!(
            fly.col_w > 320 && fly.col_w <= 400,
            "Control Panel flyout col_w should widen past 320 up to 400 lpx: {}",
            fly.col_w
        );
    }
}
