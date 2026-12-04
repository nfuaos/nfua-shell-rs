//! NFUA OS Event Viewer layout, state, hit-testing, and zero-flicker MIT-SHM renderer
//! using the official **C6 — Titanium Neon** (Code C Plush Shapes) design system.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use nfua_common_rs::modern_ui::{
    draw_card, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

use crate::icons::{self, Glyph};
use crate::journal::{
    self, BootInfo, EventStore, FilterState, LogKind, LogSpec, SortCol, TimeRange, UnitGroups,
    CRITICAL, ERROR, INFORMATION, WARNING,
};
use crate::palette::{Palette, Rgb, CLOSE_HOVER_RED};

/// How long a status bar message stays visible.
pub const STATUS_MSG_TTL: Duration = Duration::from_secs(8);
pub const UI_LPX: f32 = 12.0; // 9pt @ 96 DPI = exact Qt/Arial 9pt
pub const MONO_LPX: f32 = 12.0;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeNodeKind {
    Root,
    Folder,
    Log,
}

#[derive(Debug, Clone)]
pub struct TreeNode {
    pub key: String,
    pub label: String,
    pub kind: TreeNodeKind,
    pub depth: u8,
    pub parent: Option<String>,
    pub has_children: bool,
    pub icon_tint: TreeIconTint,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeIconTint {
    Root,
    Folder,
    Filter,
    Log,
    Unit,
    Saved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailsTab {
    General,
    Details,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailsView {
    Friendly,
    Text,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusTarget {
    Table,
    Tree,
    Search,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemePref {
    Auto,
    Dark,
    Light,
}

impl ThemePref {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "light" => Self::Light,
            "dark" => Self::Dark,
            _ => Self::Auto,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }

    pub fn resolve_light(self, system_light: bool) -> bool {
        match self {
            Self::Auto => system_light,
            Self::Dark => false,
            Self::Light => true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HitTarget {
    Menubar(usize),
    ToolbarBtn(&'static str),
    SevAll,
    SevToggle(u8),
    ClearFilter,
    TimeDropdown,
    SearchBox,
    SearchClear,
    TreeChevron(String),
    TreeRow(String),
    SplitLeft,
    SplitRight,
    SplitPreview,
    ColHeader(usize),
    ColDivider(usize),
    TableRow(usize),
    TableScrollbar,
    SummaryRow(usize),
    PreviewCopy,
    PreviewClose,
    PreviewTab(DetailsTab),
    PreviewMsgBox,
    DetailsRadio(DetailsView),
    DetailsScrollArea,
    DetailsSectionToggle(bool), // true = EventData, false = System
    ActionSection(String),
    ActionItem(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragKind {
    SplitLeft,
    SplitRight,
    SplitPreview,
    TableScroll { grab_off_y: i32 },
    ColResize { col: usize, start_x: i32, orig_w: i32 },
}

#[derive(Debug, Clone)]
pub struct SummaryEntry {
    pub cols: Vec<String>,
    pub level_icon: Option<u8>,
    pub log_icon: bool,
    pub bold: bool,
    pub target_key: Option<String>,
}

pub struct AppState {
    pub embedded: bool,
    pub width: u32,
    pub height: u32,
    pub scale: f32,
    pub light: bool,
    pub system_light: bool,
    pub theme_pref: ThemePref,
    pub accent_hex: String,

    // Pane visibility & sizes (logical px)
    pub show_tree: bool,
    pub show_actions: bool,
    pub show_preview: bool,
    pub left_w: i32,
    pub right_w: i32,
    pub preview_h: i32,

    // Columns (logical px widths & optional extra columns 5=User, 6=Message)
    pub col_widths: [i32; 7],
    pub show_user_col: bool,
    pub show_msg_col: bool,

    // Console tree & specs
    pub specs: HashMap<String, LogSpec>,
    pub tree_nodes: Vec<TreeNode>,
    pub expanded: HashSet<String>,
    pub selected_tree_key: String,
    pub tree_scroll: i32,
    pub custom_views: Vec<(String, String, LogSpec, FilterState)>,
    pub cached_unit_groups: UnitGroups,

    // Navigation history
    pub history: Vec<String>,
    pub hpos: usize,

    // Active log data
    pub store: EventStore,
    pub filter: FilterState,
    pub sort_col: SortCol,
    pub sort_desc: bool,
    pub view_rows: Vec<usize>,
    pub level_counts: [u64; 4],
    pub selected_view_row: Option<usize>,
    pub table_scroll: i32,
    pub last_click_row: Option<(usize, Instant)>,

    // Boots
    pub boots: Vec<BootInfo>,
    pub active_boot: Option<(String, String)>, // (boot_id, short_label)

    // Summary rows when Root or Folder selected
    pub summary_headers: Vec<String>,
    pub summary_rows: Vec<SummaryEntry>,
    pub summary_selected: Option<usize>,

    // Preview pane
    pub details_tab: DetailsTab,
    pub details_view: DetailsView,
    pub details_expand_data: bool,
    pub details_expand_sys: bool,
    pub msg_scroll: i32,
    pub details_scroll: i32,

    // Actions pane
    pub collapsed_actions: HashSet<String>,

    // Search input & focus
    pub focus: FocusTarget,
    pub search_cursor: usize,
    pub find_last_query: String,

    // Hover & drag state
    pub hover: Option<HitTarget>,
    pub active_menu_idx: Option<usize>,
    pub drag: Option<DragKind>,

    // Status bar transient message
    pub status_msg: Option<(String, Instant)>,

    // Computed hit zones from last frame
    pub hits: Vec<(Rect, HitTarget)>,
    pub menubar_rects: Vec<(i32, i32, i32, i32)>,
    pub table_rect: Rect,
    pub table_track_rect: Rect,
    pub table_thumb_rect: Rect,
    pub tree_rect: Rect,
    pub preview_msg_rect: Rect,
    pub details_area_rect: Rect,
    pub time_btn_rect: Rect,
    pub action_item_rects: HashMap<String, Rect>,
}

impl AppState {
    pub fn new(embedded: bool, width: u32, height: u32, scale: f32, light: bool, accent_hex: String) -> Self {
        let mut specs = HashMap::new();
        for sp in journal::standard_logs() {
            specs.insert(sp.key.clone(), sp);
        }
        let mut expanded = HashSet::new();
        expanded.insert("root".into());
        expanded.insert("folder:custom".into());
        expanded.insert("folder:main".into());

        let mut st = Self {
            embedded,
            width,
            height,
            scale,
            light,
            system_light: light,
            theme_pref: ThemePref::Auto,
            accent_hex,
            show_tree: !embedded,
            show_actions: true,
            show_preview: true,
            left_w: 268,
            right_w: 244,
            preview_h: 320,
            col_widths: [96, 152, 152, 84, 124, 100, 320],
            show_user_col: false,
            show_msg_col: true,
            specs,
            tree_nodes: Vec::new(),
            expanded,
            selected_tree_key: "system".into(),
            tree_scroll: 0,
            custom_views: Vec::new(),
            cached_unit_groups: HashMap::new(),
            history: vec!["system".into()],
            hpos: 0,
            store: EventStore::new(),
            filter: FilterState::default(),
            sort_col: SortCol::DateTime,
            sort_desc: true,
            view_rows: Vec::new(),
            level_counts: [0; 4],
            selected_view_row: None,
            table_scroll: 0,
            last_click_row: None,
            boots: Vec::new(),
            active_boot: None,
            summary_headers: Vec::new(),
            summary_rows: Vec::new(),
            summary_selected: None,
            details_tab: DetailsTab::General,
            details_view: DetailsView::Friendly,
            details_expand_data: true,
            details_expand_sys: true,
            msg_scroll: 0,
            details_scroll: 0,
            collapsed_actions: HashSet::new(),
            focus: FocusTarget::Table,
            search_cursor: 0,
            find_last_query: String::new(),
            hover: None,
            active_menu_idx: None,
            drag: None,
            status_msg: None,
            hits: Vec::new(),
            menubar_rects: Vec::new(),
            table_rect: Rect::default(),
            table_track_rect: Rect::default(),
            table_thumb_rect: Rect::default(),
            tree_rect: Rect::default(),
            preview_msg_rect: Rect::default(),
            details_area_rect: Rect::default(),
            time_btn_rect: Rect::default(),
            action_item_rects: HashMap::new(),
        };
        st.rebuild_tree(&HashMap::new());
        st
    }

    pub fn set_theme_pref(&mut self, pref: ThemePref) {
        self.theme_pref = pref;
        self.light = pref.resolve_light(self.system_light);
    }

    pub fn rebuild_tree(&mut self, unit_groups: &UnitGroups) {
        if !unit_groups.is_empty() {
            self.cached_unit_groups = unit_groups.clone();
        }
        let effective_groups = if unit_groups.is_empty() {
            &self.cached_unit_groups
        } else {
            unit_groups
        };
        let mut nodes = Vec::new();
        nodes.push(TreeNode {
            key: "root".into(),
            label: "Event Viewer (Local)".into(),
            kind: TreeNodeKind::Root,
            depth: 0,
            parent: None,
            has_children: true,
            icon_tint: TreeIconTint::Root,
        });
        nodes.push(TreeNode {
            key: "folder:custom".into(),
            label: "Custom Views".into(),
            kind: TreeNodeKind::Folder,
            depth: 1,
            parent: Some("root".into()),
            has_children: true,
            icon_tint: TreeIconTint::Folder,
        });
        nodes.push(TreeNode {
            key: "admin".into(),
            label: "Administrative Events".into(),
            kind: TreeNodeKind::Log,
            depth: 2,
            parent: Some("folder:custom".into()),
            has_children: false,
            icon_tint: TreeIconTint::Filter,
        });
        for (ckey, cname, _, _) in &self.custom_views {
            nodes.push(TreeNode {
                key: ckey.clone(),
                label: cname.clone(),
                kind: TreeNodeKind::Log,
                depth: 2,
                parent: Some("folder:custom".into()),
                has_children: false,
                icon_tint: TreeIconTint::Filter,
            });
        }
        nodes.push(TreeNode {
            key: "folder:main".into(),
            label: "System Logs".into(),
            kind: TreeNodeKind::Folder,
            depth: 1,
            parent: Some("root".into()),
            has_children: true,
            icon_tint: TreeIconTint::Folder,
        });
        for k in ["application", "security", "setup", "system", "crashes", "nfua_shell"] {
            if let Some(sp) = self.specs.get(k) {
                nodes.push(TreeNode {
                    key: sp.key.clone(),
                    label: sp.name.clone(),
                    kind: TreeNodeKind::Log,
                    depth: 2,
                    parent: Some("folder:main".into()),
                    has_children: false,
                    icon_tint: TreeIconTint::Log,
                });
            }
        }
        nodes.push(TreeNode {
            key: "folder:apps".into(),
            label: "Applications and Services Logs".into(),
            kind: TreeNodeKind::Folder,
            depth: 1,
            parent: Some("root".into()),
            has_children: true,
            icon_tint: TreeIconTint::Folder,
        });
        nodes.push(TreeNode {
            key: "kernel".into(),
            label: "Kernel".into(),
            kind: TreeNodeKind::Log,
            depth: 2,
            parent: Some("folder:apps".into()),
            has_children: false,
            icon_tint: TreeIconTint::Log,
        });
        for folder in ["Applications", "User Services", "System Services", "Other Units"] {
            if let Some(labels) = effective_groups.get(folder) {
                if labels.is_empty() {
                    continue;
                }
                let fkey = format!("folder:apps/{folder}");
                nodes.push(TreeNode {
                    key: fkey.clone(),
                    label: folder.into(),
                    kind: TreeNodeKind::Folder,
                    depth: 2,
                    parent: Some("folder:apps".into()),
                    has_children: true,
                    icon_tint: TreeIconTint::Folder,
                });
                let mut sorted_labels: Vec<&String> = labels.keys().collect();
                sorted_labels.sort_by_key(|s| s.to_ascii_lowercase());
                for label in sorted_labels {
                    let (sysu, useru) = &labels[label];
                    let ukey = format!("unit:{folder}/{label}");
                    self.specs.insert(
                        ukey.clone(),
                        LogSpec {
                            key: ukey.clone(),
                            name: label.clone(),
                            full_path: format!("Applications and Services Logs\\{folder}\\{label}"),
                            kind: LogKind::Unit,
                            system_units: sysu.clone(),
                            user_units: useru.clone(),
                            saved_path: None,
                        },
                    );
                    nodes.push(TreeNode {
                        key: ukey,
                        label: label.clone(),
                        kind: TreeNodeKind::Log,
                        depth: 3,
                        parent: Some(fkey.clone()),
                        has_children: false,
                        icon_tint: TreeIconTint::Unit,
                    });
                }
            }
        }
        // Saved logs folder if any saved logs exist
        let saved_keys: Vec<String> = self
            .specs
            .keys()
            .filter(|k| k.starts_with("saved:"))
            .cloned()
            .collect();
        if !saved_keys.is_empty() {
            nodes.push(TreeNode {
                key: "folder:saved".into(),
                label: "Saved Logs".into(),
                kind: TreeNodeKind::Folder,
                depth: 1,
                parent: Some("root".into()),
                has_children: true,
                icon_tint: TreeIconTint::Folder,
            });
            for sk in saved_keys {
                if let Some(sp) = self.specs.get(&sk) {
                    nodes.push(TreeNode {
                        key: sk,
                        label: sp.name.clone(),
                        kind: TreeNodeKind::Log,
                        depth: 2,
                        parent: Some("folder:saved".into()),
                        has_children: false,
                        icon_tint: TreeIconTint::Saved,
                    });
                }
            }
        }
        self.tree_nodes = nodes;
    }

    pub fn visible_tree_nodes(&self) -> Vec<&TreeNode> {
        let mut out = Vec::new();
        for node in &self.tree_nodes {
            if self.is_node_visible(node) {
                out.push(node);
            }
        }
        out
    }

    fn is_node_visible(&self, node: &TreeNode) -> bool {
        let mut cur_parent = node.parent.as_deref();
        while let Some(pk) = cur_parent {
            if !self.expanded.contains(pk) {
                return false;
            }
            cur_parent = self
                .tree_nodes
                .iter()
                .find(|n| n.key == pk)
                .and_then(|n| n.parent.as_deref());
        }
        true
    }

    pub fn is_log_selected(&self) -> bool {
        self.specs.contains_key(&self.selected_tree_key)
    }

    pub fn current_spec(&self) -> Option<&LogSpec> {
        self.specs.get(&self.selected_tree_key)
    }

    pub fn current_event_idx(&self) -> Option<usize> {
        let vr = self.selected_view_row?;
        self.view_rows.get(vr).copied()
    }

    pub fn recompute_view(&mut self) {
        let mut counts = [0u64; 4];
        for ev in &self.store.events {
            let idx = (ev.level.saturating_sub(1) as usize).min(3);
            counts[idx] += 1;
        }
        self.level_counts = counts;

        let prev_store_idx = self.current_event_idx();
        self.view_rows =
            journal::filter_and_sort(&self.store, &self.filter, self.sort_col, self.sort_desc);
        if let Some(prev) = prev_store_idx {
            if let Some(pos) = self.view_rows.iter().position(|&r| r == prev) {
                self.selected_view_row = Some(pos);
            } else {
                self.selected_view_row = if self.view_rows.is_empty() { None } else { Some(0) };
                self.table_scroll = 0;
            }
        } else {
            self.selected_view_row = if self.view_rows.is_empty() { None } else { Some(0) };
        }
        self.clamp_table_scroll();
    }

    /// Column header click: same column flips the order, a new column starts
    /// ascending (Date and Time newest first). The selected event stays in view.
    pub fn click_sort_column(&mut self, target: SortCol) {
        if self.sort_col == target {
            self.sort_desc = !self.sort_desc;
        } else {
            self.sort_col = target;
            self.sort_desc = target == SortCol::DateTime;
        }
        self.recompute_view();
        self.ensure_selected_visible();
    }

    pub fn rebuild_summary(&mut self) {
        self.summary_headers.clear();
        self.summary_rows.clear();
        self.summary_selected = None;

        if self.selected_tree_key == "root" {
            self.summary_headers = vec![
                "Event Type".into(),
                "Event ID".into(),
                "Source".into(),
                "Log".into(),
                "Last hour".into(),
                "24 hours".into(),
                "7 days".into(),
            ];
            let now = journal::now_usec();
            let hour = now - 3_600_000_000;
            let day = now - 86_400_000_000;
            let week = now - 7 * 86_400_000_000;
            let mut counts = [[0u64; 3]; 4];
            for ev in &self.store.events {
                if ev.rt_usec < week || ev.level > WARNING {
                    continue;
                }
                let li = (ev.level - 1) as usize;
                counts[li][2] += 1;
                if ev.rt_usec >= day {
                    counts[li][1] += 1;
                    if ev.rt_usec >= hour {
                        counts[li][0] += 1;
                    }
                }
            }
            for lvl in [CRITICAL, ERROR, WARNING] {
                let c = counts[(lvl - 1) as usize];
                self.summary_rows.push(SummaryEntry {
                    cols: vec![
                        journal::level_name(lvl).into(),
                        "-".into(),
                        "-".into(),
                        "-".into(),
                        journal::format_number(c[0]),
                        journal::format_number(c[1]),
                        journal::format_number(c[2]),
                    ],
                    level_icon: Some(lvl),
                    log_icon: false,
                    bold: true,
                    target_key: Some("admin".into()),
                });
            }
            self.summary_rows.push(SummaryEntry {
                cols: vec!["Log Summary".into()],
                level_icon: None,
                log_icon: false,
                bold: true,
                target_key: None,
            });
            for k in ["application", "security", "setup", "system", "crashes", "nfua_shell"] {
                if let Some(sp) = self.specs.get(k) {
                    let ds = journal::journal_disk_stats(sp);
                    let mb = ds.bytes as f64 / (1024.0 * 1024.0);
                    let mod_str = if ds.newest_sec > 0 {
                        journal::format_time_short(ds.newest_sec * 1_000_000)
                    } else {
                        "-".into()
                    };
                    self.summary_rows.push(SummaryEntry {
                        cols: vec![format!(
                            "{}:   {mb:.1} MB on disk ({} files), modified {mod_str}",
                            sp.name, ds.files
                        )],
                        level_icon: None,
                        log_icon: true,
                        bold: false,
                        target_key: Some(sp.key.clone()),
                    });
                }
            }
        } else {
            self.summary_headers = vec!["Name".into(), "Type".into(), "Size".into()];
            let children: Vec<(String, String, TreeNodeKind)> = self
                .tree_nodes
                .iter()
                .filter(|n| n.parent.as_deref() == Some(self.selected_tree_key.as_str()))
                .map(|n| (n.key.clone(), n.label.clone(), n.kind))
                .collect();
            for (ck, label, kind) in children {
                let size_str = if kind == TreeNodeKind::Log {
                    if let Some(sp) = self.specs.get(&ck) {
                        let ds = journal::journal_disk_stats(sp);
                        if ds.bytes > 0 {
                            format!("{:.1} MB", ds.bytes as f64 / (1024.0 * 1024.0))
                        } else {
                            String::new()
                        }
                    } else {
                        String::new()
                    }
                } else {
                    String::new()
                };
                self.summary_rows.push(SummaryEntry {
                    cols: vec![
                        label,
                        if kind == TreeNodeKind::Folder {
                            "Folder".into()
                        } else {
                            "Administrative".into()
                        },
                        size_str,
                    ],
                    level_icon: None,
                    log_icon: kind == TreeNodeKind::Log,
                    bold: false,
                    target_key: Some(ck),
                });
            }
        }
    }

    pub fn set_status(&mut self, msg: impl Into<String>) {
        self.status_msg = Some((msg.into(), Instant::now()));
    }

    pub fn active_status_msg(&self) -> Option<&str> {
        let (ref m, at) = self.status_msg.as_ref()?;
        if at.elapsed() < STATUS_MSG_TTL {
            Some(m.as_str())
        } else {
            None
        }
    }

    /// When the current status bar message stops showing (the event loop wakes then to
    /// repaint the status bar instead of polling for it).
    pub fn status_msg_deadline(&self) -> Option<Instant> {
        self.status_msg.as_ref().map(|(_, at)| *at + STATUS_MSG_TTL)
    }

    /// Drop an expired status message; true when one was dropped (the status bar needs a repaint).
    pub fn expire_status_msg(&mut self) -> bool {
        if self.status_msg.is_some() && self.active_status_msg().is_none() {
            self.status_msg = None;
            return true;
        }
        false
    }

    pub fn visible_columns(&self) -> Vec<usize> {
        let mut cols = vec![0, 1, 2, 3, 4];
        if self.show_user_col {
            cols.push(5);
        }
        if self.show_msg_col {
            cols.push(6);
        }
        cols
    }

    pub fn row_h_px(&self) -> i32 {
        (28.0 * self.scale).round() as i32
    }

    pub fn clamp_table_scroll(&mut self) {
        let row_h = self.row_h_px().max(1);
        let total_h = (self.view_rows.len() as i32).saturating_mul(row_h);
        let vis_h = self.table_rect.h.max(row_h);
        let max_scroll = (total_h - vis_h).max(0);
        self.table_scroll = self.table_scroll.clamp(0, max_scroll);
    }

    pub fn ensure_selected_visible(&mut self) {
        let Some(row) = self.selected_view_row else { return };
        let row_h = self.row_h_px().max(1);
        let y_top = (row as i32) * row_h;
        let y_bot = y_top + row_h;
        let vis_h = self.table_rect.h.max(row_h);
        if y_top < self.table_scroll {
            self.table_scroll = y_top;
        } else if y_bot > self.table_scroll + vis_h {
            self.table_scroll = y_bot - vis_h;
        }
        self.clamp_table_scroll();
    }

    pub fn move_selection(&mut self, delta: i32) {
        if self.view_rows.is_empty() {
            self.selected_view_row = None;
            return;
        }
        let cur = self.selected_view_row.map(|r| r as i32).unwrap_or(-1);
        let next = (cur + delta).clamp(0, (self.view_rows.len() as i32) - 1) as usize;
        self.selected_view_row = Some(next);
        self.msg_scroll = 0;
        self.details_scroll = 0;
        self.ensure_selected_visible();
    }

    pub fn find_next_match(&mut self, query: &str, down: bool) -> bool {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() || self.view_rows.is_empty() {
            return false;
        }
        self.find_last_query = query.trim().to_string();
        let n = self.view_rows.len();
        let cur = self.selected_view_row.unwrap_or(0);
        for step in 1..=n {
            let pos = if down {
                (cur + step) % n
            } else {
                (cur + n - step) % n
            };
            let idx = self.view_rows[pos];
            let ev = &self.store.events[idx];
            if ev.message.to_ascii_lowercase().contains(&q)
                || self.store.source(idx).to_ascii_lowercase().contains(&q)
                || journal::category_name(ev.cat).to_ascii_lowercase().contains(&q)
                || ev.eid.to_string() == q
            {
                self.selected_view_row = Some(pos);
                self.msg_scroll = 0;
                self.details_scroll = 0;
                self.ensure_selected_visible();
                return true;
            }
        }
        self.set_status(format!("\"{}\" was not found in the current view.", query.trim()));
        false
    }

    pub fn hit_test(&self, px: i32, py: i32) -> Option<HitTarget> {
        for (r, target) in self.hits.iter().rev() {
            if r.contains(px, py) {
                return Some(target.clone());
            }
        }
        None
    }

    pub fn action_sections(&self) -> Vec<(String, Vec<(&'static str, &'static str, Glyph, Rgb, bool, bool)>)> {
        let pal = Palette::for_mode(self.light, &self.accent_hex);
        if let Some(sp) = self.current_spec() {
            let has_flt = self.filter.is_active();
            let save_lbl = if has_flt {
                "Save Filtered Log File As..."
            } else {
                "Save All Events As..."
            };
            let sec1 = vec![
                ("open", "Open Saved Log...", Glyph::Open, pal.g_yellow, true, false),
                ("custom", "Create Custom View...", Glyph::Filter, pal.g_blue, true, false),
                ("filter", "Filter Current Log...", Glyph::Filter, pal.g_blue, true, false),
                ("clear", "Clear Filter", Glyph::Filter, pal.g_grey, has_flt, false),
                ("props", "Properties", Glyph::Gear, pal.glyph, true, false),
                ("find", "Find...", Glyph::Find, pal.glyph, true, false),
                ("saveall", save_lbl, Glyph::Save, pal.glyph, true, false),
                ("boot", "Boot", Glyph::Power, pal.g_blue, true, true),
                ("view", "View", Glyph::Eye, pal.glyph, true, true),
                ("refresh", "Refresh", Glyph::Refresh, pal.g_green, true, false),
                ("help", "Help", Glyph::Help, pal.g_blue, true, true),
            ];
            let mut out = vec![(sp.name.clone(), sec1)];
            if let Some(idx) = self.current_event_idx() {
                let ev = &self.store.events[idx];
                let title = format!("Event {}, {}", ev.eid, self.store.source(idx));
                let sec2 = vec![
                    ("evprops", "Event Properties", Glyph::Page, pal.glyph, true, false),
                    ("copy", "Copy", Glyph::Copy, pal.glyph, true, true),
                    ("savesel", "Save Selected Events...", Glyph::Save, pal.glyph, true, false),
                    ("refresh", "Refresh", Glyph::Refresh, pal.g_green, true, false),
                    ("help", "Help", Glyph::Help, pal.g_blue, true, true),
                ];
                out.push((title, sec2));
            }
            out
        } else {
            let title = self
                .tree_nodes
                .iter()
                .find(|n| n.key == self.selected_tree_key)
                .map(|n| n.label.clone())
                .unwrap_or_else(|| "Event Viewer".into());
            vec![(
                title,
                vec![
                    ("open", "Open Saved Log...", Glyph::Open, pal.g_yellow, true, false),
                    ("view", "View", Glyph::Eye, pal.glyph, true, true),
                    ("refresh", "Refresh", Glyph::Refresh, pal.g_green, true, false),
                    ("help", "Help", Glyph::Help, pal.g_blue, true, true),
                ],
            )]
        }
    }
}

// ---------------------------------------------------------------------------
// Rendering Engine (Zero-Flicker MIT-SHM)
// ---------------------------------------------------------------------------

#[inline]
fn spx(logical: i32, scale: f32) -> i32 {
    ((logical as f32) * scale).round() as i32
}

#[allow(clippy::too_many_arguments)]
fn draw_text_vcenter(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    s: &str,
    x: i32,
    rect_y: i32,
    rect_h: i32,
    max_x: i32,
    lpx: f32,
    scale: f32,
    role: FontRole,
    col: Rgb,
) -> i32 {
    if max_x <= x || s.is_empty() {
        return 0;
    }
    let (asc, desc, _) = text.line_metrics(lpx, scale, role);
    let baseline = rect_y + (rect_h + asc - desc) / 2;
    let elided = text.elide_right(s, max_x - x, lpx, scale, role);
    let bw = surf.width();
    let bh = surf.height();
    text.draw_line_bgra(
        surf.pixels_mut(),
        bw,
        bh,
        x,
        baseline,
        max_x,
        &elided,
        lpx,
        scale,
        role,
        col,
    )
}

fn format_compact_count(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 10_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        journal::format_number(n)
    }
}

fn severity_short_label(level: u8) -> &'static str {
    match level {
        CRITICAL => "CRIT",
        ERROR => "ERR",
        WARNING => "WARN",
        _ => "INFO",
    }
}

/// Draw a full-pill (`999 lpx`) Code C button with optional leading glyph and label.
#[allow(clippy::too_many_arguments)]
fn draw_pill_btn(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: Rect,
    glyph: Option<(Glyph, Rgb)>,
    label: &str,
    scale: f32,
    pal: &Palette,
    enabled: bool,
    hovered: bool,
    accent_active: bool,
) {
    let px1 = spx(1, scale).max(1);
    let rad = ModernTokens::radius_px(pal.tok.r_pill, r.w, r.h, scale);
    let (bg, bdr, fg) = if !enabled {
        (pal.panel, pal.border, pal.disabled)
    } else if accent_active {
        (pal.sel, pal.accent, pal.text)
    } else if hovered {
        (pal.button_hover, pal.button_hover_border, pal.text)
    } else {
        (pal.button, pal.button_border, pal.text)
    };
    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, px1, bdr);

    let lpx = UI_LPX * 0.92;
    let role = if accent_active {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let ico_s = spx(13, scale);
    let gap = spx(5, scale);
    let tw = text.measure_width(label, lpx, scale, role);
    let content_w = if glyph.is_some() {
        ico_s + gap + tw
    } else {
        tw
    };
    let mut cx = r.x + ((r.w - content_w) / 2).max(spx(8, scale));
    if let Some((g, gcol)) = glyph {
        let ic = if enabled { gcol } else { pal.disabled };
        icons::draw_glyph_icon(surf, g, ic, cx, r.y + (r.h - ico_s) / 2, ico_s);
        cx += ico_s + gap;
    }
    draw_text_vcenter(
        surf,
        text,
        label,
        cx,
        r.y,
        r.h,
        r.x + r.w - spx(8, scale),
        lpx,
        scale,
        role,
        fg,
    );
}

/// Draw a crisp semantic severity pill badge (`CRIT`/`ERR` crimson, `WARN` amber, `INFO` sky).
/// Returns the pixel width consumed by the badge.
#[allow(clippy::too_many_arguments)]
fn draw_severity_badge(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    level: u8,
    x: i32,
    row_y: i32,
    row_h: i32,
    max_x: i32,
    scale: f32,
    pal: &Palette,
) -> i32 {
    let avail = max_x - x;
    if avail < spx(28, scale) {
        return 0;
    }
    let px1 = spx(1, scale).max(1);
    let (dot_col, bg_col, bdr_col, fg_col) = pal.severity_colors(level);
    let lbl = severity_short_label(level);
    let lpx = UI_LPX * 0.80;
    let tw = text.measure_width(lbl, lpx, scale, FontRole::UiBold);
    let pad_l = spx(7, scale);
    let dot_r = 2.6 * scale;
    let dot_d = (dot_r * 2.0).round() as i32;
    let gap = spx(5, scale);
    let pad_r = spx(8, scale);
    let bw = (pad_l + dot_d + gap + tw + pad_r).min(avail);
    let bh = spx(20, scale).min(row_h - spx(4, scale)).max(spx(14, scale));
    let by = row_y + (row_h - bh) / 2;
    let rad = ModernTokens::radius_px(pal.tok.r_pill, bw, bh, scale);

    fill_rounded_rect(surf, x, by, bw, bh, rad, bg_col);
    stroke_rounded_rect(surf, x, by, bw, bh, rad, px1, bdr_col);

    let dot_cx = (x + pad_l) as f32 + dot_r;
    let dot_cy = (by + bh / 2) as f32;
    icons::draw_dot_aa(surf, dot_cx, dot_cy, dot_r, dot_col);

    let tx = x + pad_l + dot_d + gap;
    draw_text_vcenter(
        surf,
        text,
        lbl,
        tx,
        by,
        bh,
        x + bw - spx(4, scale),
        lpx,
        scale,
        FontRole::UiBold,
        fg_col,
    );
    bw
}

pub fn render_app(state: &mut AppState, surf: &mut ShmSurface, text: &mut TextEngine) {
    let sc = state.scale;
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    if w < 16 || h < 16 {
        return;
    }
    let pal = Palette::for_mode(state.light, &state.accent_hex);

    state.hits.clear();
    state.menubar_rects.clear();
    state.action_item_rects.clear();

    surf.clear(pal.chrome);

    let px1 = spx(1, sc).max(1);
    let mut y = 0;

    // 1. Top Menubar & Toolbar (hidden when embedded in Computer Management)
    if !state.embedded {
        let mb_h = spx(26, sc);
        render_menubar(state, surf, text, &pal, w, y, mb_h);
        y += mb_h;

        let tb_h = spx(38, sc);
        render_toolbar(state, surf, text, &pal, w, y, tb_h);
        y += tb_h;
    }

    // Bottom status bar reservation
    let sb_h = spx(24, sc);
    let body_y = y;
    let body_h = (h - body_y - sb_h).max(spx(100, sc));

    // Horizontal 3-pane widths
    let split_w = px1;
    let left_w = if state.show_tree {
        spx(state.left_w, sc).clamp(spx(140, sc), (w / 3).max(spx(140, sc)))
    } else {
        0
    };
    let right_w = if state.show_actions {
        spx(state.right_w, sc).clamp(spx(150, sc), (w / 3).max(spx(150, sc)))
    } else {
        0
    };
    let mid_x = if left_w > 0 { left_w + split_w } else { 0 };
    let right_x = if right_w > 0 { w - right_w } else { w };
    let mid_w = (right_x - mid_x - if right_w > 0 { split_w } else { 0 }).max(spx(200, sc));

    // Left Console Tree (Titanium Neon Sidebar)
    if left_w > 0 {
        let tree_r = Rect::new(0, body_y, left_w, body_h);
        state.tree_rect = tree_r;
        render_tree(state, surf, text, &pal, tree_r);
        let sp_col = if state.hover == Some(HitTarget::SplitLeft)
            || matches!(state.drag, Some(DragKind::SplitLeft))
        {
            pal.accent
        } else {
            pal.line
        };
        surf.fill_rect(left_w, body_y, split_w, body_h, sp_col);
        state.hits.push((
            Rect::new(left_w - spx(3, sc), body_y, spx(7, sc), body_h),
            HitTarget::SplitLeft,
        ));
    } else {
        state.tree_rect = Rect::default();
    }

    // Middle Pane (Header + Severity Filter Chips + Elevated Table Card + Elevated Inspector Card)
    let mid_r = Rect::new(mid_x, body_y, mid_w, body_h);
    render_middle(state, surf, text, &pal, mid_r);

    // Right Actions Pane (Elevated Card)
    if right_w > 0 {
        let sp_x = right_x - split_w;
        if state.hover == Some(HitTarget::SplitRight)
            || matches!(state.drag, Some(DragKind::SplitRight))
        {
            surf.fill_rect(sp_x, body_y, split_w, body_h, pal.accent);
        }
        state.hits.push((
            Rect::new(sp_x - spx(3, sc), body_y, spx(7, sc), body_h),
            HitTarget::SplitRight,
        ));
        let act_r = Rect::new(right_x, body_y, right_w, body_h);
        render_actions_pane(state, surf, text, &pal, act_r);
    }

    // Status Bar
    render_status_bar(state, surf, text, &pal, Rect::new(0, h - sb_h, w, sb_h));
}

fn render_menubar(
    state: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    w: i32,
    y: i32,
    h: i32,
) {
    let sc = state.scale;
    let px1 = spx(1, sc).max(1);
    surf.fill_rect(0, y, w, h, pal.nav);
    let mut x = spx(8, sc);
    let pad_x = spx(10, sc);
    let labels = ["File", "Action", "View", "Help"];
    for (idx, lbl) in labels.iter().enumerate() {
        let tw = text.measure_width(lbl, UI_LPX, sc, FontRole::UiRegular);
        let rw = tw + pad_x * 2;
        let r = Rect::new(x, y + spx(2, sc), rw, h - spx(4, sc));
        let active = state.active_menu_idx == Some(idx);
        let hovered = state.hover == Some(HitTarget::Menubar(idx));
        let rad = ModernTokens::radius_px(6, r.w, r.h, sc);
        if active {
            fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, pal.sel);
            stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, px1, pal.border);
        } else if hovered {
            fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, pal.hover);
        }
        draw_text_vcenter(
            surf,
            text,
            lbl,
            r.x + pad_x,
            r.y,
            r.h,
            r.x + r.w,
            UI_LPX,
            sc,
            FontRole::UiRegular,
            pal.text,
        );
        state.menubar_rects.push((r.x, y, r.w, h));
        state.hits.push((Rect::new(r.x, y, r.w, h), HitTarget::Menubar(idx)));
        x += rw + spx(2, sc);
    }
}

fn render_toolbar(
    state: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    w: i32,
    y: i32,
    h: i32,
) {
    let sc = state.scale;
    let px1 = spx(1, sc).max(1);
    surf.fill_rect(0, y, w, h, pal.nav);
    surf.fill_rect(0, y + h - px1, w, px1, pal.line);

    let btn_s = spx(26, sc);
    let ico_s = spx(15, sc);
    let by = y + (h - btn_s) / 2;
    let mut x = spx(10, sc);

    let can_back = state.hpos > 0;
    let can_fwd = state.hpos + 1 < state.history.len();
    let is_log = state.is_log_selected();
    let has_ev = state.current_event_idx().is_some();

    let theme_glyph = if state.light { Glyph::Moon } else { Glyph::Sun };
    let theme_col = if state.light { pal.glyph } else { pal.g_yellow };

    // Left compact icon controls (rounded 8 lpx tiles)
    let icon_items: &[Option<(&'static str, Glyph, Rgb, bool, bool)>] = &[
        Some(("back", Glyph::Back, pal.glyph, can_back, false)),
        Some(("fwd", Glyph::Forward, pal.glyph, can_fwd, false)),
        None,
        Some(("tree", Glyph::PaneLeft, pal.glyph, true, state.show_tree)),
        Some(("actions", Glyph::PaneRight, pal.glyph, true, state.show_actions)),
        None,
        Some(("props", Glyph::Gear, pal.glyph, is_log, false)),
        Some(("filter", Glyph::Filter, pal.g_blue, is_log, state.filter.is_active())),
        Some(("find", Glyph::Find, pal.glyph, is_log, state.focus == FocusTarget::Search)),
        None,
        Some(("theme_toggle", theme_glyph, theme_col, true, false)),
    ];

    let tile_rad = ModernTokens::radius_px(8, btn_s, btn_s, sc);
    for item in icon_items {
        match item {
            None => {
                x += spx(4, sc);
                surf.fill_rect(x, y + spx(9, sc), px1, h - spx(18, sc), pal.line);
                x += spx(5, sc);
            }
            Some((id, glyph, col, enabled, active)) => {
                let r = Rect::new(x, by, btn_s, btn_s);
                let hovered = *enabled && state.hover == Some(HitTarget::ToolbarBtn(id));
                if hovered {
                    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, tile_rad, pal.hover);
                    stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, tile_rad, px1, pal.border);
                } else if *active && *enabled {
                    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, tile_rad, pal.sel);
                    stroke_rounded_rect(
                        surf,
                        r.x,
                        r.y,
                        r.w,
                        r.h,
                        tile_rad,
                        px1,
                        mix_rgb(pal.border, pal.accent, 0.35),
                    );
                }
                let draw_col = if *enabled { *col } else { pal.disabled };
                let ix = r.x + (r.w - ico_s) / 2;
                let iy = r.y + (r.h - ico_s) / 2;
                icons::draw_glyph_icon(surf, *glyph, draw_col, ix, iy, ico_s);
                if *enabled {
                    state.hits.push((r, HitTarget::ToolbarBtn(id)));
                }
                x += btn_s + spx(3, sc);
            }
        }
    }

    // Right-aligned Time Range dropdown + Rounded 10 lpx Live Search Box
    let ctrl_h = spx(26, sc);
    let cy = y + (h - ctrl_h) / 2;
    let right_pad = spx(12, sc);

    let search_w = spx(210, sc).min((w / 4).max(spx(140, sc)));
    let time_lbl = state.filter.time_range.label();
    let time_text_w = text.measure_width(&time_lbl, UI_LPX * 0.92, sc, FontRole::UiRegular);
    let time_w = spx(118, sc).max(time_text_w + spx(28, sc)).min(spx(220, sc));

    let search_x = w - right_pad - search_w;
    let time_x = search_x - spx(8, sc) - time_w;

    // Pill action buttons: Refresh | Export | Copy (rendered after icon strip if space allows)
    x += spx(6, sc);
    let pill_defs: [(&'static str, &'static str, Glyph, Rgb, bool); 3] = [
        ("refresh", "Refresh", Glyph::Refresh, pal.g_green, true),
        ("save_all", "Export", Glyph::Save, pal.g_blue, is_log),
        ("copy_details", "Copy", Glyph::Copy, pal.glyph, has_ev),
    ];
    for (id, lbl, glyph, gcol, enabled) in pill_defs {
        let tw = text.measure_width(lbl, UI_LPX * 0.92, sc, FontRole::UiRegular);
        let pw = spx(13, sc) + spx(5, sc) + tw + spx(18, sc);
        if x + pw + spx(10, sc) > time_x {
            break;
        }
        let r = Rect::new(x, cy, pw, ctrl_h);
        let hov = enabled && state.hover == Some(HitTarget::ToolbarBtn(id));
        draw_pill_btn(
            surf,
            text,
            r,
            Some((glyph, gcol)),
            lbl,
            sc,
            pal,
            enabled,
            hov,
            false,
        );
        if enabled {
            state.hits.push((r, HitTarget::ToolbarBtn(id)));
        }
        x += pw + spx(6, sc);
    }

    // Time range dropdown (10 lpx rounded input)
    if time_x > x + spx(6, sc) {
        let tr = Rect::new(time_x, cy, time_w, ctrl_h);
        state.time_btn_rect = tr;
        let hov = state.hover == Some(HitTarget::TimeDropdown);
        let in_rad = ModernTokens::radius_px(pal.tok.r_input, tr.w, tr.h, sc);
        let bg = if hov { pal.hover } else { pal.field };
        let bdr = if state.filter.time_range != TimeRange::AnyTime {
            pal.accent
        } else if hov {
            pal.button_hover_border
        } else {
            pal.field_border
        };
        fill_rounded_rect(surf, tr.x, tr.y, tr.w, tr.h, in_rad, bg);
        stroke_rounded_rect(surf, tr.x, tr.y, tr.w, tr.h, in_rad, px1, bdr);
        draw_text_vcenter(
            surf,
            text,
            &time_lbl,
            tr.x + spx(10, sc),
            tr.y,
            tr.h,
            tr.x + tr.w - spx(20, sc),
            UI_LPX * 0.92,
            sc,
            FontRole::UiRegular,
            pal.text,
        );
        icons::draw_chevron_down(
            surf,
            (tr.x + tr.w - spx(11, sc)) as f32,
            (tr.y + tr.h / 2) as f32,
            sc * 0.85,
            pal.chevron,
        );
        state.hits.push((tr, HitTarget::TimeDropdown));
    }

    // Live Search box (10 lpx rounded input)
    if search_x > x + spx(6, sc) {
        let sr = Rect::new(search_x, cy, search_w, ctrl_h);
        let in_rad = ModernTokens::radius_px(pal.tok.r_input, sr.w, sr.h, sc);
        let focused = state.focus == FocusTarget::Search;
        fill_rounded_rect(surf, sr.x, sr.y, sr.w, sr.h, in_rad, pal.field);
        stroke_rounded_rect(
            surf,
            sr.x,
            sr.y,
            sr.w,
            sr.h,
            in_rad,
            if focused { (px1 * 2).min(spx(2, sc)) } else { px1 },
            if focused { pal.accent } else { pal.field_border },
        );
        let s_ico = spx(13, sc);
        icons::draw_glyph_icon(
            surf,
            Glyph::Find,
            if focused { pal.accent } else { pal.placeholder },
            sr.x + spx(8, sc),
            sr.y + (sr.h - s_ico) / 2,
            s_ico,
        );
        let text_x = sr.x + spx(26, sc);
        let has_q = !state.filter.search.is_empty();
        let text_max = if has_q {
            sr.x + sr.w - spx(26, sc)
        } else {
            sr.x + sr.w - spx(8, sc)
        };
        if has_q {
            draw_text_vcenter(
                surf,
                text,
                &state.filter.search,
                text_x,
                sr.y,
                sr.h,
                text_max,
                UI_LPX * 0.92,
                sc,
                FontRole::UiRegular,
                pal.text,
            );
            if focused {
                let prefix: String = state
                    .filter
                    .search
                    .chars()
                    .take(state.search_cursor)
                    .collect();
                let cx = text_x
                    + text.measure_width(&prefix, UI_LPX * 0.92, sc, FontRole::UiRegular);
                if cx < text_max {
                    surf.fill_rect(cx, sr.y + spx(5, sc), px1, sr.h - spx(10, sc), pal.accent);
                }
            }
            let clr_s = spx(18, sc);
            let clr_r = Rect::new(
                sr.x + sr.w - clr_s - spx(4, sc),
                sr.y + (sr.h - clr_s) / 2,
                clr_s,
                clr_s,
            );
            let chov = state.hover == Some(HitTarget::SearchClear);
            if chov {
                let cr = ModernTokens::radius_px(pal.tok.r_pill, clr_r.w, clr_r.h, sc);
                fill_rounded_rect(surf, clr_r.x, clr_r.y, clr_r.w, clr_r.h, cr, pal.hover);
            }
            let x_ico = spx(10, sc);
            icons::draw_glyph_icon(
                surf,
                Glyph::Close,
                if chov { pal.text } else { pal.dim },
                clr_r.x + (clr_r.w - x_ico) / 2,
                clr_r.y + (clr_r.h - x_ico) / 2,
                x_ico,
            );
            state.hits.push((sr, HitTarget::SearchBox));
            state.hits.push((clr_r, HitTarget::SearchClear));
        } else {
            draw_text_vcenter(
                surf,
                text,
                "Search events...",
                text_x,
                sr.y,
                sr.h,
                text_max,
                UI_LPX * 0.92,
                sc,
                FontRole::UiRegular,
                pal.placeholder,
            );
            if focused {
                surf.fill_rect(text_x, sr.y + spx(5, sc), px1, sr.h - spx(10, sc), pal.accent);
            }
            state.hits.push((sr, HitTarget::SearchBox));
        }
    }
}

fn render_tree(
    state: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    area: Rect,
) {
    let sc = state.scale;
    let px1 = spx(1, sc).max(1);
    surf.fill_rect(area.x, area.y, area.w, area.h, pal.nav);

    let row_h = spx(28, sc);
    let indent = spx(12, sc);
    let ico_s = spx(15, sc);

    let vis: Vec<(String, String, u8, bool, bool, TreeIconTint)> = state
        .visible_tree_nodes()
        .into_iter()
        .map(|n| {
            (
                n.key.clone(),
                n.label.clone(),
                n.depth,
                n.has_children,
                state.expanded.contains(&n.key),
                n.icon_tint,
            )
        })
        .collect();

    let total_h = (vis.len() as i32) * row_h + spx(12, sc);
    let max_scroll = (total_h - area.h).max(0);
    state.tree_scroll = state.tree_scroll.clamp(0, max_scroll);

    let mut y = area.y + spx(6, sc) - state.tree_scroll;
    for (key, label, depth, has_children, is_exp, tint) in vis {
        if y + row_h > area.y && y < area.y + area.h {
            let r = Rect::new(area.x, y, area.w, row_h);
            let pill_r = Rect::new(
                area.x + spx(6, sc),
                y + spx(1, sc),
                (area.w - spx(12, sc)).max(1),
                row_h - spx(2, sc),
            );
            let pill_rad = ModernTokens::radius_px(8, pill_r.w, pill_r.h, sc);
            let selected = state.selected_tree_key == key;
            let hovered = state.hover == Some(HitTarget::TreeRow(key.clone()));

            if selected {
                let bg = if state.focus == FocusTarget::Tree {
                    pal.sel
                } else {
                    pal.sel_inactive
                };
                fill_rounded_rect(surf, pill_r.x, pill_r.y, pill_r.w, pill_r.h, pill_rad, bg);
                stroke_rounded_rect(
                    surf,
                    pill_r.x,
                    pill_r.y,
                    pill_r.w,
                    pill_r.h,
                    pill_rad,
                    px1,
                    mix_rgb(pal.border, pal.accent, 0.38),
                );
                // Official 4px left accent bar inside active sidebar pill
                let bar_w = spx(pal.tok.accent_bar_w, sc).max(2);
                let bar_h = (pill_r.h - spx(10, sc)).max(spx(10, sc));
                let bar_y = pill_r.y + (pill_r.h - bar_h) / 2;
                let bar_r = bar_w / 2;
                fill_rounded_rect(
                    surf,
                    pill_r.x + spx(2, sc),
                    bar_y,
                    bar_w,
                    bar_h,
                    bar_r,
                    pal.accent,
                );
            } else if hovered {
                fill_rounded_rect(
                    surf,
                    pill_r.x,
                    pill_r.y,
                    pill_r.w,
                    pill_r.h,
                    pill_rad,
                    pal.hover,
                );
            }

            let base_x = area.x + spx(12, sc) + (depth as i32) * indent;
            if has_children {
                let chev_r = Rect::new(base_x - spx(2, sc), y, spx(14, sc), row_h);
                let cx = (base_x + spx(5, sc)) as f32;
                let cy = (y + row_h / 2) as f32;
                if is_exp {
                    icons::draw_chevron_down(surf, cx, cy, sc * 0.9, pal.chevron);
                } else {
                    icons::draw_chevron_right(surf, cx, cy, sc * 0.9, pal.chevron);
                }
                state.hits.push((r, HitTarget::TreeRow(key.clone())));
                state.hits.push((chev_r, HitTarget::TreeChevron(key.clone())));
            } else {
                state.hits.push((r, HitTarget::TreeRow(key.clone())));
            }

            let ix = base_x + spx(14, sc);
            let iy = y + (row_h - ico_s) / 2;
            match tint {
                TreeIconTint::Root => icons::draw_root_icon(surf, pal, ix, iy, ico_s),
                TreeIconTint::Folder => icons::draw_folder_icon(surf, is_exp, ix, iy, ico_s),
                TreeIconTint::Filter => icons::draw_filter_icon(surf, pal.g_blue, ix, iy, ico_s),
                TreeIconTint::Log => icons::draw_log_icon(surf, pal, pal.g_log, ix, iy, ico_s),
                TreeIconTint::Unit => icons::draw_log_icon(surf, pal, pal.g_unit, ix, iy, ico_s),
                TreeIconTint::Saved => icons::draw_log_icon(surf, pal, pal.g_saved, ix, iy, ico_s),
            }

            let role = if selected {
                FontRole::UiBold
            } else {
                FontRole::UiRegular
            };
            let fg = if selected {
                pal.text
            } else if has_children && depth <= 1 {
                pal.text
            } else {
                pal.dim
            };
            draw_text_vcenter(
                surf,
                text,
                &label,
                ix + ico_s + spx(6, sc),
                y,
                row_h,
                area.x + area.w - spx(10, sc),
                UI_LPX,
                sc,
                role,
                fg,
            );
        }
        y += row_h;
    }
}

fn render_middle(
    state: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    area: Rect,
) {
    let sc = state.scale;
    let px1 = spx(1, sc).max(1);
    surf.fill_rect(area.x, area.y, area.w, area.h, pal.chrome);

    let pad = spx(10, sc);
    let inner_x = area.x + pad;
    let inner_w = (area.w - pad * 2).max(spx(160, sc));
    let mut y = area.y + spx(8, sc);

    // 1. Channel Title & Count Pill Row
    let top_h = spx(30, sc);
    let is_log = state.is_log_selected();
    let title = if let Some(sp) = state.current_spec() {
        sp.name.clone()
    } else {
        state
            .tree_nodes
            .iter()
            .find(|n| n.key == state.selected_tree_key)
            .map(|n| n.label.clone())
            .unwrap_or_else(|| "Event Viewer (Local)".into())
    };

    // Reserve right space for embedded quick pills if embedded
    let mut right_limit = inner_x + inner_w;
    if state.embedded {
        let btn_h = spx(24, sc);
        let by = y + (top_h - btn_h) / 2;
        let defs: [(&'static str, &'static str, Glyph, Rgb, bool); 2] = [
            ("save_all", "Export", Glyph::Save, pal.g_blue, is_log),
            ("refresh", "Refresh", Glyph::Refresh, pal.g_green, true),
        ];
        for (id, lbl, glyph, gcol, enabled) in defs {
            let tw = text.measure_width(lbl, UI_LPX * 0.90, sc, FontRole::UiRegular);
            let pw = spx(13, sc) + spx(5, sc) + tw + spx(18, sc);
            if right_limit - pw - spx(8, sc) > inner_x + spx(120, sc) {
                let bx = right_limit - pw;
                let r = Rect::new(bx, by, pw, btn_h);
                let hov = enabled && state.hover == Some(HitTarget::ToolbarBtn(id));
                draw_pill_btn(
                    surf,
                    text,
                    r,
                    Some((glyph, gcol)),
                    lbl,
                    sc,
                    pal,
                    enabled,
                    hov,
                    false,
                );
                if enabled {
                    state.hits.push((r, HitTarget::ToolbarBtn(id)));
                }
                right_limit = bx - spx(6, sc);
            }
        }
    }

    let tw = draw_text_vcenter(
        surf,
        text,
        &title,
        inner_x + spx(2, sc),
        y,
        top_h,
        right_limit,
        UI_LPX * 1.25,
        sc,
        FontRole::UiBold,
        pal.text,
    );

    if is_log {
        let total = state.store.events.len() as u64;
        let visible = state.view_rows.len() as u64;
        let mut count_str = if state.filter.is_active() {
            format!(
                "{} / {} events",
                journal::format_number(visible),
                journal::format_number(total)
            )
        } else {
            format!("{} events", journal::format_number(total))
        };
        if !state.store.history_done && state.store.error.is_none() {
            count_str.push_str(" (loading...)");
        }
        let chip_x = inner_x + tw + spx(12, sc);
        let chip_h = spx(22, sc);
        let chip_y = y + (top_h - chip_h) / 2;
        let ctw = text.measure_width(&count_str, UI_LPX * 0.88, sc, FontRole::UiRegular);
        let chip_w = (ctw + spx(18, sc)).min(right_limit - chip_x);
        if chip_w > spx(40, sc) {
            let cr = ModernTokens::radius_px(pal.tok.r_pill, chip_w, chip_h, sc);
            fill_rounded_rect(surf, chip_x, chip_y, chip_w, chip_h, cr, pal.panel);
            stroke_rounded_rect(surf, chip_x, chip_y, chip_w, chip_h, cr, px1, pal.border);
            draw_text_vcenter(
                surf,
                text,
                &count_str,
                chip_x + spx(9, sc),
                chip_y,
                chip_h,
                chip_x + chip_w - spx(9, sc),
                UI_LPX * 0.88,
                sc,
                FontRole::UiRegular,
                pal.dim,
            );

            if let Some((_, ref bshort)) = state.active_boot {
                let bx = chip_x + chip_w + spx(6, sc);
                let bw = (text.measure_width(bshort, UI_LPX * 0.86, sc, FontRole::UiRegular)
                    + spx(16, sc))
                .min(right_limit - bx);
                if bw > spx(32, sc) {
                    let br = ModernTokens::radius_px(pal.tok.r_pill, bw, chip_h, sc);
                    fill_rounded_rect(surf, bx, chip_y, bw, chip_h, br, pal.sel);
                    stroke_rounded_rect(surf, bx, chip_y, bw, chip_h, br, px1, pal.accent);
                    draw_text_vcenter(
                        surf,
                        text,
                        bshort,
                        bx + spx(8, sc),
                        chip_y,
                        chip_h,
                        bx + bw - spx(8, sc),
                        UI_LPX * 0.86,
                        sc,
                        FontRole::UiRegular,
                        pal.text,
                    );
                }
            }
        }
    }

    y += top_h + spx(4, sc);

    // 2. Full-Pill (999 lpx) Severity Filter Chips Bar (`All | Critical | Error | Warning | Info`)
    if is_log {
        let chip_bar_h = spx(28, sc);
        let chip_h = spx(24, sc);
        let cy = y + (chip_bar_h - chip_h) / 2;
        let total = state.store.events.len() as u64;
        let all_on = state.filter.levels == [true, true, true, true];
        let lpx_chip = UI_LPX * 0.88;

        // Reserve optional Clear Filter pill on right when any filter is active
        let mut chip_right = inner_x + inner_w;
        if state.filter.is_active() {
            let clr_lbl = "Clear filter";
            let clr_tw = text.measure_width(clr_lbl, lpx_chip, sc, FontRole::UiRegular);
            let clr_w = clr_tw + spx(20, sc);
            if chip_right - clr_w > inner_x + spx(220, sc) {
                let clr_r = Rect::new(chip_right - clr_w, cy, clr_w, chip_h);
                let hov = state.hover == Some(HitTarget::ClearFilter);
                draw_pill_btn(
                    surf,
                    text,
                    clr_r,
                    None,
                    clr_lbl,
                    sc,
                    pal,
                    true,
                    hov,
                    false,
                );
                state.hits.push((clr_r, HitTarget::ClearFilter));
                chip_right = clr_r.x - spx(8, sc);
            }
        }

        let full_specs = [
            (CRITICAL, "Critical", "Crit"),
            (ERROR, "Error", "Err"),
            (WARNING, "Warning", "Warn"),
            (INFORMATION, "Info", "Info"),
        ];
        let all_txt = format!("All  {}", format_compact_count(total));
        let all_w = text.measure_width(&all_txt, lpx_chip, sc, FontRole::UiBold) + spx(20, sc);

        // Measure whether full labels fit; if tight, switch smoothly to compact labels
        let mut full_sum = all_w + spx(6, sc);
        for &(lvl, full_lbl, _) in &full_specs {
            let cnt = state.level_counts[(lvl - 1) as usize];
            let txt = format!("{full_lbl}  {}", format_compact_count(cnt));
            let tw = text.measure_width(&txt, lpx_chip, sc, FontRole::UiRegular);
            full_sum += spx(10, sc) + spx(6, sc) + spx(5, sc) + tw + spx(10, sc) + spx(6, sc);
        }
        let use_compact = inner_x + full_sum > chip_right;

        let mut cx = inner_x;
        // "All" pill chip
        if cx + all_w <= chip_right {
            let r = Rect::new(cx, cy, all_w, chip_h);
            let hov = state.hover == Some(HitTarget::SevAll);
            let rad = ModernTokens::radius_px(pal.tok.r_pill, r.w, r.h, sc);
            let (bg, bdr, fg, role) = if all_on {
                (pal.sel, pal.accent, pal.text, FontRole::UiBold)
            } else if hov {
                (pal.hover, pal.button_hover_border, pal.text, FontRole::UiRegular)
            } else {
                (pal.bg, pal.border, pal.dim, FontRole::UiRegular)
            };
            fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
            stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, px1, bdr);
            let tw_all = text.measure_width(&all_txt, lpx_chip, sc, role);
            draw_text_vcenter(
                surf,
                text,
                &all_txt,
                r.x + (r.w - tw_all) / 2,
                r.y,
                r.h,
                r.x + r.w - spx(6, sc),
                lpx_chip,
                sc,
                role,
                fg,
            );
            state.hits.push((r, HitTarget::SevAll));
            cx += r.w + spx(6, sc);
        }

        // Critical | Error | Warning | Info pill chips with colored dots & counts
        for &(lvl, full_lbl, short_lbl) in &full_specs {
            let lbl = if use_compact { short_lbl } else { full_lbl };
            let cnt = state.level_counts[(lvl - 1) as usize];
            let cnt_str = format_compact_count(cnt);
            let enabled = state.filter.level_enabled(lvl);
            let hovered = state.hover == Some(HitTarget::SevToggle(lvl));
            let (dot_col, sev_bg, sev_bdr, sev_fg) = pal.severity_colors(lvl);
            let role = if enabled && !all_on {
                FontRole::UiBold
            } else {
                FontRole::UiRegular
            };
            let lbl_w = text.measure_width(lbl, lpx_chip, sc, role);
            let cnt_w = text.measure_width(&cnt_str, lpx_chip * 0.94, sc, FontRole::Mono);
            let dot_r = 3.0 * scale_clamped(sc);
            let dot_d = (dot_r * 2.0).round() as i32;
            let pw = spx(9, sc) + dot_d + spx(6, sc) + lbl_w + spx(6, sc) + cnt_w + spx(10, sc);
            if cx + pw > chip_right {
                break;
            }
            let r = Rect::new(cx, cy, pw, chip_h);
            let rad = ModernTokens::radius_px(pal.tok.r_pill, r.w, r.h, sc);
            let (bg, bdr, fg, count_col, draw_dot) = if enabled && !all_on {
                (sev_bg, dot_col, sev_fg, sev_fg, dot_col)
            } else if hovered {
                (pal.hover, sev_bdr, pal.text, pal.dim, dot_col)
            } else if !enabled {
                (
                    pal.bg,
                    pal.border,
                    pal.disabled,
                    pal.disabled,
                    mix_rgb(pal.border, dot_col, 0.30),
                )
            } else {
                (pal.bg, pal.border, pal.text, pal.dim, dot_col)
            };
            fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
            stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, px1, bdr);
            let dot_cx = (r.x + spx(9, sc)) as f32 + dot_r;
            let dot_cy = (r.y + r.h / 2) as f32;
            icons::draw_dot_aa(surf, dot_cx, dot_cy, dot_r, draw_dot);
            let tx = r.x + spx(9, sc) + dot_d + spx(6, sc);
            draw_text_vcenter(
                surf,
                text,
                lbl,
                tx,
                r.y,
                r.h,
                tx + lbl_w + spx(2, sc),
                lpx_chip,
                sc,
                role,
                fg,
            );
            draw_text_vcenter(
                surf,
                text,
                &cnt_str,
                tx + lbl_w + spx(6, sc),
                r.y,
                r.h,
                r.x + r.w - spx(8, sc),
                lpx_chip * 0.94,
                sc,
                FontRole::Mono,
                count_col,
            );
            state.hits.push((r, HitTarget::SevToggle(lvl)));
            cx += pw + spx(6, sc);
        }

        y += chip_bar_h + spx(6, sc);
    } else {
        y += spx(4, sc);
    }

    let rem_h = (area.y + area.h - y - spx(10, sc)).max(spx(60, sc));

    if !is_log {
        render_summary_table(
            state,
            surf,
            text,
            pal,
            Rect::new(inner_x, y, inner_w, rem_h),
        );
        return;
    }

    if let Some(ref err) = state.store.error {
        if state.store.events.is_empty() {
            let err_card = Rect::new(inner_x, y, inner_w, rem_h);
            draw_card(surf, err_card.x, err_card.y, err_card.w, err_card.h, sc, &pal.tok);
            let msg = format!("The log could not be read: {err}");
            draw_text_vcenter(
                surf,
                text,
                &msg,
                err_card.x + spx(24, sc),
                err_card.y + err_card.h / 2 - spx(14, sc),
                spx(28, sc),
                err_card.x + err_card.w - spx(24, sc),
                UI_LPX,
                sc,
                FontRole::UiRegular,
                pal.dim,
            );
            return;
        }
    }

    // Split middle vertically into Elevated Table Card + Pill Splitter + Elevated Inspector Card
    let vsplit_h = spx(10, sc).max(6);
    let preview_h = if state.show_preview {
        spx(state.preview_h, sc).clamp(spx(150, sc), (rem_h - spx(120, sc)).max(spx(150, sc)))
    } else {
        0
    };
    let table_h = if preview_h > 0 {
        (rem_h - preview_h - vsplit_h).max(spx(90, sc))
    } else {
        rem_h
    };

    render_event_table(
        state,
        surf,
        text,
        pal,
        Rect::new(inner_x, y, inner_w, table_h),
    );

    if preview_h > 0 {
        let sp_y = y + table_h;
        let grip_w = spx(42, sc).min(inner_w / 3);
        let grip_h = spx(3, sc).max(2);
        let grip_x = inner_x + (inner_w - grip_w) / 2;
        let grip_y = sp_y + (vsplit_h - grip_h) / 2;
        let grip_hov = state.hover == Some(HitTarget::SplitPreview)
            || matches!(state.drag, Some(DragKind::SplitPreview));
        fill_rounded_rect(
            surf,
            grip_x,
            grip_y,
            grip_w,
            grip_h,
            grip_h / 2,
            if grip_hov { pal.accent } else { pal.grey },
        );
        state.hits.push((
            Rect::new(inner_x, sp_y - spx(2, sc), inner_w, vsplit_h + spx(4, sc)),
            HitTarget::SplitPreview,
        ));
        let prev_r = Rect::new(inner_x, sp_y + vsplit_h, inner_w, preview_h);
        render_preview_pane(state, surf, text, pal, prev_r);
    }
}

#[inline]
fn scale_clamped(sc: f32) -> f32 {
    sc.clamp(0.75, 4.0)
}

fn render_event_table(
    state: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    card: Rect,
) {
    let sc = state.scale;
    let px1 = spx(1, sc).max(1);

    // Elevated Code C Card (12 lpx radius + 12% top specular rim in Dark mode)
    draw_card(surf, card.x, card.y, card.w, card.h, sc, &pal.tok);

    let inset_x = spx(6, sc);
    let inset_top = spx(5, sc);
    let inset_bot = spx(6, sc);
    let area = Rect::new(
        card.x + inset_x,
        card.y + inset_top,
        (card.w - inset_x * 2).max(spx(80, sc)),
        (card.h - inset_top - inset_bot).max(spx(40, sc)),
    );

    let sb_w = spx(12, sc);
    let hdr_h = spx(28, sc);
    let row_h = state.row_h_px();

    let cols = state.visible_columns();
    let head_labels = [
        "Level",
        "Date and Time",
        "Source",
        "Event ID",
        "Task Category",
        "User",
        "Message",
    ];

    let content_w = (area.w - sb_w - spx(2, sc)).max(spx(80, sc));

    // Compute physical column widths; last visible column stretches to fill remaining width
    let mut col_rects: Vec<(usize, i32, i32)> = Vec::with_capacity(cols.len());
    let mut cx = area.x;
    for (ci, &col_idx) in cols.iter().enumerate() {
        let w = if ci + 1 == cols.len() {
            let rem = (area.x + content_w) - cx;
            rem.max(spx(state.col_widths[col_idx], sc))
        } else {
            spx(state.col_widths[col_idx], sc)
        };
        col_rects.push((col_idx, cx, w));
        cx += w;
    }

    // Rounded Column Header Strip inside card
    let hdr_rad = ModernTokens::radius_px(8, area.w, hdr_h, sc);
    fill_rounded_rect(surf, area.x, area.y, area.w, hdr_h, hdr_rad, pal.panel);
    for (ci, &(col_idx, x, w)) in col_rects.iter().enumerate() {
        let r = Rect::new(x, area.y, w.min(area.x + content_w - x).max(0), hdr_h);
        if r.w <= 0 {
            continue;
        }
        let hovered = state.hover == Some(HitTarget::ColHeader(col_idx));
        if hovered {
            fill_rounded_rect(surf, r.x + px1, r.y + px1, (r.w - px1 * 2).max(1), r.h - px1 * 2, spx(6, sc), pal.head_hover);
        }
        let is_sort = state.sort_col as usize == col_idx;
        let text_max = if is_sort {
            r.x + r.w - spx(18, sc)
        } else {
            r.x + r.w - spx(6, sc)
        };
        draw_text_vcenter(
            surf,
            text,
            head_labels[col_idx],
            r.x + spx(8, sc),
            r.y,
            r.h,
            text_max,
            UI_LPX * 0.90,
            sc,
            FontRole::UiBold,
            if is_sort { pal.text } else { pal.head_text },
        );
        if is_sort {
            icons::draw_sort_arrow(
                surf,
                (r.x + r.w - spx(10, sc)) as f32,
                (r.y + r.h / 2) as f32,
                state.sort_desc,
                sc,
                pal.accent,
            );
        }
        if ci + 1 < col_rects.len() {
            surf.fill_rect(
                r.x + r.w - px1,
                r.y + spx(6, sc),
                px1,
                r.h - spx(12, sc),
                pal.head_line_r,
            );
        }
        state.hits.push((r, HitTarget::ColHeader(col_idx)));
        // Resizer grab zone on right edge
        let div_r = Rect::new(r.x + r.w - spx(3, sc), r.y, spx(6, sc), r.h);
        state.hits.push((div_r, HitTarget::ColDivider(col_idx)));
    }
    surf.fill_rect(area.x + spx(4, sc), area.y + hdr_h + spx(1, sc), area.w - spx(8, sc), px1, pal.head_line_b);

    // Table Body
    let body_top = area.y + hdr_h + spx(4, sc);
    let body_r = Rect::new(
        area.x,
        body_top,
        content_w,
        (area.y + area.h - body_top).max(1),
    );
    state.table_rect = body_r;
    state.clamp_table_scroll();

    let first_row = (state.table_scroll / row_h.max(1)).max(0) as usize;
    let offset_y = -(state.table_scroll % row_h.max(1));
    let max_vis = (body_r.h / row_h.max(1)) as usize + 2;
    let end_row = (first_row + max_vis).min(state.view_rows.len());
    let row_sep = mix_rgb(pal.bg, pal.border, 0.35);

    // Rows that are only partly scrolled into view still get their text drawn;
    // the surface has no clip rect, so the strips just outside the body are
    // saved here and put back after the rows (keeps the header and the card
    // edge clean while partial rows show their content instead of a blank band).
    let band_h = row_h + spx(4, sc);
    let saved_top = snapshot_band(surf, Rect::new(body_r.x, body_r.y - band_h, body_r.w, band_h));
    let saved_bot = snapshot_band(surf, Rect::new(body_r.x, body_r.y + body_r.h, body_r.w, band_h));

    let mut ry = body_r.y + offset_y;
    for view_i in first_row..end_row {
        if ry + row_h <= body_r.y {
            ry += row_h;
            continue;
        }
        if ry >= body_r.y + body_r.h {
            break;
        }
        let store_idx = state.view_rows[view_i];
        let clip_top = ry.max(body_r.y);
        let clip_bot = (ry + row_h).min(body_r.y + body_r.h);
        let row_r = Rect::new(body_r.x, clip_top, body_r.w, (clip_bot - clip_top).max(0));

        let selected = state.selected_view_row == Some(view_i);
        let hovered = state.hover == Some(HitTarget::TableRow(view_i));
        let hl_rad = ModernTokens::radius_px(6, row_r.w, row_r.h, sc);
        if selected {
            let bg = if state.focus == FocusTarget::Table {
                pal.sel
            } else {
                pal.sel_inactive
            };
            fill_rounded_rect(
                surf,
                row_r.x + spx(1, sc),
                row_r.y + px1,
                (row_r.w - spx(2, sc)).max(1),
                (row_r.h - px1 * 2).max(1),
                hl_rad,
                bg,
            );
            // Left accent bar inside selected row
            let bar_w = spx(3, sc).max(2);
            let bar_h = (row_r.h - spx(8, sc)).max(spx(8, sc));
            if bar_h <= row_r.h {
                fill_rounded_rect(
                    surf,
                    row_r.x + spx(2, sc),
                    row_r.y + (row_r.h - bar_h) / 2,
                    bar_w,
                    bar_h,
                    bar_w / 2,
                    pal.accent,
                );
            }
        } else if hovered {
            fill_rounded_rect(
                surf,
                row_r.x + spx(1, sc),
                row_r.y + px1,
                (row_r.w - spx(2, sc)).max(1),
                (row_r.h - px1 * 2).max(1),
                hl_rad,
                pal.hover,
            );
        } else if ry + row_h < body_r.y + body_r.h {
            surf.fill_rect(
                body_r.x + spx(8, sc),
                ry + row_h - px1,
                (body_r.w - spx(16, sc)).max(1),
                px1,
                row_sep,
            );
        }

        // Draw text/badges for every row that intersects the body; the parts
        // that spill past the body edges are restored from the saved bands below.
        {
            let ev = &state.store.events[store_idx];
            let sec_col = if selected { pal.text } else { pal.dim };
            for &(col_idx, cx_col, cw_col) in &col_rects {
                let max_x = (cx_col + cw_col - spx(6, sc)).min(body_r.x + body_r.w);
                if max_x <= cx_col + spx(6, sc) {
                    continue;
                }
                match col_idx {
                    0 => {
                        draw_severity_badge(
                            surf,
                            text,
                            ev.level,
                            cx_col + spx(8, sc),
                            ry,
                            row_h,
                            max_x,
                            sc,
                            pal,
                        );
                    }
                    1 => {
                        // Tabular monospace timestamp
                        let ts = journal::format_time(ev.rt_usec);
                        draw_text_vcenter(
                            surf,
                            text,
                            &ts,
                            cx_col + spx(8, sc),
                            ry,
                            row_h,
                            max_x,
                            UI_LPX * 0.88,
                            sc,
                            FontRole::Mono,
                            sec_col,
                        );
                    }
                    2 => {
                        // Bold source
                        let src = state.store.source(store_idx).to_string();
                        draw_text_vcenter(
                            surf,
                            text,
                            &src,
                            cx_col + spx(8, sc),
                            ry,
                            row_h,
                            max_x,
                            UI_LPX,
                            sc,
                            FontRole::UiBold,
                            pal.text,
                        );
                    }
                    3 => {
                        // Tabular monospace Event ID
                        let eid = ev.eid.to_string();
                        draw_text_vcenter(
                            surf,
                            text,
                            &eid,
                            cx_col + spx(8, sc),
                            ry,
                            row_h,
                            max_x,
                            UI_LPX * 0.90,
                            sc,
                            FontRole::Mono,
                            sec_col,
                        );
                    }
                    4 => {
                        draw_text_vcenter(
                            surf,
                            text,
                            journal::category_name(ev.cat),
                            cx_col + spx(8, sc),
                            ry,
                            row_h,
                            max_x,
                            UI_LPX * 0.95,
                            sc,
                            FontRole::UiRegular,
                            sec_col,
                        );
                    }
                    5 => {
                        let u = journal::user_name(ev.uid);
                        draw_text_vcenter(
                            surf,
                            text,
                            &u,
                            cx_col + spx(8, sc),
                            ry,
                            row_h,
                            max_x,
                            UI_LPX * 0.95,
                            sc,
                            FontRole::UiRegular,
                            sec_col,
                        );
                    }
                    _ => {
                        let msg = ev.first_line().to_string();
                        draw_text_vcenter(
                            surf,
                            text,
                            &msg,
                            cx_col + spx(8, sc),
                            ry,
                            row_h,
                            max_x,
                            UI_LPX * 0.96,
                            sc,
                            FontRole::UiRegular,
                            pal.text,
                        );
                    }
                }
            }
        }
        state.hits.push((row_r, HitTarget::TableRow(view_i)));
        ry += row_h;
    }
    restore_band(surf, saved_top);
    restore_band(surf, saved_bot);

    // Slim Rounded Pill Vertical Scrollbar inside card
    let sb_r = Rect::new(area.x + content_w + spx(2, sc), body_r.y, sb_w, body_r.h);
    state.table_track_rect = sb_r;
    let total_h = (state.view_rows.len() as i32).saturating_mul(row_h);
    if total_h > body_r.h && body_r.h > spx(24, sc) {
        let track_rad = sb_r.w / 2;
        fill_rounded_rect(surf, sb_r.x + spx(2, sc), sb_r.y, (sb_r.w - spx(4, sc)).max(2), sb_r.h, track_rad, pal.track);
        let min_thumb = spx(26, sc);
        // `clamp_len`: a short body (e.g. 25 px at 100%, 49-51 px at 200%) is below the
        // minimum thumb, and a plain `clamp(min, max)` with `min > max` panics.
        let thumb_h = nfua_common_rs::scrollbar::clamp_len(
            ((body_r.h as i64 * body_r.h as i64) / total_h.max(1) as i64).min(i32::MAX as i64) as i32,
            min_thumb,
            body_r.h,
        );
        let max_scroll = (total_h - body_r.h).max(1);
        let thumb_y = sb_r.y
            + (((state.table_scroll as i64) * ((body_r.h - thumb_h) as i64)) / max_scroll as i64)
                as i32;
        let thumb_r = Rect::new(
            sb_r.x + spx(2, sc),
            thumb_y,
            (sb_r.w - spx(4, sc)).max(4),
            thumb_h,
        );
        state.table_thumb_rect = thumb_r;
        let hov = state.hover == Some(HitTarget::TableScrollbar)
            || matches!(state.drag, Some(DragKind::TableScroll { .. }));
        let thumb_rad = ModernTokens::radius_px(pal.tok.r_pill, thumb_r.w, thumb_r.h, sc);
        fill_rounded_rect(
            surf,
            thumb_r.x,
            thumb_r.y,
            thumb_r.w,
            thumb_r.h,
            thumb_rad,
            if hov { pal.handle_hover } else { pal.handle },
        );
        let min_hit_w = (14.0 * sc).round() as i32;
        let hit_w = sb_r.w.max(min_hit_w);
        let hit_r = Rect::new(sb_r.x + sb_r.w - hit_w, sb_r.y, hit_w, sb_r.h);
        state.hits.push((hit_r, HitTarget::TableScrollbar));
    } else {
        state.table_thumb_rect = Rect::default();
    }
}

fn render_summary_table(
    state: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    card: Rect,
) {
    let sc = state.scale;
    let px1 = spx(1, sc).max(1);

    draw_card(surf, card.x, card.y, card.w, card.h, sc, &pal.tok);
    let inset_x = spx(8, sc);
    let inset_y = spx(6, sc);
    let area = Rect::new(
        card.x + inset_x,
        card.y + inset_y,
        (card.w - inset_x * 2).max(spx(80, sc)),
        (card.h - inset_y * 2).max(spx(40, sc)),
    );

    let hdr_h = spx(28, sc);
    let row_h = spx(28, sc);
    let ico_s = spx(16, sc);

    let ncols = state.summary_headers.len().max(1);
    let mut col_w = Vec::with_capacity(ncols);
    if ncols == 7 {
        let base = [160, 86, 170, 100, 84, 84, 84];
        let mut used = 0;
        for (i, &bw) in base.iter().enumerate() {
            let w = if i + 1 == 7 {
                (area.w - used).max(spx(bw, sc))
            } else {
                spx(bw, sc)
            };
            col_w.push(w);
            used += w;
        }
    } else if ncols == 3 {
        let w0 = spx(320, sc);
        let w1 = spx(140, sc);
        let w2 = (area.w - w0 - w1).max(spx(80, sc));
        col_w = vec![w0, w1, w2];
    } else {
        col_w = vec![area.w];
    }

    // Header
    let hdr_rad = ModernTokens::radius_px(8, area.w, hdr_h, sc);
    fill_rounded_rect(surf, area.x, area.y, area.w, hdr_h, hdr_rad, pal.panel);
    let mut cx = area.x;
    for (i, lbl) in state.summary_headers.iter().enumerate() {
        let cw = col_w[i];
        draw_text_vcenter(
            surf,
            text,
            lbl,
            cx + spx(8, sc),
            area.y,
            hdr_h,
            cx + cw - spx(4, sc),
            UI_LPX * 0.90,
            sc,
            FontRole::UiBold,
            pal.head_text,
        );
        if i + 1 < state.summary_headers.len() {
            surf.fill_rect(cx + cw - px1, area.y + spx(6, sc), px1, hdr_h - spx(12, sc), pal.head_line_r);
        }
        cx += cw;
    }
    surf.fill_rect(area.x + spx(4, sc), area.y + hdr_h + spx(1, sc), area.w - spx(8, sc), px1, pal.head_line_b);

    // Rows
    let mut ry = area.y + hdr_h + spx(4, sc);
    for (idx, row) in state.summary_rows.iter().enumerate() {
        if ry + row_h > area.y + area.h {
            break;
        }
        let rr = Rect::new(area.x, ry, area.w, row_h);
        let rad = ModernTokens::radius_px(6, rr.w, rr.h, sc);
        if state.summary_selected == Some(idx) {
            fill_rounded_rect(surf, rr.x, rr.y + px1, rr.w, rr.h - px1 * 2, rad, pal.sel);
        } else if state.hover == Some(HitTarget::SummaryRow(idx)) {
            fill_rounded_rect(surf, rr.x, rr.y + px1, rr.w, rr.h - px1 * 2, rad, pal.hover);
        }
        let role = if row.bold {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        if row.cols.len() == 1 {
            let mut tx = area.x + spx(10, sc);
            if row.log_icon {
                icons::draw_log_icon(surf, pal, pal.g_log, tx, ry + (row_h - ico_s) / 2, ico_s);
                tx += ico_s + spx(8, sc);
            }
            draw_text_vcenter(
                surf,
                text,
                &row.cols[0],
                tx,
                ry,
                row_h,
                area.x + area.w - spx(8, sc),
                UI_LPX,
                sc,
                role,
                pal.text,
            );
        } else {
            let mut rx = area.x;
            for (ci, val) in row.cols.iter().enumerate() {
                if ci >= col_w.len() {
                    break;
                }
                let cw = col_w[ci];
                let mut tx = rx + spx(8, sc);
                if ci == 0 {
                    if let Some(lvl) = row.level_icon {
                        let bw = draw_severity_badge(
                            surf,
                            text,
                            lvl,
                            tx,
                            ry,
                            row_h,
                            rx + cw - spx(4, sc),
                            sc,
                            pal,
                        );
                        tx += bw + spx(8, sc);
                    } else if row.log_icon {
                        icons::draw_log_icon(surf, pal, pal.g_log, tx, ry + (row_h - ico_s) / 2, ico_s);
                        tx += ico_s + spx(6, sc);
                    }
                }
                let cell_role = if ci >= 4 && ncols == 7 { FontRole::Mono } else { role };
                draw_text_vcenter(
                    surf,
                    text,
                    val,
                    tx,
                    ry,
                    row_h,
                    rx + cw - spx(4, sc),
                    UI_LPX,
                    sc,
                    cell_role,
                    pal.text,
                );
                rx += cw;
            }
        }
        state.hits.push((rr, HitTarget::SummaryRow(idx)));
        ry += row_h;
    }
}

fn render_preview_pane(
    state: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    card: Rect,
) {
    let sc = state.scale;
    let px1 = spx(1, sc).max(1);

    // Elevated Code C Inspector Detail Card (12 lpx radius + 12% top specular rim)
    draw_card(surf, card.x, card.y, card.w, card.h, sc, &pal.tok);

    // 1. Inspector Header Bar: [Severity Badge] [Event ID, Source] ... [General|Details] [Copy] [×]
    let hdr_h = spx(36, sc);
    let hdr_y = card.y + spx(3, sc);
    let ev_idx = state.current_event_idx();

    // Right-side controls laid out right-to-left
    let mut rx = card.x + card.w - spx(10, sc);

    // Close pill/circle button
    let close_s = spx(24, sc);
    let close_r = Rect::new(rx - close_s, hdr_y + (hdr_h - close_s) / 2, close_s, close_s);
    let close_hov = state.hover == Some(HitTarget::PreviewClose);
    if close_hov {
        let cr = ModernTokens::radius_px(pal.tok.r_pill, close_r.w, close_r.h, sc);
        fill_rounded_rect(surf, close_r.x, close_r.y, close_r.w, close_r.h, cr, CLOSE_HOVER_RED);
    }
    let cs = spx(11, sc);
    icons::draw_glyph_icon(
        surf,
        Glyph::Close,
        if close_hov { (255, 255, 255) } else { pal.dim },
        close_r.x + (close_r.w - cs) / 2,
        close_r.y + (close_r.h - cs) / 2,
        cs,
    );
    state.hits.push((close_r, HitTarget::PreviewClose));
    rx = close_r.x - spx(8, sc);

    // 1-Click Pill "Copy" button
    if ev_idx.is_some() {
        let copy_lbl = "Copy";
        let ctw = text.measure_width(copy_lbl, UI_LPX * 0.90, sc, FontRole::UiRegular);
        let copy_w = spx(13, sc) + spx(5, sc) + ctw + spx(18, sc);
        let copy_h = spx(24, sc);
        let copy_r = Rect::new(rx - copy_w, hdr_y + (hdr_h - copy_h) / 2, copy_w, copy_h);
        let copy_hov = state.hover == Some(HitTarget::PreviewCopy);
        draw_pill_btn(
            surf,
            text,
            copy_r,
            Some((Glyph::Copy, pal.accent)),
            copy_lbl,
            sc,
            pal,
            true,
            copy_hov,
            false,
        );
        state.hits.push((copy_r, HitTarget::PreviewCopy));
        rx = copy_r.x - spx(8, sc);
    }

    // Segmented Pill Tabs (General | Details)
    let tab_h = spx(24, sc);
    let gen_w = text.measure_width("General", UI_LPX * 0.90, sc, FontRole::UiBold) + spx(20, sc);
    let det_w = text.measure_width("Details", UI_LPX * 0.90, sc, FontRole::UiBold) + spx(20, sc);
    let seg_w = gen_w + det_w + spx(6, sc);
    let seg_x = (rx - seg_w).max(card.x + spx(10, sc));
    let seg_y = hdr_y + (hdr_h - tab_h) / 2;
    let seg_rad = ModernTokens::radius_px(pal.tok.r_pill, seg_w, tab_h, sc);
    fill_rounded_rect(surf, seg_x, seg_y, seg_w, tab_h, seg_rad, pal.panel);
    stroke_rounded_rect(surf, seg_x, seg_y, seg_w, tab_h, seg_rad, px1, pal.border);

    let mut tx = seg_x + spx(2, sc);
    for (tab, lbl, tw_box) in [
        (DetailsTab::General, "General", gen_w),
        (DetailsTab::Details, "Details", det_w),
    ] {
        let tr = Rect::new(tx, seg_y + spx(2, sc), tw_box, tab_h - spx(4, sc));
        let selected = state.details_tab == tab;
        let hov = !selected && state.hover == Some(HitTarget::PreviewTab(tab));
        let tr_rad = ModernTokens::radius_px(pal.tok.r_pill, tr.w, tr.h, sc);
        if selected {
            fill_rounded_rect(surf, tr.x, tr.y, tr.w, tr.h, tr_rad, pal.sel);
            stroke_rounded_rect(surf, tr.x, tr.y, tr.w, tr.h, tr_rad, px1, pal.accent);
        } else if hov {
            fill_rounded_rect(surf, tr.x, tr.y, tr.w, tr.h, tr_rad, pal.hover);
        }
        let role = if selected {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let tw = text.measure_width(lbl, UI_LPX * 0.90, sc, role);
        draw_text_vcenter(
            surf,
            text,
            lbl,
            tr.x + (tr.w - tw) / 2,
            tr.y,
            tr.h,
            tr.x + tr.w - spx(4, sc),
            UI_LPX * 0.90,
            sc,
            role,
            if selected { pal.text } else { pal.dim },
        );
        state.hits.push((tr, HitTarget::PreviewTab(tab)));
        tx += tw_box + spx(2, sc);
    }

    // Left side of header: Severity badge + Event title
    let title_max = seg_x - spx(10, sc);
    let mut lx = card.x + spx(12, sc);
    if let Some(idx) = ev_idx {
        let ev_lvl = state.store.events[idx].level;
        let bw = draw_severity_badge(surf, text, ev_lvl, lx, hdr_y, hdr_h, title_max, sc, pal);
        if bw > 0 {
            lx += bw + spx(8, sc);
        }
        let ev_title = format!(
            "Event {}, {}",
            state.store.events[idx].eid,
            state.store.source(idx)
        );
        draw_text_vcenter(
            surf,
            text,
            &ev_title,
            lx,
            hdr_y,
            hdr_h,
            title_max,
            UI_LPX,
            sc,
            FontRole::UiBold,
            pal.text,
        );
    } else {
        draw_text_vcenter(
            surf,
            text,
            "Select an event to inspect details",
            lx,
            hdr_y,
            hdr_h,
            title_max,
            UI_LPX,
            sc,
            FontRole::UiRegular,
            pal.dim,
        );
    }

    // Divider line below header
    let body_top = hdr_y + hdr_h + spx(2, sc);
    surf.fill_rect(
        card.x + spx(10, sc),
        body_top - px1,
        (card.w - spx(20, sc)).max(1),
        px1,
        pal.line,
    );

    let Some(idx) = ev_idx else { return };

    // 2. Tab Body
    let pad = spx(10, sc);
    let inner = Rect::new(
        card.x + pad,
        body_top + spx(8, sc),
        (card.w - pad * 2).max(1),
        (card.y + card.h - body_top - spx(16, sc)).max(1),
    );

    match state.details_tab {
        DetailsTab::General => {
            render_preview_general(state, surf, text, pal, inner, idx);
        }
        DetailsTab::Details => {
            render_preview_details(state, surf, text, pal, inner, idx);
        }
    }
}

/// Copy of a rectangle of surface pixels (clipped to the surface), used to
/// emulate a clip rect around the event table body.
pub(crate) struct SavedBand {
    rect: Rect,
    pixels: Vec<u8>,
}

pub(crate) fn snapshot_band(surf: &ShmSurface, r: Rect) -> Option<SavedBand> {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let x0 = r.x.clamp(0, bw);
    let y0 = r.y.clamp(0, bh);
    let x1 = (r.x + r.w).clamp(0, bw);
    let y1 = (r.y + r.h).clamp(0, bh);
    if x0 >= x1 || y0 >= y1 {
        return None;
    }
    let stride = bw as usize * 4;
    let row_bytes = (x1 - x0) as usize * 4;
    let src = surf.pixels();
    let mut pixels = Vec::with_capacity(row_bytes * (y1 - y0) as usize);
    for y in y0..y1 {
        let off = y as usize * stride + x0 as usize * 4;
        pixels.extend_from_slice(src.get(off..off + row_bytes)?);
    }
    Some(SavedBand {
        rect: Rect::new(x0, y0, x1 - x0, y1 - y0),
        pixels,
    })
}

pub(crate) fn restore_band(surf: &mut ShmSurface, saved: Option<SavedBand>) {
    let Some(band) = saved else { return };
    let bw = surf.width() as i32;
    let r = band.rect;
    if r.x + r.w > bw || r.y + r.h > surf.height() as i32 {
        return;
    }
    let stride = bw as usize * 4;
    let row_bytes = r.w as usize * 4;
    let dst = surf.pixels_mut();
    for (i, chunk) in band.pixels.chunks_exact(row_bytes).enumerate() {
        let off = (r.y as usize + i) * stride + r.x as usize * 4;
        if let Some(d) = dst.get_mut(off..off + row_bytes) {
            d.copy_from_slice(chunk);
        }
    }
}

/// Field values are drawn on one line in the friendly Details view: turn line
/// breaks and tabs into spaces so multi-line messages do not run words together.
pub(crate) fn single_line_value(v: &str) -> String {
    if !v.contains(['\n', '\r', '\t']) {
        return v.to_string();
    }
    v.replace("\r\n", " ").replace(['\n', '\r', '\t'], " ")
}

pub(crate) fn wrap_text_lines(text: &mut TextEngine, s: &str, max_w: i32, lpx: f32, scale: f32, role: FontRole) -> Vec<String> {
    let mut out = Vec::new();
    let max_w = max_w.max(40);
    for raw_line in s.lines() {
        if raw_line.is_empty() {
            out.push(String::new());
            continue;
        }
        if text.measure_width(raw_line, lpx, scale, role) <= max_w {
            out.push(raw_line.to_string());
            continue;
        }
        let mut cur = String::new();
        for word in raw_line.split_inclusive(' ') {
            let cand = format!("{cur}{word}");
            if text.measure_width(&cand, lpx, scale, role) <= max_w {
                cur = cand;
                continue;
            }
            if !cur.is_empty() {
                out.push(cur.trim_end().to_string());
                cur.clear();
            }
            if text.measure_width(word.trim_end(), lpx, scale, role) <= max_w {
                cur = word.to_string();
                continue;
            }
            // A single word wider than the box (long path, hash, URL): break it
            // by characters so nothing is cut off with an ellipsis.
            for ch in word.chars() {
                let mut next = cur.clone();
                next.push(ch);
                if !cur.is_empty() && text.measure_width(next.trim_end(), lpx, scale, role) > max_w {
                    out.push(std::mem::take(&mut cur));
                    cur.push(ch);
                } else {
                    cur = next;
                }
            }
        }
        if !cur.is_empty() {
            out.push(cur.trim_end().to_string());
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn render_preview_general(
    state: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    inner: Rect,
    idx: usize,
) {
    let sc = state.scale;
    let px1 = spx(1, sc).max(1);
    let grid_row_h = spx(18, sc);
    let grid_h = grid_row_h * 7 + spx(8, sc);
    let msg_h = (inner.h - grid_h - spx(8, sc)).max(spx(54, sc));

    // Clean Monospace Message Card (10 lpx rounded inner surface)
    let msg_r = Rect::new(inner.x, inner.y, inner.w, msg_h);
    state.preview_msg_rect = msg_r;
    let msg_rad = ModernTokens::radius_px(pal.tok.r_input, msg_r.w, msg_r.h, sc);
    fill_rounded_rect(surf, msg_r.x, msg_r.y, msg_r.w, msg_r.h, msg_rad, pal.panel);
    stroke_rounded_rect(surf, msg_r.x, msg_r.y, msg_r.w, msg_r.h, msg_rad, px1, pal.border);
    state.hits.push((msg_r, HitTarget::PreviewMsgBox));

    let msg_pad = spx(10, sc);
    let msg_str = state.store.events[idx].message.clone();
    let lines = wrap_text_lines(
        text,
        &msg_str,
        msg_r.w - msg_pad * 2,
        MONO_LPX * 0.96,
        sc,
        FontRole::Mono,
    );
    let line_h = spx(17, sc);
    let max_scroll = ((lines.len() as i32 * line_h) - (msg_r.h - msg_pad * 2)).max(0);
    state.msg_scroll = state.msg_scroll.clamp(0, max_scroll);
    let mut ly = msg_r.y + spx(7, sc) - state.msg_scroll;
    for ln in &lines {
        if ly >= msg_r.y + spx(3, sc) && ly + line_h <= msg_r.y + msg_r.h - spx(3, sc) {
            draw_text_vcenter(
                surf,
                text,
                ln,
                msg_r.x + msg_pad,
                ly,
                line_h,
                msg_r.x + msg_r.w - msg_pad,
                MONO_LPX * 0.96,
                sc,
                FontRole::Mono,
                pal.text,
            );
        }
        ly += line_h;
    }

    // 2-Column Metadata Grid
    let gy = msg_r.y + msg_r.h + spx(8, sc);
    let half_w = inner.w / 2;
    let lbl_w_left = spx(82, sc);
    let lbl_w_right = spx(104, sc);

    let log_name = state
        .current_spec()
        .map(|s| s.name.clone())
        .unwrap_or_else(|| "System".into());
    let log_kind = state
        .current_spec()
        .map(|s| s.kind)
        .unwrap_or(LogKind::System);
    let ev = &state.store.events[idx];
    let host_disp = state.store.host_display(idx);
    let boot_short: String = state.store.boot(idx).chars().take(12).collect();

    let left_rows: [(&str, String, bool); 7] = [
        ("Log Name:", log_name, false),
        ("Source:", state.store.source(idx).to_string(), false),
        ("Event ID:", ev.eid.to_string(), true),
        ("Level:", state.store.level_full_str(idx), false),
        ("User:", journal::user_name(ev.uid), false),
        ("Process:", state.store.process_str(idx), true),
        ("Unit:", state.store.unit(idx).to_string(), true),
    ];
    let right_rows: [(&str, String, bool); 6] = [
        ("Logged:", journal::format_time(ev.rt_usec), true),
        ("Task Category:", journal::category_name(ev.cat).to_string(), false),
        ("Keywords:", state.store.keywords_str(idx, log_kind), false),
        ("Computer:", host_disp, false),
        ("Boot:", boot_short, true),
        ("Message ID:", ev.message_id.clone(), true),
    ];

    for (r, (k, v, is_mono)) in left_rows.iter().enumerate() {
        let ry = gy + (r as i32) * grid_row_h;
        if ry + grid_row_h > inner.y + inner.h + spx(2, sc) {
            break;
        }
        draw_text_vcenter(
            surf,
            text,
            k,
            inner.x + spx(2, sc),
            ry,
            grid_row_h,
            inner.x + lbl_w_left,
            UI_LPX * 0.94,
            sc,
            FontRole::UiRegular,
            pal.dim,
        );
        let (role, lpx) = if *is_mono {
            (FontRole::Mono, MONO_LPX * 0.92)
        } else {
            (FontRole::UiRegular, UI_LPX * 0.96)
        };
        draw_text_vcenter(
            surf,
            text,
            v,
            inner.x + lbl_w_left + spx(4, sc),
            ry,
            grid_row_h,
            inner.x + half_w - spx(8, sc),
            lpx,
            sc,
            role,
            pal.text,
        );
    }

    let rx = inner.x + half_w;
    for (r, (k, v, is_mono)) in right_rows.iter().enumerate() {
        let ry = gy + (r as i32) * grid_row_h;
        if ry + grid_row_h > inner.y + inner.h + spx(2, sc) {
            break;
        }
        draw_text_vcenter(
            surf,
            text,
            k,
            rx,
            ry,
            grid_row_h,
            rx + lbl_w_right,
            UI_LPX * 0.94,
            sc,
            FontRole::UiRegular,
            pal.dim,
        );
        let (role, lpx) = if *is_mono {
            (FontRole::Mono, MONO_LPX * 0.92)
        } else {
            (FontRole::UiRegular, UI_LPX * 0.96)
        };
        draw_text_vcenter(
            surf,
            text,
            v,
            rx + lbl_w_right + spx(4, sc),
            ry,
            grid_row_h,
            inner.x + inner.w,
            lpx,
            sc,
            role,
            pal.text,
        );
    }
}

fn render_preview_details(
    state: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    inner: Rect,
    idx: usize,
) {
    let sc = state.scale;
    let px1 = spx(1, sc).max(1);
    let radio_h = spx(24, sc);

    // Pill toggle buttons: Friendly View | Text View
    let mut rx = inner.x;
    for (view_mode, lbl) in [
        (DetailsView::Friendly, "Friendly View"),
        (DetailsView::Text, "Text View"),
    ] {
        let active = state.details_view == view_mode;
        let hov = state.hover == Some(HitTarget::DetailsRadio(view_mode));
        let tw = text.measure_width(lbl, UI_LPX * 0.90, sc, FontRole::UiBold);
        let rr = Rect::new(rx, inner.y, spx(22, sc) + tw + spx(10, sc), radio_h);
        let rad = ModernTokens::radius_px(pal.tok.r_pill, rr.w, rr.h, sc);
        let (bg, bdr) = if active {
            (pal.sel, pal.accent)
        } else if hov {
            (pal.hover, pal.button_hover_border)
        } else {
            (pal.panel, pal.border)
        };
        fill_rounded_rect(surf, rr.x, rr.y, rr.w, rr.h, rad, bg);
        stroke_rounded_rect(surf, rr.x, rr.y, rr.w, rr.h, rad, px1, bdr);
        icons::draw_radio_button(
            surf,
            (rr.x + spx(11, sc)) as f32,
            (rr.y + rr.h / 2) as f32,
            sc * 0.85,
            active,
            pal,
        );
        draw_text_vcenter(
            surf,
            text,
            lbl,
            rr.x + spx(22, sc),
            rr.y,
            rr.h,
            rr.x + rr.w - spx(8, sc),
            UI_LPX * 0.90,
            sc,
            if active { FontRole::UiBold } else { FontRole::UiRegular },
            if active { pal.text } else { pal.dim },
        );
        state.hits.push((rr, HitTarget::DetailsRadio(view_mode)));
        rx += rr.w + spx(8, sc);
    }

    let box_y = inner.y + radio_h + spx(6, sc);
    let box_r = Rect::new(
        inner.x,
        box_y,
        inner.w,
        (inner.y + inner.h - box_y).max(spx(30, sc)),
    );
    state.details_area_rect = box_r;
    let box_rad = ModernTokens::radius_px(pal.tok.r_input, box_r.w, box_r.h, sc);
    fill_rounded_rect(surf, box_r.x, box_r.y, box_r.w, box_r.h, box_rad, pal.panel);
    stroke_rounded_rect(surf, box_r.x, box_r.y, box_r.w, box_r.h, box_rad, px1, pal.border);
    state.hits.push((box_r, HitTarget::DetailsScrollArea));

    let pad = spx(8, sc);
    let line_h = spx(18, sc);

    match state.details_view {
        DetailsView::Text => {
            let raw = state.store.format_raw_fields(idx);
            let lines: Vec<&str> = raw.lines().collect();
            let max_scroll = ((lines.len() as i32 * line_h) - (box_r.h - pad * 2)).max(0);
            state.details_scroll = state.details_scroll.clamp(0, max_scroll);
            let mut ly = box_r.y + pad - state.details_scroll;
            for ln in lines {
                if ly >= box_r.y + spx(3, sc) && ly + line_h <= box_r.y + box_r.h - spx(3, sc) {
                    draw_text_vcenter(
                        surf,
                        text,
                        ln,
                        box_r.x + pad,
                        ly,
                        line_h,
                        box_r.x + box_r.w - pad,
                        MONO_LPX * 0.94,
                        sc,
                        FontRole::Mono,
                        pal.text,
                    );
                }
                ly += line_h;
            }
        }
        DetailsView::Friendly => {
            let fields = state.store.fields_for(idx);
            let mut data_fields = Vec::new();
            let mut sys_fields = Vec::new();
            for (k, v) in fields {
                if k.starts_with('_') {
                    sys_fields.push((k, v));
                } else {
                    data_fields.push((k, v));
                }
            }
            let total_rows = 2
                + if state.details_expand_data { data_fields.len() } else { 0 }
                + if state.details_expand_sys { sys_fields.len() } else { 0 };
            let max_scroll = ((total_rows as i32 * line_h) - (box_r.h - pad * 2)).max(0);
            state.details_scroll = state.details_scroll.clamp(0, max_scroll);
            let mut ly = box_r.y + pad - state.details_scroll;
            let key_col_w = spx(232, sc);

            let sections = [
                ("EventData", true, state.details_expand_data, &data_fields),
                ("System", false, state.details_expand_sys, &sys_fields),
            ];
            for (sec_name, is_data, is_exp, items) in sections {
                if ly >= box_r.y + spx(3, sc) && ly + line_h <= box_r.y + box_r.h - spx(3, sc) {
                    let sr = Rect::new(box_r.x + spx(4, sc), ly, box_r.w - spx(8, sc), line_h);
                    let cx = (box_r.x + spx(14, sc)) as f32;
                    let cy = (ly + line_h / 2) as f32;
                    if is_exp {
                        icons::draw_chevron_down(surf, cx, cy, sc * 0.9, pal.accent);
                    } else {
                        icons::draw_chevron_right(surf, cx, cy, sc * 0.9, pal.accent);
                    }
                    draw_text_vcenter(
                        surf,
                        text,
                        sec_name,
                        box_r.x + spx(24, sc),
                        ly,
                        line_h,
                        box_r.x + box_r.w - pad,
                        UI_LPX,
                        sc,
                        FontRole::UiBold,
                        pal.text,
                    );
                    state.hits.push((sr, HitTarget::DetailsSectionToggle(is_data)));
                }
                ly += line_h;
                if is_exp {
                    for (k, v) in items {
                        if ly >= box_r.y + spx(3, sc) && ly + line_h <= box_r.y + box_r.h - spx(3, sc) {
                            draw_text_vcenter(
                                surf,
                                text,
                                k,
                                box_r.x + spx(28, sc),
                                ly,
                                line_h,
                                box_r.x + spx(28, sc) + key_col_w,
                                MONO_LPX * 0.90,
                                sc,
                                FontRole::Mono,
                                pal.dim,
                            );
                            draw_text_vcenter(
                                surf,
                                text,
                                &single_line_value(v),
                                box_r.x + spx(34, sc) + key_col_w,
                                ly,
                                line_h,
                                box_r.x + box_r.w - pad,
                                MONO_LPX * 0.92,
                                sc,
                                FontRole::Mono,
                                pal.text,
                            );
                        }
                        ly += line_h;
                    }
                }
            }
        }
    }
}

fn render_actions_pane(
    state: &mut AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    area: Rect,
) {
    let sc = state.scale;
    let px1 = spx(1, sc).max(1);
    surf.fill_rect(area.x, area.y, area.w, area.h, pal.chrome);

    // Elevated Code C Actions Card
    let card = Rect::new(
        area.x + spx(2, sc),
        area.y + spx(8, sc),
        (area.w - spx(12, sc)).max(spx(100, sc)),
        (area.h - spx(18, sc)).max(spx(60, sc)),
    );
    draw_card(surf, card.x, card.y, card.w, card.h, sc, &pal.tok);

    let head_h = spx(30, sc);
    let row_h = spx(26, sc);
    let ico_s = spx(15, sc);

    // Top "Actions" header inside card
    let hy = card.y + spx(3, sc);
    draw_text_vcenter(
        surf,
        text,
        "Actions",
        card.x + spx(12, sc),
        hy,
        head_h,
        card.x + card.w - spx(12, sc),
        UI_LPX * 1.05,
        sc,
        FontRole::UiBold,
        pal.text,
    );
    surf.fill_rect(
        card.x + spx(8, sc),
        hy + head_h,
        (card.w - spx(16, sc)).max(1),
        px1,
        pal.line,
    );

    let sections = state.action_sections();
    let mut y = hy + head_h + spx(6, sc);
    for (title, items) in sections {
        if y + row_h > card.y + card.h - spx(6, sc) {
            break;
        }
        let collapsed = state.collapsed_actions.contains(&title);
        let hr = Rect::new(card.x + spx(6, sc), y, (card.w - spx(12, sc)).max(1), row_h);
        let sec_hov = state.hover == Some(HitTarget::ActionSection(title.clone()));
        let sec_rad = ModernTokens::radius_px(8, hr.w, hr.h, sc);
        fill_rounded_rect(
            surf,
            hr.x,
            hr.y,
            hr.w,
            hr.h,
            sec_rad,
            if sec_hov { pal.section_hover } else { pal.panel },
        );
        draw_text_vcenter(
            surf,
            text,
            &title,
            hr.x + spx(8, sc),
            hr.y,
            hr.h,
            hr.x + hr.w - spx(22, sc),
            UI_LPX * 0.94,
            sc,
            FontRole::UiBold,
            pal.text,
        );
        let cx = (hr.x + hr.w - spx(12, sc)) as f32;
        let cy = (hr.y + hr.h / 2) as f32;
        if collapsed {
            icons::draw_chevron_down(surf, cx, cy, sc * 0.85, pal.section_text);
        } else {
            icons::draw_chevron_up(surf, cx, cy, sc * 0.85, pal.section_text);
        }
        state.hits.push((hr, HitTarget::ActionSection(title.clone())));
        y += row_h + spx(2, sc);

        if !collapsed {
            for (key, lbl, glyph, col, enabled, has_sub) in items {
                if y + row_h > card.y + card.h - spx(6, sc) {
                    break;
                }
                let r = Rect::new(card.x + spx(6, sc), y, (card.w - spx(12, sc)).max(1), row_h);
                let hov = enabled && state.hover == Some(HitTarget::ActionItem(key.to_string()));
                if hov {
                    let hrad = ModernTokens::radius_px(8, r.w, r.h, sc);
                    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, hrad, pal.hover);
                }
                let ic_col = if enabled { col } else { pal.disabled };
                icons::draw_glyph_icon(
                    surf,
                    glyph,
                    ic_col,
                    r.x + spx(8, sc),
                    r.y + (r.h - ico_s) / 2,
                    ico_s,
                );
                let lbl_right_pad = if has_sub { spx(18, sc) } else { spx(8, sc) };
                draw_text_vcenter(
                    surf,
                    text,
                    lbl,
                    r.x + spx(28, sc),
                    r.y,
                    r.h,
                    r.x + r.w - lbl_right_pad,
                    UI_LPX * 0.96,
                    sc,
                    FontRole::UiRegular,
                    if enabled { pal.text } else { pal.disabled },
                );
                if has_sub {
                    icons::draw_chevron_right(
                        surf,
                        (r.x + r.w - spx(11, sc)) as f32,
                        (r.y + r.h / 2) as f32,
                        sc * 0.75,
                        if enabled { pal.dim } else { pal.disabled },
                    );
                }
                if enabled {
                    state.hits.push((r, HitTarget::ActionItem(key.to_string())));
                    state.action_item_rects.insert(key.to_string(), r);
                }
                y += row_h;
            }
        }
        y += spx(6, sc);
    }
}

fn render_status_bar(
    state: &AppState,
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    area: Rect,
) {
    let sc = state.scale;
    let px1 = spx(1, sc).max(1);
    surf.fill_rect(area.x, area.y, area.w, area.h, pal.nav);
    surf.fill_rect(area.x, area.y, area.w, px1, pal.line);

    let fallback_msg;
    let status_txt = if let Some(msg) = state.active_status_msg() {
        msg
    } else if let Some(sp) = state.current_spec() {
        fallback_msg = if state.filter.is_active() {
            format!(
                "{}  •  Showing {} of {} events  •  {}",
                sp.name,
                journal::format_number(state.view_rows.len() as u64),
                journal::format_number(state.store.events.len() as u64),
                state.filter.describe()
            )
        } else {
            format!(
                "{}  •  {} events",
                sp.name,
                journal::format_number(state.store.events.len() as u64)
            )
        };
        fallback_msg.as_str()
    } else {
        "Ready"
    };

    draw_text_vcenter(
        surf,
        text,
        status_txt,
        area.x + spx(12, sc),
        area.y,
        area.h,
        area.x + area.w - spx(28, sc),
        UI_LPX * 0.90,
        sc,
        FontRole::UiRegular,
        pal.dim,
    );

    // Subtle resize grip dots at bottom-right
    let dot = spx(2, sc).max(1);
    let step = spx(4, sc).max(2);
    for row in 0..3 {
        for col in 0..=row {
            let gx = area.x + area.w - spx(5, sc) - (col * step);
            let gy = area.y + area.h - spx(5, sc) - ((2 - row) * step);
            surf.fill_rect(gx, gy, dot, dot, pal.grey);
        }
    }
}
