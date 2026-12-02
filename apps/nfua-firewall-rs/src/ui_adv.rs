//! Advanced Security console (`NFUA Firewall with Advanced Security` / `wf.msc`) —
//! modernized with **C6 — Titanium Neon** (sleek sidebar with active pill & accent bar,
//! live search + quick filter pills + accent `+ New Rule` pill, 36 lpx rule rows with
//! color-coded `ALLOW` / `DENY` / `LIMIT` pill badges, bold port/protocol pills, and
//! inline `Enable/Disable` + `Delete` action pills), while preserving 100% of MMC
//! workflows, sorting, multi-select, splitter/column drag, and strict `TableGeom` clipping.

use std::collections::HashSet;

use nfua_common_rs::modern_ui::{mix_rgb, ModernTokens};
use nfua_common_rs::scrollbar::{HScrollbar, VScrollbar};
use nfua_common_rs::text::{FontRole, TextEngine};

use crate::icons::FirewallIcons;
use crate::model::{rows_for_direction, sorted_rule_rows, FirewallState, RuleRow, Settings};
use crate::theme::{px, Palette, Rgb};
use crate::ui_draw::{
    button_width, draw_badge_pill_clipped, draw_button_clipped, draw_card_clipped,
    draw_hscrollbar, draw_search_box_clipped, draw_sort_triangle_clipped,
    draw_text_centered_y_clipped, draw_text_elided_cy_clipped, draw_triangle_clipped,
    draw_vscrollbar_clipped, draw_wrapped_clipped, fill_rect_clipped, fill_rounded_rect_clipped,
    stroke_rounded_rect_clipped, PixelTarget, TableGeom, UiRect,
};

pub const ADV_TITLE: &str = "NFUA Firewall with Advanced Security";
pub const ROOT_TEXT: &str = "NFUA Firewall with Advanced Security on Local Computer";

pub const COLUMNS: &[(&str, &str, i32)] = &[
    ("name", "Name", 240),
    ("group", "Group", 150),
    ("profile", "Profile", 80),
    ("enabled", "Enabled", 78),
    ("action", "Action", 104),
    ("program", "Program", 130),
    ("local_address", "Local Address", 105),
    ("remote_address", "Remote Address", 115),
    ("protocol", "Protocol", 78),
    ("local_port", "Local Port", 92),
    ("remote_port", "Remote Port", 88),
    ("interface", "Interface", 76),
];

pub const MONITOR_COLUMNS: &[(&str, i32)] = &[
    ("Name", 240),
    ("Direction", 88),
    ("Profile", 80),
    ("Action", 104),
    ("Protocol", 78),
    ("Local Port", 92),
    ("Remote Address", 115),
    ("Remote Port", 88),
    ("Program", 130),
    ("Interface", 76),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdvNode {
    Root,
    Inbound,
    Outbound,
    Monitoring,
    MonitorFw,
}

impl AdvNode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Root => "root",
            Self::Inbound => "in",
            Self::Outbound => "out",
            Self::Monitoring => "monitoring",
            Self::MonitorFw => "monitor_fw",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s {
            "in" => Self::Inbound,
            "out" => Self::Outbound,
            "monitoring" => Self::Monitoring,
            "monitor_fw" => Self::MonitorFw,
            _ => Self::Root,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdvQuickFilter {
    All,
    Allow,
    Deny,
    Tcp,
    Udp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdvHit {
    Menu(usize),
    Toolbar(String),
    TreeNode(AdvNode),
    Splitter(usize), // 0 = left, 1 = right
    ColHeader(usize),
    ColDivider(usize),
    RuleRow(String, usize), // (id, visible_index)
    OverviewLink(String),
    ActionSection(String),
    ActionItem(String, UiRect),
    // Modern search, quick filter pills, and inline rule row actions
    SearchBox,
    SearchClear,
    QuickFilter(AdvQuickFilter),
    InlineToggle(String, bool), // (rule_id, target_enabled)
    InlineDelete(String),       // (rule_id)
}

#[derive(Debug, Clone)]
pub struct AdvHitEntry {
    pub rect: UiRect,
    pub hit: AdvHit,
    pub cursor: AdvCursor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdvCursor {
    Arrow,
    Pointer,
    ResizeEW,
    Text,
}

#[derive(Debug, Clone, Copy)]
enum AdvDrag {
    VScroll { grab_off: i32 },
    HScroll { grab_off: i32 },
    ColResize { col: usize, start_x: i32, start_w: i32 },
}

pub struct AdvView {
    pub node: AdvNode,
    pub show_tree: bool,
    pub show_actions: bool,
    pub tree_w_logical: i32,
    pub actions_w_logical: i32,
    pub sort_col: usize,
    pub sort_asc: bool,
    pub selected_ids: HashSet<String>,
    pub last_clicked_idx: Option<usize>,
    pub collapsed_sections: HashSet<String>,
    pub search_query: String,
    pub search_focused: bool,
    pub quick_filter: AdvQuickFilter,
    pub scroll_y: i32,
    pub max_scroll_y: i32,
    pub scroll_x: i32,
    pub max_scroll_x: i32,
    pub hover_x: i32,
    pub hover_y: i32,
    pub dragging_splitter: Option<usize>,
    drag: Option<AdvDrag>,
    pub col_widths: Vec<i32>,
    pub monitor_col_widths: Vec<i32>,
    pub menubar_rects: Vec<(i32, i32, i32, i32)>,
    pub table_rect: UiRect,
    pub table_geom: TableGeom,
    pub vscroll: Option<VScrollbar>,
    pub vscroll_track: UiRect,
    pub vscroll_thumb: Option<UiRect>,
    pub hscroll: Option<HScrollbar>,
    pub hscroll_track: UiRect,
    pub hscroll_thumb: Option<UiRect>,
    pub content_h: i32,
    pub view_h: i32,
    pub content_w: i32,
    pub view_w: i32,
    pub middle_rect: UiRect,
    pub visible_row_cache: Vec<RuleRow>,
    pub hits: Vec<AdvHitEntry>,
}

impl AdvView {
    pub fn new(show_actions: bool) -> Self {
        Self {
            node: AdvNode::Root,
            show_tree: true,
            show_actions,
            tree_w_logical: 236,
            actions_w_logical: 210,
            sort_col: 0,
            sort_asc: true,
            selected_ids: HashSet::new(),
            last_clicked_idx: None,
            collapsed_sections: HashSet::new(),
            search_query: String::new(),
            search_focused: false,
            quick_filter: AdvQuickFilter::All,
            scroll_y: 0,
            max_scroll_y: 0,
            scroll_x: 0,
            max_scroll_x: 0,
            hover_x: -1,
            hover_y: -1,
            dragging_splitter: None,
            drag: None,
            col_widths: COLUMNS.iter().map(|c| c.2).collect(),
            monitor_col_widths: MONITOR_COLUMNS.iter().map(|c| c.1).collect(),
            menubar_rects: Vec::new(),
            table_rect: UiRect::default(),
            table_geom: TableGeom::default(),
            vscroll: None,
            vscroll_track: UiRect::default(),
            vscroll_thumb: None,
            hscroll: None,
            hscroll_track: UiRect::default(),
            hscroll_thumb: None,
            content_h: 0,
            view_h: 0,
            content_w: 0,
            view_w: 0,
            middle_rect: UiRect::default(),
            visible_row_cache: Vec::new(),
            hits: Vec::new(),
        }
    }

    pub fn select_node(&mut self, node: AdvNode) {
        if self.node != node {
            self.node = node;
            self.selected_ids.clear();
            self.last_clicked_idx = None;
            self.search_focused = false;
            self.scroll_y = 0;
            self.scroll_x = 0;
            self.drag = None;
        }
    }

    fn push_hit(&mut self, rect: UiRect, clip: UiRect, hit: AdvHit, cursor: AdvCursor) {
        let clipped = rect.intersect(clip);
        if !clipped.is_empty() {
            self.hits.push(AdvHitEntry {
                rect: clipped,
                hit,
                cursor,
            });
        }
    }

    pub fn hit_test(&self, x: i32, y: i32) -> Option<&AdvHitEntry> {
        self.hits.iter().rev().find(|h| h.rect.contains(x, y))
    }

    pub fn cursor_at(&self, x: i32, y: i32) -> AdvCursor {
        if self.dragging_splitter.is_some()
            || matches!(self.drag, Some(AdvDrag::ColResize { .. }))
        {
            return AdvCursor::ResizeEW;
        }
        if self.drag.is_some() {
            return AdvCursor::Arrow;
        }
        self.hit_test(x, y)
            .map(|h| h.cursor)
            .unwrap_or(AdvCursor::Arrow)
    }

    /// Start scrollbar drag/page-jump or column divider resize on ButtonPress.
    /// Returns `true` if consumed.
    pub fn begin_drag(&mut self, x: i32, y: i32) -> bool {
        if let Some(AdvHitEntry {
            hit: AdvHit::ColDivider(col),
            ..
        }) = self.hit_test(x, y)
        {
            let col = *col;
            let widths = if self.node == AdvNode::MonitorFw {
                &self.monitor_col_widths
            } else {
                &self.col_widths
            };
            if let Some(&start_w) = widths.get(col) {
                self.drag = Some(AdvDrag::ColResize {
                    col,
                    start_x: x,
                    start_w,
                });
                return true;
            }
        }
        if let Some(sb) = self.vscroll {
            if let Some((grab_off, jumped)) = sb.on_press(x, y) {
                if let Some(ns) = jumped {
                    self.scroll_y = ns;
                }
                self.drag = Some(AdvDrag::VScroll { grab_off });
                return true;
            }
        }
        if let Some(sb) = self.hscroll {
            if let Some((grab_off, jumped)) = sb.on_press(x, y) {
                if let Some(ns) = jumped {
                    self.scroll_x = ns;
                }
                self.drag = Some(AdvDrag::HScroll { grab_off });
                return true;
            }
        }
        false
    }

    pub fn update_drag(&mut self, x: i32, y: i32, scale: f32) -> bool {
        let Some(d) = self.drag else {
            return false;
        };
        match d {
            AdvDrag::VScroll { grab_off } => {
                if let Some(sb) = self.vscroll {
                    self.scroll_y = sb.drag_scroll(y, grab_off);
                }
            }
            AdvDrag::HScroll { grab_off } => {
                if let Some(sb) = self.hscroll {
                    self.scroll_x = sb.drag_scroll(x, grab_off);
                }
            }
            AdvDrag::ColResize {
                col,
                start_x,
                start_w,
            } => {
                let d_logical = ((x - start_x) as f32 / scale.max(0.5)).round() as i32;
                let widths = if self.node == AdvNode::MonitorFw {
                    &mut self.monitor_col_widths
                } else {
                    &mut self.col_widths
                };
                if let Some(w) = widths.get_mut(col) {
                    *w = (start_w + d_logical).clamp(52, 520);
                }
            }
        }
        true
    }

    pub fn end_drag(&mut self) -> bool {
        let a = self.dragging_splitter.take().is_some();
        let b = self.drag.take().is_some();
        a || b
    }

    pub fn scroll_by(&mut self, dy: i32, dx: i32) {
        if dy != 0 {
            self.scroll_y = (self.scroll_y + dy).clamp(0, self.max_scroll_y);
        }
        if dx != 0 {
            self.scroll_x = (self.scroll_x + dx).clamp(0, self.max_scroll_x);
        }
    }

    pub fn ensure_row_visible(&mut self, idx: usize, scale: f32) {
        if self.view_h <= 0 {
            return;
        }
        let row_h = px(36, scale);
        let row_top = (idx as i32) * row_h;
        let row_bot = row_top + row_h;
        if row_top < self.scroll_y {
            self.scroll_y = row_top.clamp(0, self.max_scroll_y);
        } else if row_bot > self.scroll_y + self.view_h {
            self.scroll_y = (row_bot - self.view_h).clamp(0, self.max_scroll_y);
        }
    }

    pub fn selected_rows(&self) -> Vec<&RuleRow> {
        self.visible_row_cache
            .iter()
            .filter(|r| self.selected_ids.contains(&r.id))
            .collect()
    }

    fn matches_quick_and_search(&self, r: &RuleRow) -> bool {
        let qf_ok = match self.quick_filter {
            AdvQuickFilter::All => true,
            AdvQuickFilter::Allow => r.kind != "block",
            AdvQuickFilter::Deny => r.kind == "block",
            AdvQuickFilter::Tcp => r.protocol.to_ascii_uppercase().contains("TCP"),
            AdvQuickFilter::Udp => r.protocol.to_ascii_uppercase().contains("UDP"),
        };
        if !qf_ok {
            return false;
        }
        let q = self.search_query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return true;
        }
        r.name.to_ascii_lowercase().contains(&q)
            || r.group.to_ascii_lowercase().contains(&q)
            || r.local_port.to_ascii_lowercase().contains(&q)
            || r.remote_port.to_ascii_lowercase().contains(&q)
            || r.protocol.to_ascii_lowercase().contains(&q)
            || r.program.to_ascii_lowercase().contains(&q)
            || r.remote_address.to_ascii_lowercase().contains(&q)
            || r.action.to_ascii_lowercase().contains(&q)
    }

    pub fn visible_rows_for(&self, state: &FirewallState, settings: &Settings) -> Vec<RuleRow> {
        let dir = match self.node {
            AdvNode::Inbound => "in",
            AdvNode::Outbound => "out",
            AdvNode::MonitorFw => {
                let mut all = rows_for_direction(state, "in");
                all.extend(rows_for_direction(state, "out"));
                all.retain(|r| {
                    r.enabled == "Yes" && r.status == "active" && self.matches_quick_and_search(r)
                });
                return sorted_rule_rows(all, self.sort_col, self.sort_asc);
            }
            _ => return Vec::new(),
        };
        let f = &settings.filters;
        let filtered: Vec<RuleRow> = rows_for_direction(state, dir)
            .into_iter()
            .filter(|r| {
                if !f.profile.is_empty() {
                    let want = if f.profile == "private" {
                        "Private"
                    } else {
                        "Public"
                    };
                    if r.profile != "All" && r.profile != want {
                        return false;
                    }
                }
                if f.state == "enabled" && r.enabled != "Yes" {
                    return false;
                }
                if f.state == "disabled" && r.enabled != "No" {
                    return false;
                }
                if !f.group.is_empty() && r.group != f.group {
                    return false;
                }
                self.matches_quick_and_search(r)
            })
            .collect();
        sorted_rule_rows(filtered, self.sort_col, self.sort_asc)
    }

    pub fn filter_suffix(&self, settings: &Settings) -> String {
        if !matches!(self.node, AdvNode::Inbound | AdvNode::Outbound) {
            return String::new();
        }
        let f = &settings.filters;
        let mut parts = Vec::new();
        if !f.profile.is_empty() {
            let word = if f.profile == "private" {
                "Private"
            } else {
                "Public"
            };
            parts.push(format!("Filtered by: {word} profile"));
        }
        if !f.state.is_empty() {
            let word = if f.state == "enabled" {
                "Enabled"
            } else {
                "Disabled"
            };
            parts.push(format!("Filtered by: {word}"));
        }
        if !f.group.is_empty() {
            parts.push(format!("Filtered by: {}", f.group));
        }
        if parts.is_empty() {
            String::new()
        } else {
            format!("    {}", parts.join("; "))
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        icons: &mut FirewallIcons,
        state: &FirewallState,
        settings: &Settings,
        gate: Option<&str>,
        busy_title: Option<&str>,
        scale: f32,
        pal: &Palette,
    ) {
        let w = surf.width() as i32;
        let h = surf.height() as i32;
        self.hits.clear();
        self.menubar_rects.clear();
        self.table_rect = UiRect::default();
        self.table_geom = TableGeom::default();
        self.vscroll = None;
        self.vscroll_track = UiRect::default();
        self.vscroll_thumb = None;
        self.hscroll = None;
        self.hscroll_track = UiRect::default();
        self.hscroll_thumb = None;
        surf.clear(pal.window);

        let line_t = px(1, scale).max(1);

        // 1. Sleek Top Menu Bar + Toolbar strip (tok.sidebar)
        let mb_h = px(26, scale);
        self.draw_menubar(surf, text, w, mb_h, scale, pal);

        let tb_h = px(32, scale);
        self.draw_toolbar(surf, icons, w, mb_h, tb_h, state, gate, scale, pal);

        let mut body_top = mb_h + tb_h;

        // 2. Busy bar (if polkit waiting)
        if let Some(bt) = busy_title {
            let bh = px(30, scale);
            let busy_clip = UiRect::new(0, body_top, w, bh);
            fill_rect_clipped(surf, busy_clip, busy_clip, pal.cp_busy_bg);
            fill_rect_clipped(
                surf,
                UiRect::new(0, body_top + bh - line_t, w, line_t),
                busy_clip,
                pal.cp_busy_line,
            );
            let ic_sz = px(16, scale);
            icons.blit_clipped(
                surf,
                px(12, scale),
                body_top + (bh - ic_sz) / 2,
                busy_clip,
                "shield_uac",
                ic_sz as u32,
                pal,
            );
            let msg = format!(
                "{bt}: waiting for your permission (administrator password prompt)\u{2026}"
            );
            draw_text_elided_cy_clipped(
                surf,
                text,
                px(36, scale),
                body_top,
                bh,
                (w - px(48, scale)).max(20),
                busy_clip,
                &msg,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.cp_text,
            );
            body_top += bh;
        }

        let body_h = (h - body_top).max(1);
        let full_body = UiRect::new(0, body_top, w, body_h);

        // 3-pane layout widths
        let split_w = px(2, scale).max(2);
        let left_w = if self.show_tree {
            px(self.tree_w_logical, scale).clamp(px(150, scale), w / 2)
        } else {
            0
        };
        let right_w = if self.show_actions {
            px(self.actions_w_logical, scale).clamp(px(160, scale), w / 3)
        } else {
            0
        };
        let mid_x = if self.show_tree { left_w + split_w } else { 0 };
        let mid_w = (w - mid_x - if self.show_actions { right_w + split_w } else { 0 })
            .max(px(180, scale));
        let right_x = mid_x + mid_w + split_w;

        // Refresh visible rows cache before rendering middle & actions panes
        self.visible_row_cache = self.visible_rows_for(state, settings);
        let valid_ids: HashSet<&str> = self.visible_row_cache.iter().map(|r| r.id.as_str()).collect();
        self.selected_ids.retain(|id| valid_ids.contains(id.as_str()));

        // Left Navigation Sidebar
        if self.show_tree {
            self.draw_tree(surf, text, icons, state, 0, body_top, left_w, body_h, scale, pal);
            fill_rect_clipped(
                surf,
                UiRect::new(left_w, body_top, split_w, body_h),
                full_body,
                pal.line,
            );
            self.push_hit(
                UiRect::new(left_w - px(2, scale), body_top, split_w + px(4, scale), body_h),
                full_body,
                AdvHit::Splitter(0),
                AdvCursor::ResizeEW,
            );
        }

        // Middle Pane
        self.middle_rect = UiRect::new(mid_x, body_top, mid_w, body_h);
        self.draw_middle(
            surf, text, icons, state, settings, gate, mid_x, body_top, mid_w, body_h, scale, pal,
        );

        // Right Actions Pane
        if self.show_actions && right_x < w {
            fill_rect_clipped(
                surf,
                UiRect::new(mid_x + mid_w, body_top, split_w, body_h),
                full_body,
                pal.line,
            );
            self.push_hit(
                UiRect::new(mid_x + mid_w - px(2, scale), body_top, split_w + px(4, scale), body_h),
                full_body,
                AdvHit::Splitter(1),
                AdvCursor::ResizeEW,
            );
            self.draw_actions_pane(
                surf, text, icons, state, gate, right_x, body_top, w - right_x, body_h, scale, pal,
            );
        }
    }

    fn draw_menubar<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        w: i32,
        mb_h: i32,
        scale: f32,
        pal: &Palette,
    ) {
        let mb_clip = UiRect::new(0, 0, w, mb_h);
        fill_rect_clipped(surf, mb_clip, mb_clip, pal.tok.sidebar);
        let labels = ["File", "Action", "View", "Help"];
        let pad_x = px(10, scale);
        let mut cx = px(6, scale);
        let pill_h = (mb_h - px(6, scale)).max(px(16, scale));
        let pill_y = (mb_h - pill_h) / 2;
        for (i, &lbl) in labels.iter().enumerate() {
            let tw = text.measure_width(lbl, 12.0, scale, FontRole::UiRegular);
            let rw = tw + pad_x * 2;
            let r = UiRect::new(cx, pill_y, rw, pill_h);
            let hov = r.intersect(mb_clip).contains(self.hover_x, self.hover_y);
            if hov {
                fill_rounded_rect_clipped(surf, r, pill_h / 2, mb_clip, pal.tok.hover);
            }
            draw_text_centered_y_clipped(
                surf, text, r.x + pad_x, r.y, r.h, r.intersect(mb_clip),
                lbl, 12.0, scale, FontRole::UiRegular,
                if hov { pal.tok.text } else { pal.tok.muted },
            );
            self.menubar_rects.push((r.x, 0, r.w, mb_h));
            self.push_hit(UiRect::new(r.x, 0, r.w, mb_h), mb_clip, AdvHit::Menu(i), AdvCursor::Pointer);
            cx += rw + px(2, scale);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_toolbar<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        icons: &mut FirewallIcons,
        w: i32,
        top: i32,
        tb_h: i32,
        _state: &FirewallState,
        _gate: Option<&str>,
        scale: f32,
        pal: &Palette,
    ) {
        let tb_clip = UiRect::new(0, top, w, tb_h);
        fill_rect_clipped(surf, tb_clip, tb_clip, pal.tok.sidebar);
        let line_t = px(1, scale).max(1);
        fill_rect_clipped(
            surf,
            UiRect::new(0, top + tb_h - line_t, w, line_t),
            tb_clip,
            pal.tok.border,
        );

        let ic_sz = px(15, scale);
        let btn_sz = px(24, scale);
        let btn_y = top + (tb_h - btn_sz) / 2;
        let mut cx = px(8, scale);
        let props_en = self.node == AdvNode::Root || self.selected_ids.len() == 1;

        let items: &[Option<(&str, &str, bool, bool)>] = &[
            Some(("tree", "tree", true, self.show_tree)),
            Some(("pane", "pane", true, self.show_actions)),
            None,
            Some(("properties", "properties", props_en, false)),
            Some(("refresh", "refresh", true, false)),
            Some(("export_list", "export", true, false)),
            None,
            Some(("help", "help", true, false)),
        ];

        for item in items {
            let Some((key, icon, en, checked)) = *item else {
                fill_rect_clipped(
                    surf,
                    UiRect::new(cx + px(4, scale), top + px(6, scale), line_t, tb_h - px(12, scale)),
                    tb_clip,
                    pal.tok.border,
                );
                cx += px(10, scale);
                continue;
            };
            let r = UiRect::new(cx, btn_y, btn_sz, btn_sz);
            let hov = en && r.intersect(tb_clip).contains(self.hover_x, self.hover_y);
            let rad = btn_sz / 2;
            if checked {
                fill_rounded_rect_clipped(surf, r, rad, tb_clip, pal.tok.accent_soft);
                stroke_rounded_rect_clipped(surf, r, rad, line_t, tb_clip, pal.tok.accent);
            } else if hov {
                fill_rounded_rect_clipped(surf, r, rad, tb_clip, pal.tok.hover);
                stroke_rounded_rect_clipped(surf, r, rad, line_t, tb_clip, pal.tok.border_strong);
            }
            icons.blit_clipped(
                surf,
                r.x + (btn_sz - ic_sz) / 2,
                r.y + (btn_sz - ic_sz) / 2,
                tb_clip,
                icon,
                ic_sz as u32,
                pal,
            );
            if en {
                self.push_hit(r, tb_clip, AdvHit::Toolbar(key.into()), AdvCursor::Pointer);
            }
            cx += btn_sz + px(4, scale);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_tree<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        icons: &mut FirewallIcons,
        state: &FirewallState,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        scale: f32,
        pal: &Palette,
    ) {
        let tree_clip = UiRect::new(x, y, w, h);
        fill_rect_clipped(surf, tree_clip, tree_clip, pal.tok.sidebar);

        let pad_x = px(10, scale);
        let item_w = (w - pad_x * 2).max(40);
        let row_h = px(34, scale);
        let gap_y = px(4, scale);
        let ic_sz = px(16, scale);
        let bar_w = px(pal.tok.accent_bar_w, scale).max(3);
        let pill_r = ModernTokens::radius_px(pal.tok.r_tile, item_w, row_h, scale);

        let in_count = rows_for_direction(state, "in").len();
        let out_count = rows_for_direction(state, "out").len();

        let items: &[(AdvNode, &str, &str, Option<usize>)] = &[
            (
                AdvNode::Root,
                "Overview",
                if state.enabled { "shield_on" } else { "shield_amber" },
                None,
            ),
            (AdvNode::Inbound, "Inbound Rules", "inbound", Some(in_count)),
            (AdvNode::Outbound, "Outbound Rules", "outbound", Some(out_count)),
            (AdvNode::Monitoring, "Monitoring", "activity", None),
            (AdvNode::MonitorFw, "Active Rules", "wall", None),
        ];

        let footer_h = px(62, scale);
        let list_clip = UiRect::new(x, y, w, (h - footer_h).max(0)).intersect(tree_clip);

        let mut cy = y + px(12, scale);
        for &(node, label, icon, count_opt) in items {
            let r = UiRect::new(x + pad_x, cy, item_w, row_h);
            let row_clip = r.intersect(list_clip);
            if row_clip.is_empty() {
                cy += row_h + gap_y;
                continue;
            }
            let sel = self.node == node;
            let hov = row_clip.contains(self.hover_x, self.hover_y);
            if sel {
                fill_rounded_rect_clipped(surf, r, pill_r, list_clip, pal.tok.accent_soft);
                let bar_h = (row_h - px(14, scale)).max(px(12, scale));
                let bar_r = UiRect::new(
                    r.x + px(4, scale),
                    r.y + (row_h - bar_h) / 2,
                    bar_w,
                    bar_h,
                );
                fill_rounded_rect_clipped(surf, bar_r, bar_w / 2, list_clip, pal.tok.accent);
            } else if hov {
                fill_rounded_rect_clipped(surf, r, pill_r, list_clip, pal.tok.hover);
            }

            let ix = r.x + px(14, scale);
            icons.blit_clipped(
                surf,
                ix,
                cy + (row_h - ic_sz) / 2,
                row_clip,
                icon,
                ic_sz as u32,
                pal,
            );

            let badge_space = if let Some(cnt) = count_opt {
                let s = cnt.to_string();
                let bw = (text.measure_width(&s, 10.5, scale, FontRole::UiBold) + px(12, scale))
                    .max(px(24, scale));
                let bh = px(18, scale);
                let br = UiRect::new(
                    r.right() - px(8, scale) - bw,
                    cy + (row_h - bh) / 2,
                    bw,
                    bh,
                );
                draw_badge_pill_clipped(
                    surf,
                    text,
                    br,
                    list_clip,
                    &s,
                    pal.tok.card2,
                    Some(pal.tok.border),
                    pal.tok.muted,
                    10.5,
                    true,
                    scale,
                );
                bw + px(12, scale)
            } else {
                px(10, scale)
            };

            let tx = ix + ic_sz + px(9, scale);
            draw_text_elided_cy_clipped(
                surf,
                text,
                tx,
                cy,
                row_h,
                (r.right() - tx - badge_space).max(0),
                row_clip,
                label,
                12.5,
                scale,
                if sel { FontRole::UiBold } else { FontRole::UiRegular },
                if sel || hov { pal.tok.text } else { pal.tok.muted },
            );
            self.push_hit(r, list_clip, AdvHit::TreeNode(node), AdvCursor::Pointer);
            cy += row_h + gap_y;
        }

        // Bottom live Firewall Active / Off status badge
        let line_t = px(1, scale).max(1);
        let foot_y = (y + h - footer_h).max(cy + px(8, scale));
        fill_rect_clipped(
            surf,
            UiRect::new(x + pad_x, foot_y, item_w, line_t),
            tree_clip,
            pal.tok.border,
        );
        let badge_h = px(36, scale);
        let badge_r = UiRect::new(x + pad_x, foot_y + px(12, scale), item_w, badge_h);
        let st_col = if state.enabled {
            pal.tok.success
        } else {
            pal.tok.warning
        };
        let st_bg = mix_rgb(pal.tok.card2, st_col, if pal.is_light { 0.12 } else { 0.16 });
        let st_border = mix_rgb(pal.tok.border, st_col, 0.50);
        let br_rad = ModernTokens::radius_px(pal.tok.r_pill, badge_r.w, badge_r.h, scale);
        fill_rounded_rect_clipped(surf, badge_r, br_rad, tree_clip, st_bg);
        stroke_rounded_rect_clipped(surf, badge_r, br_rad, line_t, tree_clip, st_border);
        let dot_sz = px(9, scale).max(6);
        let dot_r = UiRect::new(
            badge_r.x + px(12, scale),
            badge_r.y + (badge_h - dot_sz) / 2,
            dot_sz,
            dot_sz,
        );
        fill_rounded_rect_clipped(surf, dot_r, dot_sz / 2, tree_clip, st_col);
        let st_txt = if state.enabled {
            "Firewall Active"
        } else {
            "Firewall Off"
        };
        draw_text_elided_cy_clipped(
            surf,
            text,
            dot_r.right() + px(8, scale),
            badge_r.y,
            badge_h,
            (badge_r.right() - dot_r.right() - px(16, scale)).max(16),
            tree_clip,
            st_txt,
            12.0,
            scale,
            FontRole::UiBold,
            pal.tok.text,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_middle<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        icons: &mut FirewallIcons,
        state: &FirewallState,
        settings: &Settings,
        gate: Option<&str>,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        scale: f32,
        pal: &Palette,
    ) {
        let line_t = px(1, scale).max(1);
        let head_h = px(32, scale);
        let head_clip = UiRect::new(x, y, w, head_h);
        fill_rect_clipped(surf, head_clip, head_clip, pal.tok.canvas);
        fill_rect_clipped(
            surf,
            UiRect::new(x, y + head_h - line_t, w, line_t),
            head_clip,
            pal.tok.border,
        );

        let title = match self.node {
            AdvNode::Root => ROOT_TEXT.to_string(),
            AdvNode::Inbound => format!("Inbound Rules{}", self.filter_suffix(settings)),
            AdvNode::Outbound => format!("Outbound Rules{}", self.filter_suffix(settings)),
            AdvNode::Monitoring => "Monitoring & Logs".to_string(),
            AdvNode::MonitorFw => "Active Firewall Rules".to_string(),
        };
        draw_text_elided_cy_clipped(
            surf,
            text,
            x + px(14, scale),
            y,
            head_h,
            (w - px(28, scale)).max(0),
            head_clip,
            &title,
            13.5,
            scale,
            FontRole::UiBold,
            pal.tok.text,
        );

        let body_y = y + head_h;
        let body_h = (h - head_h).max(1);
        if matches!(self.node, AdvNode::Root | AdvNode::Monitoring) {
            self.draw_overview(surf, text, icons, state, x, body_y, w, body_h, scale, pal);
        } else {
            self.draw_rules_pane(
                surf, text, icons, state, gate, x, body_y, w, body_h, scale, pal,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_overview<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        icons: &mut FirewallIcons,
        state: &FirewallState,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        scale: f32,
        pal: &Palette,
    ) {
        let pane_clip = UiRect::new(x, y, w, h);
        fill_rect_clipped(surf, pane_clip, pane_clip, pal.tok.canvas);
        let pad_x = px(18, scale);
        let pad_y = px(16, scale);
        let sb_w = px(14, scale);
        let inner_x = x + pad_x;
        let inner_w = (w - pad_x * 2 - sb_w).max(px(180, scale));
        let ov_clip = UiRect::new(x, y, (w - sb_w).max(1), h);
        let start_y = y + pad_y - self.scroll_y;
        let mut cy = start_y;

        // Hero status card
        let on = state.enabled;
        let st_col = if on { pal.tok.success } else { pal.tok.warning };
        let hero_h = px(74, scale);
        let hero_r = UiRect::new(inner_x, cy, inner_w, hero_h);
        if !hero_r.intersect(ov_clip).is_empty() {
            draw_card_clipped(surf, hero_r, ov_clip, scale, &pal.tok);
            let ic_box = px(42, scale);
            let ic_r = UiRect::new(
                inner_x + px(14, scale),
                cy + (hero_h - ic_box) / 2,
                ic_box,
                ic_box,
            );
            let ic_rad = ModernTokens::radius_px(pal.tok.r_input, ic_box, ic_box, scale);
            fill_rounded_rect_clipped(
                surf,
                ic_r,
                ic_rad,
                ov_clip,
                mix_rgb(pal.tok.card, st_col, if pal.is_light { 0.14 } else { 0.18 }),
            );
            let ic_sz = px(26, scale);
            icons.blit_clipped(
                surf,
                ic_r.x + (ic_box - ic_sz) / 2,
                ic_r.y + (ic_box - ic_sz) / 2,
                ov_clip,
                if on { "shield_on" } else { "shield_amber" },
                ic_sz as u32,
                pal,
            );
            let tx = ic_r.right() + px(14, scale);
            let props_lbl = "Firewall Properties";
            let props_w = button_width(text, props_lbl, false, scale);
            let props_h = px(30, scale);
            let props_r = UiRect::new(
                inner_x + inner_w - px(14, scale) - props_w,
                cy + (hero_h - props_h) / 2,
                props_w,
                props_h,
            );
            draw_button_clipped(
                surf,
                text,
                icons,
                props_r,
                ov_clip,
                props_lbl,
                None,
                true,
                props_r.intersect(ov_clip).contains(self.hover_x, self.hover_y),
                true,
                scale,
                pal,
            );
            self.push_hit(
                props_r,
                ov_clip,
                AdvHit::OverviewLink("fw_properties".into()),
                AdvCursor::Pointer,
            );

            let tw = (props_r.x - tx - px(12, scale)).max(60);
            let headline = if on {
                "Firewall Active"
            } else {
                "Firewall Off (Manual)"
            };
            draw_text_elided_cy_clipped(
                surf,
                text,
                tx,
                cy + px(14, scale),
                px(22, scale),
                tw,
                ov_clip,
                headline,
                15.0,
                scale,
                FontRole::UiBold,
                pal.tok.text,
            );
            let sub = format!(
                "Default: {} inbound  \u{00b7}  {} outbound  \u{00b7}  Logging: {}",
                state.defaults.incoming, state.defaults.outgoing, state.logging
            );
            draw_text_elided_cy_clipped(
                surf,
                text,
                tx,
                cy + px(38, scale),
                px(20, scale),
                tw,
                ov_clip,
                &sub,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.tok.muted,
            );
        }
        cy += hero_h + px(14, scale);

        // Profile cards (Private & Public)
        let ic_sz = px(16, scale);
        let box_head_h = px(30, scale);
        let item_row_h = px(24, scale);
        let line_t = px(1, scale).max(1);
        for &(prof, title) in &[("private", "Private Profile"), ("public", "Public Profile")] {
            let active_names: Vec<&str> = state
                .networks
                .iter()
                .filter(|n| {
                    let cat = state
                        .categories
                        .get(&n.name)
                        .map(String::as_str)
                        .unwrap_or(n.category.as_str());
                    cat == prof && n.state == "up"
                })
                .map(|n| n.name.as_str())
                .collect();
            let head_title = if active_names.is_empty() {
                title.to_string()
            } else {
                format!("{title} — Active")
            };
            let box_h = box_head_h + line_t + px(8, scale) + item_row_h * 4 + px(10, scale);
            let box_r = UiRect::new(inner_x, cy, inner_w, box_h);
            let box_clip = box_r.intersect(ov_clip);
            if !box_clip.is_empty() {
                draw_card_clipped(surf, box_r, ov_clip, scale, &pal.tok);
                draw_text_elided_cy_clipped(
                    surf,
                    text,
                    inner_x + px(14, scale),
                    cy + px(2, scale),
                    box_head_h,
                    (inner_w - px(28, scale)).max(0),
                    UiRect::new(inner_x, cy, inner_w, box_head_h).intersect(ov_clip),
                    &head_title,
                    13.0,
                    scale,
                    FontRole::UiBold,
                    pal.tok.text,
                );
                fill_rect_clipped(
                    surf,
                    UiRect::new(inner_x + px(12, scale), cy + box_head_h, (inner_w - px(24, scale)).max(0), line_t),
                    ov_clip,
                    pal.tok.border,
                );

                let in_txt = if state.block_all.get(prof) {
                    "All inbound connections are blocked, including allowed rules."
                } else if state.defaults.incoming != "accept" {
                    "Inbound connections not matching a rule are blocked."
                } else {
                    "Inbound connections not matching a rule are allowed."
                };
                let out_allow = state.defaults.outgoing == "accept";
                let out_txt = if out_allow {
                    "Outbound connections not matching a rule are allowed."
                } else {
                    "Outbound connections not matching a rule are blocked."
                };
                let net_txt = format!(
                    "Networks: {}",
                    if active_names.is_empty() {
                        "none connected".to_string()
                    } else {
                        active_names.join(", ")
                    }
                );
                let state_txt = format!(
                    "NFUA Firewall is {}.",
                    if state.enabled { "active" } else { "off" }
                );

                let rows = [
                    (if state.enabled { "shield_on" } else { "shield_amber" }, state_txt.as_str()),
                    ("block", in_txt),
                    (if out_allow { "allow" } else { "block" }, out_txt),
                    ("lan", net_txt.as_str()),
                ];
                let mut ry = cy + box_head_h + line_t + px(8, scale);
                for (ic, txt) in rows {
                    let row_clip = UiRect::new(inner_x + line_t, ry, inner_w - 2 * line_t, item_row_h)
                        .intersect(ov_clip);
                    icons.blit_clipped(
                        surf,
                        inner_x + px(14, scale),
                        ry + (item_row_h - ic_sz) / 2,
                        row_clip,
                        ic,
                        ic_sz as u32,
                        pal,
                    );
                    draw_text_elided_cy_clipped(
                        surf,
                        text,
                        inner_x + px(14, scale) + ic_sz + px(10, scale),
                        ry,
                        item_row_h,
                        (inner_w - px(36, scale) - ic_sz).max(0),
                        row_clip,
                        txt,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.tok.text,
                    );
                    ry += item_row_h;
                }
            }
            cy += box_h + px(12, scale);
        }

        // Bottom Quick Jump Pills
        let btn_h = px(30, scale);
        let mut bx = inner_x;
        let gap = px(8, scale);
        if self.node == AdvNode::Root {
            for &(key, lbl, ic) in &[
                ("in", "Inbound Rules", "inbound"),
                ("out", "Outbound Rules", "outbound"),
                ("monitoring", "Monitoring", "activity"),
            ] {
                let bw = button_width(text, lbl, true, scale);
                let r = UiRect::new(bx, cy, bw, btn_h);
                let hov = r.intersect(ov_clip).contains(self.hover_x, self.hover_y);
                draw_button_clipped(surf, text, icons, r, ov_clip, lbl, Some(ic), true, hov, false, scale, pal);
                self.push_hit(r, ov_clip, AdvHit::OverviewLink(key.into()), AdvCursor::Pointer);
                bx += bw + gap;
            }
            cy += btn_h + px(12, scale);
        } else {
            let n_active = state
                .rules
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .filter(|r| r.enabled && r.status == "active")
                .count();
            let info_s = format!(
                "Active rules: {n_active} (+ {} built-in Core Networking rules)  \u{00b7}  IPv6: {}  \u{00b7}  Kernel logs: [UFW BLOCK] via Event Viewer or journalctl -k.",
                state.builtin.len(),
                if state.ipv6 { "On" } else { "Off" }
            );
            let ih = draw_wrapped_clipped(
                surf, text, inner_x, cy, inner_w, ov_clip, &info_s, 12.0, scale,
                FontRole::UiRegular, pal.tok.muted, false,
            );
            cy += ih + px(12, scale);
            let lbl = "Inspect Raw Ruleset (ufw status verbose)";
            let bw = button_width(text, lbl, true, scale);
            let r = UiRect::new(inner_x, cy, bw, btn_h);
            let hov = r.intersect(ov_clip).contains(self.hover_x, self.hover_y);
            draw_button_clipped(
                surf, text, icons, r, ov_clip, lbl, Some("properties"), true, hov, true, scale, pal,
            );
            self.push_hit(r, ov_clip, AdvHit::OverviewLink("ruleset".into()), AdvCursor::Pointer);
            cy += btn_h + px(12, scale);
        }

        let content_h = (cy - start_y) + pad_y * 2;
        self.content_h = content_h;
        self.view_h = h;
        self.max_scroll_y = (content_h - h).max(0);
        self.max_scroll_x = 0;
        if self.scroll_y > self.max_scroll_y {
            self.scroll_y = self.max_scroll_y;
        }
        if self.max_scroll_y > 0 {
            let sb_r = UiRect::new(x + w - sb_w, y, sb_w, h);
            self.vscroll_track = sb_r;
            let min_thumb = (sb_r.w * 2).max(24).min(sb_r.h);
            let min_hit_w = (14.0 * scale).round() as i32;
            self.vscroll = VScrollbar::compute(
                sb_r.x, sb_r.y, sb_r.w, sb_r.h,
                h, content_h, self.scroll_y, min_thumb, min_hit_w,
            );
            let hov = self.vscroll.is_some_and(|s| s.hit_track(self.hover_x, self.hover_y))
                || matches!(self.drag, Some(AdvDrag::VScroll { .. }));
            self.vscroll_thumb = draw_vscrollbar_clipped(
                surf, sb_r, pane_clip, content_h, h, self.scroll_y, hov, pal,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_rules_pane<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        icons: &mut FirewallIcons,
        state: &FirewallState,
        gate: Option<&str>,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        scale: f32,
        pal: &Palette,
    ) {
        let line_t = px(1, scale).max(1);
        let bar_h = px(48, scale);
        let bar_clip = UiRect::new(x, y, w, bar_h);
        fill_rect_clipped(surf, bar_clip, bar_clip, pal.tok.canvas);
        fill_rect_clipped(
            surf,
            UiRect::new(x, y + bar_h - line_t, w, line_t),
            bar_clip,
            pal.tok.border,
        );

        let pad_x = px(12, scale);
        let ctl_h = px(30, scale);
        let ctl_y = y + (bar_h - ctl_h) / 2;

        // Right-aligned bright accent "+ New Rule" full-pill button (on Inbound/Outbound)
        let is_monitor = self.node == AdvNode::MonitorFw;
        let can_edit = gate.is_none();
        let rules_ok = state.rules.is_some();
        let right_edge = if !is_monitor {
            let new_lbl = "+ New Rule";
            let nw = button_width(text, new_lbl, false, scale);
            let nr = UiRect::new(x + w - pad_x - nw, ctl_y, nw, ctl_h);
            let en = can_edit && rules_ok;
            let hov = en && nr.intersect(bar_clip).contains(self.hover_x, self.hover_y);
            draw_button_clipped(
                surf, text, icons, nr, bar_clip, new_lbl, None, en, hov, true, scale, pal,
            );
            if en {
                self.push_hit(nr, bar_clip, AdvHit::Toolbar("new".into()), AdvCursor::Pointer);
            }
            nr.x - px(10, scale)
        } else {
            x + w - pad_x
        };

        // Left: Rounded 10 lpx Live Search Box
        let search_w = ((right_edge - x - pad_x) * 40 / 100).clamp(px(140, scale), px(260, scale));
        let search_r = UiRect::new(x + pad_x, ctl_y, search_w, ctl_h);
        let clear_r = draw_search_box_clipped(
            surf,
            text,
            icons,
            search_r,
            bar_clip,
            &self.search_query,
            "Filter by app, port, protocol...",
            self.search_focused,
            self.hover_x,
            self.hover_y,
            scale,
            pal,
        );
        self.push_hit(search_r, bar_clip, AdvHit::SearchBox, AdvCursor::Text);
        if let Some(cr) = clear_r {
            self.push_hit(cr, bar_clip, AdvHit::SearchClear, AdvCursor::Pointer);
        }

        // Middle: Filter Pills (All | Allow | Deny | TCP | UDP)
        let mut fx = search_r.right() + px(10, scale);
        let chip_h = px(26, scale);
        let chip_y = y + (bar_h - chip_h) / 2;
        let chips = [
            (AdvQuickFilter::All, "All"),
            (AdvQuickFilter::Allow, "Allow"),
            (AdvQuickFilter::Deny, "Deny"),
            (AdvQuickFilter::Tcp, "TCP"),
            (AdvQuickFilter::Udp, "UDP"),
        ];
        for (qf, qlbl) in chips {
            let cw = text.measure_width(qlbl, 11.5, scale, FontRole::UiBold) + px(18, scale);
            if fx + cw > right_edge {
                break;
            }
            let fr = UiRect::new(fx, chip_y, cw, chip_h);
            let active = self.quick_filter == qf;
            let fhov = fr.intersect(bar_clip).contains(self.hover_x, self.hover_y);
            let (bg, bcol, fg) = if active {
                (pal.tok.accent, Some(pal.tok.accent), pal.tok.accent_ink)
            } else if fhov {
                (pal.tok.hover, Some(pal.tok.border_strong), pal.tok.text)
            } else {
                (pal.tok.card2, Some(pal.tok.border), pal.tok.muted)
            };
            draw_badge_pill_clipped(surf, text, fr, bar_clip, qlbl, bg, bcol, fg, 11.5, active, scale);
            self.push_hit(fr, bar_clip, AdvHit::QuickFilter(qf), AdvCursor::Pointer);
            fx += cw + px(6, scale);
        }

        let table_y = y + bar_h;
        let table_h = (h - bar_h).max(1);
        self.draw_rules_table(
            surf, text, icons, state, gate, x, table_y, w, table_h, scale, pal,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_rules_table<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        icons: &mut FirewallIcons,
        state: &FirewallState,
        gate: Option<&str>,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        scale: f32,
        pal: &Palette,
    ) {
        let outer = UiRect::new(x, y, w, h);
        fill_rect_clipped(surf, outer, outer, pal.tok.card);
        let line_t = px(1, scale).max(1);
        let hdr_h = px(30, scale);
        let row_h = px(36, scale);
        let sb_size = px(15, scale);

        let is_monitor = self.node == AdvNode::MonitorFw;
        let can_edit = gate.is_none();
        let col_defs: Vec<(&str, i32)> = if is_monitor {
            MONITOR_COLUMNS
                .iter()
                .enumerate()
                .map(|(i, &(t, def_w))| {
                    let lw = self.monitor_col_widths.get(i).copied().unwrap_or(def_w);
                    (t, px(lw, scale))
                })
                .collect()
        } else {
            COLUMNS
                .iter()
                .enumerate()
                .map(|(i, &(_, t, def_w))| {
                    let lw = self.col_widths.get(i).copied().unwrap_or(def_w);
                    (t, px(lw, scale))
                })
                .collect()
        };
        let total_w: i32 = col_defs.iter().map(|(_, cw)| *cw).sum();
        let total_h = (self.visible_row_cache.len() as i32) * row_h;

        let avail_body_h = (h - hdr_h - line_t).max(0);
        let mut need_h = total_w > w;
        let need_v = total_h > (avail_body_h - if need_h { sb_size } else { 0 }).max(0);
        if need_v && !need_h {
            need_h = total_w > (w - sb_size).max(0);
        }
        let vscroll_w = if need_v { sb_size } else { 0 };
        let hscroll_h = if need_h { sb_size } else { 0 };

        let geom = TableGeom::compute(outer, hdr_h, 0, line_t, vscroll_w, hscroll_h);
        self.table_rect = geom.outer;
        self.table_geom = geom;
        self.content_w = total_w;
        self.view_w = geom.body.w;
        self.content_h = total_h;
        self.view_h = geom.body.h;

        self.max_scroll_x = (total_w - geom.body.w).max(0);
        self.max_scroll_y = (total_h - geom.body.h).max(0);
        if self.scroll_x > self.max_scroll_x {
            self.scroll_x = self.max_scroll_x;
        }
        if self.scroll_y > self.max_scroll_y {
            self.scroll_y = self.max_scroll_y;
        }

        // Column header strip
        let hdr_clip = UiRect::new(geom.body.x, geom.header.y, geom.body.w, geom.header.h);
        fill_rect_clipped(surf, geom.header, geom.header, pal.tok.card2);
        fill_rect_clipped(
            surf,
            UiRect::new(geom.inner.x, geom.header_sep_y, geom.inner.w, line_t),
            outer,
            pal.tok.border,
        );

        let pad_cell = px(8, scale);
        let mut cx = geom.body.x - self.scroll_x;
        for (i, &(label, cw)) in col_defs.iter().enumerate() {
            let cell_x0 = cx.max(geom.body.x);
            let cell_x1 = (cx + cw).min(geom.body.right());
            if cell_x1 > cell_x0 {
                let hr = UiRect::new(cell_x0, geom.header.y, cell_x1 - cell_x0, geom.header.h);
                if hr.contains(self.hover_x, self.hover_y) {
                    fill_rect_clipped(surf, hr, hdr_clip, pal.tok.hover);
                }
                let right_pad = if i == self.sort_col {
                    px(18, scale)
                } else {
                    pad_cell
                };
                let cell_text_clip = UiRect::new(
                    cell_x0,
                    geom.header.y,
                    (cell_x1 - cell_x0 - if i == self.sort_col { px(12, scale) } else { 0 }).max(0),
                    geom.header.h,
                )
                .intersect(hdr_clip);
                draw_text_elided_cy_clipped(
                    surf,
                    text,
                    cx + pad_cell,
                    geom.header.y,
                    geom.header.h,
                    (cw - pad_cell - right_pad).max(0),
                    cell_text_clip,
                    label,
                    11.5,
                    scale,
                    FontRole::UiBold,
                    pal.tok.muted,
                );
                if i == self.sort_col {
                    let tri_x = cx + cw - px(9, scale);
                    if tri_x >= cell_x0 + px(4, scale) && tri_x <= cell_x1 - px(4, scale) {
                        draw_sort_triangle_clipped(
                            surf,
                            tri_x,
                            geom.header.y + geom.header.h / 2,
                            hr,
                            self.sort_asc,
                            px(5, scale),
                            pal.tok.accent,
                        );
                    }
                }
                let sort_r = UiRect::new(
                    cell_x0,
                    geom.header.y,
                    (cell_x1 - cell_x0 - px(3, scale)).max(0),
                    geom.header.h,
                );
                self.push_hit(sort_r, hdr_clip, AdvHit::ColHeader(i), AdvCursor::Pointer);
            }
            let div_x = cx + cw - line_t;
            if div_x >= geom.body.x && div_x < geom.body.right() {
                fill_rect_clipped(
                    surf,
                    UiRect::new(div_x, geom.header.y, line_t, geom.header.h),
                    hdr_clip,
                    pal.header_line,
                );
                let div_hit = UiRect::new(
                    div_x - px(3, scale),
                    geom.header.y,
                    px(6, scale) + line_t,
                    geom.header.h,
                );
                self.push_hit(div_hit, hdr_clip, AdvHit::ColDivider(i), AdvCursor::ResizeEW);
            }
            cx += cw;
        }
        if need_v {
            fill_rect_clipped(
                surf,
                UiRect::new(geom.body.right(), geom.header.y, line_t, geom.header.h),
                geom.header,
                pal.header_line,
            );
        }

        // Data rows — EVERY pixel, pill badge, inline action, and hit strictly clipped to `body_clip`
        let body_clip = geom.body;
        let ic_sz = px(15, scale);
        let rows = self.visible_row_cache.clone();
        if state.rules.is_none() && rows.is_empty() {
            let note = format!(
                "({})",
                if state.note.is_empty() {
                    "rules not readable"
                } else {
                    state.note.as_str()
                }
            );
            draw_text_elided_cy_clipped(
                surf,
                text,
                geom.body.x + px(14, scale),
                geom.body.y + px(12, scale),
                row_h,
                (geom.body.w - px(28, scale)).max(0),
                body_clip,
                &note,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.tok.muted,
            );
        } else if rows.is_empty() {
            draw_text_elided_cy_clipped(
                surf,
                text,
                geom.body.x + px(14, scale),
                geom.body.y + px(12, scale),
                row_h,
                (geom.body.w - px(28, scale)).max(0),
                body_clip,
                "No firewall rules match the current filter.",
                12.0,
                scale,
                FontRole::UiRegular,
                pal.tok.muted,
            );
        } else {
            let action_col_idx = if is_monitor { 3 } else { 4 };
            let enabled_col_idx = if is_monitor { usize::MAX } else { 3 };
            let proto_col_idx = if is_monitor { 4 } else { 8 };
            let port_col_idx = if is_monitor { 5 } else { 9 };

            for (idx, r) in rows.iter().enumerate() {
                let ry = geom.body.y + (idx as i32) * row_h - self.scroll_y;
                if ry + row_h <= body_clip.y || ry >= body_clip.bottom() {
                    continue;
                }
                let row_r = UiRect::new(geom.body.x, ry, geom.body.w, row_h);
                let row_vis = row_r.intersect(body_clip);
                if row_vis.is_empty() {
                    continue;
                }
                let sel = self.selected_ids.contains(&r.id);
                let hov = row_vis.contains(self.hover_x, self.hover_y);
                let row_bg = if sel {
                    pal.tok.accent_soft
                } else if hov {
                    pal.tok.hover
                } else if idx % 2 == 1 {
                    mix_rgb(pal.tok.card, pal.tok.card2, 0.32)
                } else {
                    pal.tok.card
                };
                fill_rect_clipped(surf, row_r, body_clip, row_bg);
                if sel {
                    fill_rect_clipped(
                        surf,
                        UiRect::new(row_r.x, ry, px(3, scale).max(2), row_h),
                        body_clip,
                        pal.tok.accent,
                    );
                }
                fill_rect_clipped(
                    surf,
                    UiRect::new(row_r.x, ry + row_h - line_t, row_r.w, line_t),
                    body_clip,
                    mix_rgb(pal.tok.card, pal.tok.border, 0.40),
                );

                let enabled_str = match r.status.as_str() {
                    "missing" => "Yes (missing)".to_string(),
                    "stale" => "Yes (re-apply)".to_string(),
                    "waiting" => "Yes (no net)".to_string(),
                    _ => r.enabled.clone(),
                };
                let dir_str = if state
                    .rules
                    .as_deref()
                    .and_then(|rs| rs.iter().find(|x| x.id == r.id))
                    .map(|x| x.direction.as_str())
                    == Some("out")
                {
                    "Outbound"
                } else {
                    "Inbound"
                };

                let vals: Vec<&str> = if is_monitor {
                    vec![
                        &r.name,
                        dir_str,
                        &r.profile,
                        &r.action,
                        &r.protocol,
                        &r.local_port,
                        &r.remote_address,
                        &r.remote_port,
                        &r.program,
                        &r.interface,
                    ]
                } else {
                    vec![
                        &r.name,
                        &r.group,
                        &r.profile,
                        &enabled_str,
                        &r.action,
                        &r.program,
                        &r.local_address,
                        &r.remote_address,
                        &r.protocol,
                        &r.local_port,
                        &r.remote_port,
                        &r.interface,
                    ]
                };

                let mut rx = geom.body.x - self.scroll_x;
                for (ci, &(_, cw)) in col_defs.iter().enumerate() {
                    let cell_x0 = rx.max(geom.body.x);
                    let cell_x1 = (rx + cw).min(geom.body.right());
                    if cell_x1 > cell_x0 {
                        let cell_clip = UiRect::new(cell_x0, ry, cell_x1 - cell_x0, row_h)
                            .intersect(body_clip);
                        if ci == action_col_idx {
                            let (badge_txt, badge_col) = action_badge_style(&r.action, pal);
                            let bw = (text.measure_width(badge_txt, 10.5, scale, FontRole::UiBold)
                                + px(16, scale))
                            .min(cw - pad_cell * 2)
                            .max(px(40, scale));
                            let bh = px(22, scale);
                            let br = UiRect::new(rx + pad_cell, ry + (row_h - bh) / 2, bw, bh);
                            draw_badge_pill_clipped(
                                surf,
                                text,
                                br,
                                cell_clip,
                                badge_txt,
                                mix_rgb(pal.tok.card, badge_col, if pal.is_light { 0.14 } else { 0.22 }),
                                Some(mix_rgb(pal.tok.border, badge_col, 0.55)),
                                badge_col,
                                10.5,
                                true,
                                scale,
                            );
                        } else if ci == enabled_col_idx {
                            let is_en = r.enabled == "Yes";
                            let col = if is_en { pal.tok.success } else { pal.tok.muted };
                            let bw = (text.measure_width(&enabled_str, 10.5, scale, FontRole::UiBold)
                                + px(14, scale))
                            .min(cw - pad_cell * 2)
                            .max(px(34, scale));
                            let bh = px(20, scale);
                            let br = UiRect::new(rx + pad_cell, ry + (row_h - bh) / 2, bw, bh);
                            draw_badge_pill_clipped(
                                surf,
                                text,
                                br,
                                cell_clip,
                                &enabled_str,
                                mix_rgb(pal.tok.card, col, if pal.is_light { 0.12 } else { 0.18 }),
                                Some(mix_rgb(pal.tok.border, col, 0.45)),
                                col,
                                10.5,
                                is_en,
                                scale,
                            );
                        } else if ci == proto_col_idx || ci == port_col_idx {
                            let val_s = vals[ci];
                            if !val_s.is_empty() && val_s != "Any" {
                                let bw = (text.measure_width(val_s, 11.0, scale, FontRole::UiBold)
                                    + px(14, scale))
                                .min(cw - pad_cell * 2)
                                .max(px(34, scale));
                                let bh = px(22, scale);
                                let br = UiRect::new(rx + pad_cell, ry + (row_h - bh) / 2, bw, bh);
                                draw_badge_pill_clipped(
                                    surf,
                                    text,
                                    br,
                                    cell_clip,
                                    val_s,
                                    pal.tok.card2,
                                    Some(pal.tok.border),
                                    pal.tok.text,
                                    11.0,
                                    true,
                                    scale,
                                );
                            } else {
                                draw_text_elided_cy_clipped(
                                    surf,
                                    text,
                                    rx + pad_cell,
                                    ry,
                                    row_h,
                                    (cw - pad_cell * 2).max(0),
                                    cell_clip,
                                    val_s,
                                    11.5,
                                    scale,
                                    FontRole::UiRegular,
                                    pal.tok.muted,
                                );
                            }
                        } else {
                            let tx_off = if ci == 0 {
                                let icon_active = if is_monitor {
                                    state.enabled
                                } else {
                                    r.enabled == "Yes"
                                };
                                let icon_name = match (r.kind.as_str(), icon_active) {
                                    ("block", true) => "block",
                                    ("block", false) => "block_off",
                                    (_, true) => "allow",
                                    (_, false) => "allow_off",
                                };
                                icons.blit_clipped(
                                    surf,
                                    rx + px(8, scale),
                                    ry + (row_h - ic_sz) / 2,
                                    cell_clip,
                                    icon_name,
                                    ic_sz as u32,
                                    pal,
                                );
                                px(8, scale) + ic_sz + px(8, scale)
                            } else {
                                pad_cell
                            };
                            let col_text_budget = (cw - tx_off - pad_cell).max(0);
                            let role = if ci == 0 {
                                FontRole::UiBold
                            } else {
                                FontRole::UiRegular
                            };
                            let fg = if ci == 0 || sel {
                                pal.tok.text
                            } else {
                                pal.tok.muted
                            };
                            draw_text_elided_cy_clipped(
                                surf,
                                text,
                                rx + tx_off,
                                ry,
                                row_h,
                                col_text_budget,
                                cell_clip,
                                vals[ci],
                                12.0,
                                scale,
                                role,
                                fg,
                            );
                        }
                    }
                    rx += cw;
                }

                // Register full row hit FIRST, then overlay sleek inline Enable/Disable + Delete pills
                self.push_hit(row_r, body_clip, AdvHit::RuleRow(r.id.clone(), idx), AdvCursor::Arrow);

                if !is_monitor && !r.readonly && can_edit && (hov || sel) && geom.body.w > px(260, scale) {
                    let is_en = r.enabled == "Yes";
                    let tog_lbl = if is_en { "Disable" } else { "Enable" };
                    let del_lbl = "Delete";
                    let pill_h = px(24, scale);
                    let py_pill = ry + (row_h - pill_h) / 2;
                    let del_w = text.measure_width(del_lbl, 11.0, scale, FontRole::UiBold) + px(18, scale);
                    let tog_w = text.measure_width(tog_lbl, 11.0, scale, FontRole::UiBold) + px(18, scale);
                    let gap_p = px(6, scale);
                    let total_overlay_w = tog_w + gap_p + del_w + px(18, scale);
                    let overlay_x = geom.body.right() - total_overlay_w;
                    let overlay_r = UiRect::new(overlay_x, ry + line_t, total_overlay_w, row_h - 2 * line_t);
                    fill_rect_clipped(surf, overlay_r, body_clip, row_bg);

                    let del_r = UiRect::new(geom.body.right() - px(8, scale) - del_w, py_pill, del_w, pill_h);
                    let tog_r = UiRect::new(del_r.x - gap_p - tog_w, py_pill, tog_w, pill_h);
                    let tog_hov = tog_r.intersect(body_clip).contains(self.hover_x, self.hover_y);
                    let del_hov = del_r.intersect(body_clip).contains(self.hover_x, self.hover_y);

                    draw_badge_pill_clipped(
                        surf,
                        text,
                        tog_r,
                        body_clip,
                        tog_lbl,
                        if tog_hov { pal.tok.accent } else { pal.tok.card2 },
                        Some(if tog_hov { pal.tok.accent } else { pal.tok.border_strong }),
                        if tog_hov { pal.tok.accent_ink } else { pal.tok.text },
                        11.0,
                        true,
                        scale,
                    );
                    draw_badge_pill_clipped(
                        surf,
                        text,
                        del_r,
                        body_clip,
                        del_lbl,
                        if del_hov {
                            pal.tok.danger
                        } else {
                            mix_rgb(pal.tok.card, pal.tok.danger, if pal.is_light { 0.14 } else { 0.24 })
                        },
                        Some(mix_rgb(pal.tok.border, pal.tok.danger, 0.65)),
                        if del_hov {
                            (255, 255, 255)
                        } else if pal.is_light {
                            pal.tok.danger
                        } else {
                            (255, 180, 180)
                        },
                        11.0,
                        true,
                        scale,
                    );
                    self.push_hit(
                        tog_r,
                        body_clip,
                        AdvHit::InlineToggle(r.id.clone(), !is_en),
                        AdvCursor::Pointer,
                    );
                    self.push_hit(
                        del_r,
                        body_clip,
                        AdvHit::InlineDelete(r.id.clone()),
                        AdvCursor::Pointer,
                    );
                }
            }
        }

        // Vertical & Horizontal scrollbars (exact non-AA track/thumb colors!)
        let min_hit = (14.0 * scale).round() as i32;
        if need_v {
            self.vscroll_track = geom.vscroll;
            let min_thumb = (geom.vscroll.w * 2).max(24).min(geom.vscroll.h);
            self.vscroll = VScrollbar::compute(
                geom.vscroll.x, geom.vscroll.y, geom.vscroll.w, geom.vscroll.h,
                geom.body.h, total_h, self.scroll_y, min_thumb, min_hit,
            );
            let hov = self.vscroll.is_some_and(|s| s.hit_track(self.hover_x, self.hover_y))
                || matches!(self.drag, Some(AdvDrag::VScroll { .. }));
            self.vscroll_thumb = draw_vscrollbar_clipped(
                surf, geom.vscroll, outer, total_h, geom.body.h, self.scroll_y, hov, pal,
            );
        }
        if need_h {
            self.hscroll_track = geom.hscroll;
            let min_thumb = (geom.hscroll.h * 2).max(24).min(geom.hscroll.w);
            self.hscroll = HScrollbar::compute(
                geom.hscroll.x, geom.hscroll.y, geom.hscroll.w, geom.hscroll.h,
                geom.body.w, total_w, self.scroll_x, min_thumb, min_hit,
            );
            let hov = self.hscroll.is_some_and(|s| s.hit_track(self.hover_x, self.hover_y))
                || matches!(self.drag, Some(AdvDrag::HScroll { .. }));
            self.hscroll_thumb = draw_hscrollbar(
                surf, geom.hscroll, total_w, geom.body.w, self.scroll_x, hov, pal,
            );
        }
        if need_v && need_h {
            fill_rect_clipped(surf, geom.corner, outer, pal.scroll_track);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_actions_pane<S: PixelTarget>(
        &mut self,
        surf: &mut S,
        text: &mut TextEngine,
        icons: &mut FirewallIcons,
        state: &FirewallState,
        gate: Option<&str>,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        scale: f32,
        pal: &Palette,
    ) {
        let pane_clip = UiRect::new(x, y, w, h);
        fill_rect_clipped(surf, pane_clip, pane_clip, pal.tok.sidebar);
        let line_t = px(1, scale).max(1);
        let head_h = px(32, scale);
        let head_clip = UiRect::new(x, y, w, head_h);
        fill_rect_clipped(surf, head_clip, head_clip, pal.tok.sidebar);
        fill_rect_clipped(
            surf,
            UiRect::new(x, y + head_h - line_t, w, line_t),
            head_clip,
            pal.tok.border,
        );
        draw_text_elided_cy_clipped(
            surf, text, x + px(12, scale), y, head_h, (w - px(20, scale)).max(0),
            head_clip, "Actions", 12.5, scale, FontRole::UiBold, pal.tok.text,
        );

        let rules_ok = state.rules.is_some();
        let can_edit = gate.is_none();
        let mut sections: Vec<(String, Vec<(&'static str, &'static str, &'static str, bool)>)> = Vec::new();
        match self.node {
            AdvNode::Root => {
                sections.push((
                    "Firewall".to_string(),
                    vec![
                        ("import_policy", "Import Policy...", "import", can_edit),
                        ("export_policy", "Export Policy...", "export", rules_ok),
                        ("restore", "Restore Default Policy", "restore", can_edit),
                        ("refresh", "Refresh", "refresh", true),
                        ("fw_properties", "Properties", "properties", true),
                        ("help", "Help", "help", true),
                    ],
                ));
            }
            AdvNode::Inbound | AdvNode::Outbound => {
                let title = if self.node == AdvNode::Inbound {
                    "Inbound Rules"
                } else {
                    "Outbound Rules"
                };
                sections.push((
                    title.to_string(),
                    vec![
                        ("new", "New Rule...", "new", can_edit && rules_ok),
                        ("filter_profile", "Filter by Profile", "filter", true),
                        ("filter_state", "Filter by State", "filter", true),
                        ("filter_group", "Filter by Group", "filter", true),
                        ("refresh", "Refresh", "refresh", true),
                        ("export_list", "Export List...", "export", true),
                        ("help", "Help", "help", true),
                    ],
                ));
            }
            AdvNode::Monitoring | AdvNode::MonitorFw => {
                let title = if self.node == AdvNode::Monitoring {
                    "Monitoring"
                } else {
                    "Active Rules"
                };
                sections.push((
                    title.to_string(),
                    vec![
                        ("refresh", "Refresh", "refresh", true),
                        ("ruleset", "Show Ruleset", "properties", rules_ok),
                        ("export_list", "Export List...", "export", self.node == AdvNode::MonitorFw),
                        ("help", "Help", "help", true),
                    ],
                ));
            }
        }

        let sel_rows: Vec<RuleRow> = self.selected_rows().into_iter().cloned().collect();
        if !sel_rows.is_empty()
            && matches!(self.node, AdvNode::Inbound | AdvNode::Outbound | AdvNode::MonitorFw)
        {
            let title = if sel_rows.len() == 1 {
                sel_rows[0].name.clone()
            } else {
                format!("{} rules", sel_rows.len())
            };
            let editable: Vec<&RuleRow> = sel_rows.iter().filter(|r| !r.readonly).collect();
            let mut items = Vec::new();
            if matches!(self.node, AdvNode::Inbound | AdvNode::Outbound) {
                if editable.iter().any(|r| r.enabled == "Yes") {
                    items.push(("disable", "Disable Rule", "disable", can_edit));
                }
                if editable.iter().any(|r| r.enabled == "No") {
                    items.push(("enable", "Enable Rule", "enable", can_edit));
                }
                items.push(("delete", "Delete", "delete", can_edit && !editable.is_empty()));
            }
            items.push(("properties", "Properties", "properties", sel_rows.len() == 1));
            items.push(("help", "Help", "help", true));
            sections.push((title, items));
        }

        let body_clip = UiRect::new(x, y + head_h, w, (h - head_h).max(0));
        let pad_x = px(8, scale);
        let sec_h = px(28, scale);
        let item_h = px(28, scale);
        let ic_sz = px(15, scale);
        let mut cy = y + head_h + px(8, scale);

        for (title, items) in sections {
            if cy >= body_clip.bottom() {
                break;
            }
            let sr = UiRect::new(x + pad_x, cy, (w - pad_x * 2).max(0), sec_h);
            let sr_clip = sr.intersect(body_clip);
            let collapsed = self.collapsed_sections.contains(&title);
            let shov = sr_clip.contains(self.hover_x, self.hover_y);
            let srad = ModernTokens::radius_px(pal.tok.r_input, sr.w, sr.h, scale);
            fill_rounded_rect_clipped(
                surf,
                sr,
                srad,
                body_clip,
                if shov { pal.tok.hover } else { pal.tok.card2 },
            );
            stroke_rounded_rect_clipped(surf, sr, srad, line_t, body_clip, pal.tok.border);
            draw_triangle_clipped(
                surf,
                sr.x + px(11, scale),
                sr.y + sec_h / 2,
                sr_clip,
                !collapsed,
                px(5, scale),
                pal.tok.muted,
            );
            draw_text_elided_cy_clipped(
                surf,
                text,
                sr.x + px(22, scale),
                sr.y,
                sec_h,
                (sr.w - px(28, scale)).max(0),
                sr_clip,
                &title,
                11.5,
                scale,
                FontRole::UiBold,
                pal.tok.text,
            );
            self.push_hit(sr, body_clip, AdvHit::ActionSection(title.clone()), AdvCursor::Pointer);
            cy += sec_h + px(4, scale);

            if collapsed {
                continue;
            }
            for (key, label, icon, en) in items {
                if cy >= body_clip.bottom() {
                    break;
                }
                let ir = UiRect::new(x + pad_x, cy, (w - pad_x * 2).max(0), item_h);
                let ir_clip = ir.intersect(body_clip);
                let hov = en && ir_clip.contains(self.hover_x, self.hover_y);
                if hov {
                    let rad = item_h / 2;
                    fill_rounded_rect_clipped(surf, ir, rad, body_clip, pal.tok.hover);
                }
                icons.blit_clipped(
                    surf,
                    ir.x + px(10, scale),
                    ir.y + (item_h - ic_sz) / 2,
                    ir_clip,
                    icon,
                    ic_sz as u32,
                    pal,
                );
                draw_text_elided_cy_clipped(
                    surf,
                    text,
                    ir.x + px(10, scale) + ic_sz + px(8, scale),
                    ir.y,
                    item_h,
                    (ir.w - ic_sz - px(24, scale)).max(0),
                    ir_clip,
                    label,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    if !en {
                        pal.disabled_text
                    } else if hov {
                        pal.tok.text
                    } else {
                        pal.tok.muted
                    },
                );
                if en {
                    self.push_hit(ir, body_clip, AdvHit::ActionItem(key.into(), ir_clip), AdvCursor::Pointer);
                }
                cy += item_h + px(2, scale);
            }
            cy += px(8, scale);
        }
    }
}

/// Map a rule's display action string (`Allow`, `Block`, `Block (reject)`, `Allow (rate-limited)`)
/// to a crisp pill label and semantic color.
fn action_badge_style(action: &str, pal: &Palette) -> (&'static str, Rgb) {
    let low = action.to_ascii_lowercase();
    if low.contains("rate") || low.contains("limit") {
        ("LIMIT", pal.tok.warning)
    } else if low.contains("reject") {
        ("REJECT", pal.tok.danger)
    } else if low.contains("block") || low.contains("deny") {
        ("DENY", pal.tok.danger)
    } else {
        ("ALLOW", pal.tok.success)
    }
}
