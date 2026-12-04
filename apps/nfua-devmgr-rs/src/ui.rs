//! Main Device Manager UI state, tree builder, layout, and zero-flicker
//! MIT-SHM renderer matching `nfua-devmgr/app.py` and `look.py` 1:1 at 100%-200% HiDPI.

use std::collections::HashSet;

use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

use crate::devctl;
use crate::drivers::{self, CheckResult, DriversState, FirmwareState};
use crate::hw::{self, Device, Scan};
use crate::icons::{Badge, IconCache};
use crate::theme::Palette;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    Type,
    Connection,
    Resources,
    Drivers,
}

impl ViewMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Type => "type",
            Self::Connection => "connection",
            Self::Resources => "resources",
            Self::Drivers => "drivers",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s {
            "type" => Some(Self::Type),
            "connection" => Some(Self::Connection),
            "resources" => Some(Self::Resources),
            "drivers" => Some(Self::Drivers),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RowKey {
    Root,
    Cat(String),
    Res(String),
    Dev(String),
    ResDev(String, String, String),
}

#[derive(Debug, Clone)]
pub struct TreeRow {
    pub key: RowKey,
    pub depth: usize,
    pub label: String,
    pub icon_key: String,
    pub badge: Badge,
    pub ghost: bool,
    pub has_children: bool,
    pub expanded: bool,
    pub dev_id: Option<String>,
    pub tooltip: String,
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

#[derive(Debug, Clone)]
pub struct ToolButton {
    pub id: &'static str,
    pub enabled: bool,
    pub tip: String,
    pub rect: Rect,
}

#[derive(Debug, Clone, Default)]
pub struct LayoutHits {
    pub menubar_rects: [(i32, i32, i32, i32); 4],
    pub tool_buttons: Vec<ToolButton>,
    pub filter_box: Rect,
    pub filter_clear: Rect,
    pub tree_rect: Rect,
    pub row_h: i32,
    pub indent: i32,
    pub scroll_track: Rect,
    pub scroll_thumb: Rect,
    pub status_rect: Rect,
    pub visible_rows: usize,
}

pub const MENU_TITLES: [&str; 4] = ["File", "Action", "View", "Help"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriversHitAction {
    RefreshAll,
    RefreshFirmware,
    SelectChoice(String, String),
    SwitchDriver(String, String),
    RollbackDriver(String),
    UpdateFirmware(String),
}

pub struct AppUi {
    pub view: ViewMode,
    pub last_tree_view: ViewMode,
    pub show_hidden: bool,
    pub rows: Vec<TreeRow>,
    pub expanded: HashSet<RowKey>,
    pub selected: usize,
    pub scroll: usize,
    pub hover_menu: Option<usize>,
    pub active_menu: Option<usize>,
    pub hover_tool: Option<usize>,
    pub pressed_tool: Option<usize>,
    pub hover_row: Option<usize>,
    pub hover_scroll: bool,
    pub dragging_scroll: bool,
    pub drag_scroll_offset: i32,
    pub window_focused: bool,
    pub status_msg: String,
    pub filter_open: bool,
    pub filter_text: String,
    /// Devices that really match the filter (ancestor rows shown for context are not counted).
    pub filter_match_count: usize,
    pub hits: LayoutHits,
    pub initialized_expand: bool,
    pub drivers_state: Option<DriversState>,
    pub firmware_state: Option<FirmwareState>,
    pub drivers_check: Option<CheckResult>,
    pub drivers_selected_choice: Option<(String, String)>,
    pub drivers_scroll: i32,
    pub drivers_max_scroll: i32,
    pub drivers_hits: Vec<(DriversHitAction, Rect)>,
}

impl AppUi {
    pub fn new(view: ViewMode, show_hidden: bool) -> Self {
        let last_tree = if view == ViewMode::Drivers {
            ViewMode::Type
        } else {
            view
        };
        let mut expanded = HashSet::new();
        expanded.insert(RowKey::Root);
        Self {
            view,
            last_tree_view: last_tree,
            show_hidden,
            rows: Vec::new(),
            expanded,
            selected: 0,
            scroll: 0,
            hover_menu: None,
            active_menu: None,
            hover_tool: None,
            pressed_tool: None,
            hover_row: None,
            hover_scroll: false,
            dragging_scroll: false,
            drag_scroll_offset: 0,
            window_focused: true,
            status_msg: String::new(),
            filter_open: false,
            filter_text: String::new(),
            filter_match_count: 0,
            hits: LayoutHits::default(),
            initialized_expand: false,
            drivers_state: None,
            firmware_state: None,
            drivers_check: None,
            drivers_selected_choice: None,
            drivers_scroll: 0,
            drivers_max_scroll: 0,
            drivers_hits: Vec::new(),
        }
    }

    pub fn ensure_drivers_loaded(&mut self) {
        if self.drivers_state.is_none() {
            self.refresh_drivers();
        }
    }

    pub fn refresh_drivers(&mut self) {
        let st = drivers::collect_state();
        if self.drivers_selected_choice.is_none() {
            if let Some(d) = st.display_device().or_else(|| st.devices.first()) {
                let pick = d
                    .in_use
                    .clone()
                    .or_else(|| d.choices.first().map(|c| c.package.clone()));
                if let Some(pkg) = pick {
                    self.drivers_selected_choice = Some((d.id.clone(), pkg));
                }
            }
        }
        self.drivers_state = Some(st);
        self.firmware_state = Some(drivers::collect_firmware());
        self.drivers_check = Some(drivers::check_readiness());
    }

    pub fn selected_row(&self) -> Option<&TreeRow> {
        self.rows.get(self.selected)
    }

    pub fn selected_device_id(&self) -> Option<&str> {
        self.rows
            .get(self.selected)
            .and_then(|r| r.dev_id.as_deref())
    }

    pub fn selected_device<'a>(&self, scan: &'a Scan) -> Option<&'a Device> {
        self.selected_device_id().and_then(|id| scan.devices.get(id))
    }

    pub fn rebuild_rows(&mut self, scan: &Scan, keep_selection: bool) {
        let prev_key = if keep_selection {
            self.rows.get(self.selected).map(|r| r.key.clone())
        } else {
            None
        };
        self.rows.clear();

        let tree_view = if self.view == ViewMode::Drivers {
            self.last_tree_view
        } else {
            self.view
        };

        let filter_q = self.filter_text.trim().to_ascii_lowercase();
        let filtering = self.filter_open && !filter_q.is_empty();
        self.filter_match_count = 0;

        let matches_dev = |d: &Device| -> bool {
            if !filtering {
                return true;
            }
            d.name.to_ascii_lowercase().contains(&filter_q)
                || d.category_name().to_ascii_lowercase().contains(&filter_q)
                || d.driver.to_ascii_lowercase().contains(&filter_q)
                || d.manufacturer.to_ascii_lowercase().contains(&filter_q)
                || d.devpath
                    .as_deref()
                    .map(|p| p.to_ascii_lowercase().contains(&filter_q))
                    .unwrap_or(false)
                || d.hwids
                    .iter()
                    .any(|h| h.to_ascii_lowercase().contains(&filter_q))
        };

        if !self.initialized_expand {
            self.expanded.insert(RowKey::Root);
            if tree_view == ViewMode::Type {
                for (cat_key, devs) in scan.categories(self.show_hidden) {
                    if devs.iter().any(|d| d.problem.is_some()) {
                        self.expanded.insert(RowKey::Cat(cat_key));
                    }
                }
            } else if tree_view == ViewMode::Connection {
                self.expanded.insert(RowKey::Dev("computer".into()));
            }
            self.initialized_expand = true;
        }

        let root_open = filtering || self.expanded.contains(&RowKey::Root);
        self.rows.push(TreeRow {
            key: RowKey::Root,
            depth: 0,
            label: scan.host.clone(),
            icon_key: "computer".into(),
            badge: Badge::None,
            ghost: false,
            has_children: true,
            expanded: root_open,
            dev_id: None,
            tooltip: String::new(),
        });

        if root_open {
            match tree_view {
                ViewMode::Type | ViewMode::Drivers => {
                    for (cat_key, devs) in scan.categories(self.show_hidden) {
                        let filtered: Vec<&Device> =
                            devs.into_iter().filter(|d| matches_dev(d)).collect();
                        if filtered.is_empty() {
                            continue;
                        }
                        let rk = RowKey::Cat(cat_key.clone());
                        let is_open = filtering || self.expanded.contains(&rk);
                        self.rows.push(TreeRow {
                            key: rk,
                            depth: 1,
                            label: hw::category_name(&cat_key).to_string(),
                            icon_key: cat_key.clone(),
                            badge: Badge::None,
                            ghost: false,
                            has_children: true,
                            expanded: is_open,
                            dev_id: None,
                            tooltip: String::new(),
                        });
                        if filtering {
                            self.filter_match_count += filtered.len();
                        }
                        if is_open {
                            for d in filtered {
                                self.rows.push(device_row(d, 2, false, false));
                            }
                        }
                    }
                }
                ViewMode::Connection => {
                    if let Some(comp) = scan.devices.get("computer") {
                        self.push_conn_subtree(scan, comp, 1, filtering, &matches_dev);
                    }
                }
                ViewMode::Resources => {
                    for (kind, entries) in scan.resources_by_type(self.show_hidden) {
                        let filtered: Vec<(String, &Device)> = entries
                            .into_iter()
                            .filter(|(txt, d)| {
                                !filtering
                                    || matches_dev(d)
                                    || txt.to_ascii_lowercase().contains(&filter_q)
                            })
                            .collect();
                        if filtered.is_empty() {
                            continue;
                        }
                        if filtering {
                            self.filter_match_count += filtered.len();
                        }
                        let rk = RowKey::Res(kind.clone());
                        let is_open = filtering || self.expanded.contains(&rk);
                        self.rows.push(TreeRow {
                            key: rk,
                            depth: 1,
                            label: hw::resource_group_name(&kind).to_string(),
                            icon_key: "system".into(),
                            badge: Badge::None,
                            ghost: false,
                            has_children: true,
                            expanded: is_open,
                            dev_id: None,
                            tooltip: String::new(),
                        });
                        if is_open {
                            for (txt, d) in filtered {
                                let label = if kind == "IRQ" {
                                    format!("(PCI) {txt}  {}", d.name)
                                } else {
                                    format!("[{txt}]  {}", d.name)
                                };
                                self.rows.push(TreeRow {
                                    key: RowKey::ResDev(d.id.clone(), kind.clone(), txt),
                                    depth: 2,
                                    label,
                                    icon_key: d.icon_key().to_string(),
                                    badge: badge_of(d),
                                    ghost: false,
                                    has_children: false,
                                    expanded: false,
                                    dev_id: Some(d.id.clone()),
                                    tooltip: if d.problem.is_some() {
                                        d.status_text().to_string()
                                    } else {
                                        String::new()
                                    },
                                });
                            }
                        }
                    }
                }
            }
        }

        if let Some(pk) = prev_key {
            if let Some(idx) = self.rows.iter().position(|r| r.key == pk) {
                self.selected = idx;
            } else {
                self.selected = self.selected.min(self.rows.len().saturating_sub(1));
            }
        } else {
            self.selected = 0;
        }
        self.clamp_scroll();
    }

    fn push_conn_subtree<F>(
        &mut self,
        scan: &Scan,
        dev: &Device,
        depth: usize,
        filtering: bool,
        matches_dev: &F,
    ) where
        F: Fn(&Device) -> bool,
    {
        let kids = scan.children(&dev.id, self.show_hidden);
        if filtering && !subtree_matches(scan, dev, self.show_hidden, matches_dev) {
            return;
        }
        if filtering && matches_dev(dev) {
            self.filter_match_count += 1;
        }
        let has_kids = !kids.is_empty();
        let rk = RowKey::Dev(dev.id.clone());
        let is_open = has_kids && (filtering || self.expanded.contains(&rk));
        self.rows.push(device_row(dev, depth, has_kids, is_open));
        if is_open {
            for k in kids {
                self.push_conn_subtree(scan, k, depth + 1, filtering, matches_dev);
            }
        }
    }

    pub fn select_device(&mut self, scan: &Scan, dev_id: &str) -> bool {
        let Some(dev) = scan.devices.get(dev_id) else {
            return false;
        };
        if dev.hidden && !self.show_hidden {
            self.show_hidden = true;
        }
        self.expanded.insert(RowKey::Root);
        match self.view {
            ViewMode::Type | ViewMode::Drivers => {
                self.expanded.insert(RowKey::Cat(dev.category.clone()));
            }
            ViewMode::Connection => {
                let mut cur = scan.shown_parent(dev, self.show_hidden);
                let mut guard = 0;
                while let Some(pid) = cur {
                    self.expanded.insert(RowKey::Dev(pid.clone()));
                    if pid == "computer" || guard > 32 {
                        break;
                    }
                    cur = scan
                        .devices
                        .get(&pid)
                        .and_then(|d| scan.shown_parent(d, self.show_hidden));
                    guard += 1;
                }
            }
            ViewMode::Resources => {
                if let Some((rk, _)) = dev.resources.first() {
                    self.expanded.insert(RowKey::Res(rk.clone()));
                }
            }
        }
        self.rebuild_rows(scan, false);
        if let Some(idx) = self
            .rows
            .iter()
            .position(|r| r.dev_id.as_deref() == Some(dev_id))
        {
            self.selected = idx;
            self.ensure_selected_visible();
            return true;
        }
        false
    }

    pub fn toggle_expand_at(&mut self, scan: &Scan, idx: usize) {
        let Some(row) = self.rows.get(idx).cloned() else {
            return;
        };
        if !row.has_children {
            return;
        }
        if self.expanded.contains(&row.key) {
            self.expanded.remove(&row.key);
        } else {
            self.expanded.insert(row.key);
        }
        self.rebuild_rows(scan, true);
    }

    pub fn expand_at(&mut self, scan: &Scan, idx: usize, open: bool) {
        let Some(row) = self.rows.get(idx).cloned() else {
            return;
        };
        if !row.has_children {
            return;
        }
        if open {
            self.expanded.insert(row.key);
        } else {
            self.expanded.remove(&row.key);
        }
        self.rebuild_rows(scan, true);
    }

    pub fn expand_recursive(&mut self, scan: &Scan, idx: usize) {
        let Some(row) = self.rows.get(idx).cloned() else {
            return;
        };
        match row.key {
            RowKey::Root => {
                self.expanded.insert(RowKey::Root);
                for (k, _) in scan.categories(self.show_hidden) {
                    self.expanded.insert(RowKey::Cat(k));
                }
                for (k, _) in scan.resources_by_type(self.show_hidden) {
                    self.expanded.insert(RowKey::Res(k));
                }
                for id in scan.devices.keys() {
                    self.expanded.insert(RowKey::Dev(id.clone()));
                }
            }
            RowKey::Cat(k) => {
                self.expanded.insert(RowKey::Cat(k));
            }
            RowKey::Res(k) => {
                self.expanded.insert(RowKey::Res(k));
            }
            RowKey::Dev(id) => {
                let mut stack = vec![id];
                while let Some(cur) = stack.pop() {
                    self.expanded.insert(RowKey::Dev(cur.clone()));
                    for kid in scan.children(&cur, self.show_hidden) {
                        stack.push(kid.id.clone());
                    }
                }
            }
            RowKey::ResDev(_, _, _) => {}
        }
        self.rebuild_rows(scan, true);
    }

    pub fn ensure_selected_visible(&mut self) {
        let vis = self.hits.visible_rows.max(1);
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + vis {
            self.scroll = self.selected + 1 - vis;
        }
        self.clamp_scroll();
    }

    pub fn clamp_scroll(&mut self) {
        let vis = self.hits.visible_rows.max(1);
        let max_s = self.rows.len().saturating_sub(vis);
        if self.scroll > max_s {
            self.scroll = max_s;
        }
    }

    /// Recompute menubar / toolbar / row / scrollbar hover for a pointer position in window
    /// coordinates (`None` = pointer outside the window). Returns true when anything changed.
    pub fn update_hover(&mut self, pointer: Option<(i32, i32)>) -> bool {
        let (hm, ht, hr, hs) = match pointer {
            Some((x, y)) => (
                self.hits
                    .menubar_rects
                    .iter()
                    .position(|&(rx, ry, rw, rh)| x >= rx && x < rx + rw && y >= ry && y < ry + rh),
                self.hits
                    .tool_buttons
                    .iter()
                    .position(|b| b.enabled && b.rect.contains(x, y)),
                self.row_at(x, y),
                self.hits.scroll_thumb.w > 0 && self.hits.scroll_thumb.contains(x, y),
            ),
            None => (None, None, None, false),
        };
        let changed = hm != self.hover_menu
            || ht != self.hover_tool
            || hr != self.hover_row
            || hs != self.hover_scroll;
        self.hover_menu = hm;
        self.hover_tool = ht;
        self.hover_row = hr;
        self.hover_scroll = hs;
        changed
    }

    // -----------------------------------------------------------------------
    // Paint
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons: &mut IconCache,
        pal: &Palette,
        scale: f32,
        scan: &Scan,
        helper_installed: Option<bool>,
        working: Option<&str>,
    ) {
        let w = surf.width() as i32;
        let h = surf.height() as i32;
        let b1 = px(1, scale).max(1);
        let lpx = 12.0f32;

        surf.clear(pal.window);

        // 1. Menubar
        let mb_h = px(20, scale);
        let mut mx = px(2, scale);
        for (i, &title) in MENU_TITLES.iter().enumerate() {
            let tw = text.measure_width(title, lpx, scale, FontRole::UiRegular);
            let item_w = tw + px(14, scale);
            self.hits.menubar_rects[i] = (mx, 0, item_w, mb_h);
            if self.active_menu == Some(i) {
                surf.fill_rect(mx, 0, item_w, mb_h, pal.hover_list);
            } else if self.hover_menu == Some(i) {
                surf.fill_rect(mx, 0, item_w, mb_h, pal.hover);
            }
            surf.draw_text(
                text,
                mx + px(7, scale),
                px(14, scale),
                mx + item_w,
                title,
                lpx,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            mx += item_w;
        }

        // 2. Toolbar
        let tb_y = mb_h;
        let tb_h = px(24, scale);
        let ic_sz = px(16, scale);
        let btn_sz = px(20, scale);
        let btn_y = tb_y + (tb_h - btn_sz) / 2;
        surf.fill_rect(0, tb_y, w, tb_h, pal.window);
        surf.fill_rect(0, tb_y + tb_h - b1, w, b1, pal.line);

        let sel_dev = self.selected_device(scan);
        let (dis_on, dis_word, dis_tip, _) = devctl::action_info(
            &scan.src,
            sel_dev.and_then(|d| d.devpath.as_deref()),
            helper_installed,
            working,
        );
        let show_dev_btns = sel_dev.is_some() && self.view != ViewMode::Drivers;

        self.hits.tool_buttons.clear();
        let mut tx = px(3, scale);
        let sep_gap = px(5, scale);

        let mut push_btn = |surf: &mut ShmSurface,
                            icons: &mut IconCache,
                            tx: &mut i32,
                            id: &'static str,
                            icon: &'static str,
                            enabled: bool,
                            tip: String| {
            let idx = self.hits.tool_buttons.len();
            let r = Rect::new(*tx, btn_y, btn_sz, btn_sz);
            if enabled {
                if self.pressed_tool == Some(idx) {
                    surf.fill_rect(r.x, r.y, r.w, r.h, pal.pressed);
                    surf.stroke_rect(r.x, r.y, r.w, r.h, b1, pal.tb_hover_border);
                } else if self.hover_tool == Some(idx) {
                    surf.fill_rect(r.x, r.y, r.w, r.h, pal.button_hover);
                    surf.stroke_rect(r.x, r.y, r.w, r.h, b1, pal.tb_hover_border);
                }
            }
            let glyph = icons.tool(icon, ic_sz as u32, enabled, pal).clone();
            glyph.blit_to(surf, r.x + (r.w - ic_sz) / 2, r.y + (r.h - ic_sz) / 2);
            self.hits.tool_buttons.push(ToolButton {
                id,
                enabled,
                tip,
                rect: r,
            });
            *tx += btn_sz + px(1, scale);
        };
        let draw_sep = |surf: &mut ShmSurface, tx: &mut i32| {
            *tx += px(2, scale);
            surf.fill_rect(*tx, tb_y + px(3, scale), b1, tb_h - px(7, scale), pal.line);
            *tx += sep_gap;
        };

        push_btn(surf, icons, &mut tx, "back", "back", false, "Back".into());
        push_btn(surf, icons, &mut tx, "forward", "forward", false, "Forward".into());
        draw_sep(surf, &mut tx);
        push_btn(
            surf,
            icons,
            &mut tx,
            "properties",
            "properties",
            sel_dev.is_some() && self.view != ViewMode::Drivers,
            "Opens the properties dialog box for the current selection.".into(),
        );
        push_btn(surf, icons, &mut tx, "help", "help", true, "About Device Manager".into());
        draw_sep(surf, &mut tx);
        push_btn(
            surf,
            icons,
            &mut tx,
            "scan",
            "scan",
            true,
            "Scan for changed or new Plug and Play devices".into(),
        );
        if show_dev_btns {
            draw_sep(surf, &mut tx);
            push_btn(
                surf,
                icons,
                &mut tx,
                "update",
                "update",
                false,
                "No other driver or firmware is offered for this device.".into(),
            );
            push_btn(
                surf,
                icons,
                &mut tx,
                "disable",
                if dis_word == "Enable" { "enable" } else { "disable" },
                dis_on,
                dis_tip,
            );
            push_btn(
                surf,
                icons,
                &mut tx,
                "uninstall",
                "uninstall",
                false,
                devctl::READ_ONLY_TIP.into(),
            );
        }

        // 3. Optional Ctrl+F Search Filter bar
        let mut content_y = tb_y + tb_h;
        self.hits.filter_box = Rect::default();
        self.hits.filter_clear = Rect::default();
        if self.filter_open {
            let fh = px(26, scale);
            surf.fill_rect(0, content_y, w, fh, pal.window);
            surf.fill_rect(0, content_y + fh - b1, w, b1, pal.line);
            let lbl = "Filter:";
            let lw = text.measure_width(lbl, lpx, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                px(8, scale),
                content_y + px(17, scale),
                w,
                lbl,
                lpx,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            let fx = px(14, scale) + lw;
            let clear_w = px(20, scale);
            let count_txt = if self.filter_text.trim().is_empty() {
                String::new()
            } else {
                let n = self.filter_match_count;
                format!("{n} match{}", if n == 1 { "" } else { "es" })
            };
            let cw = if count_txt.is_empty() {
                0
            } else {
                text.measure_width(&count_txt, lpx, scale, FontRole::UiRegular) + px(12, scale)
            };
            let fw = (w - fx - cw - clear_w - px(12, scale)).max(px(100, scale));
            let fbox = Rect::new(fx, content_y + px(3, scale), fw, fh - px(6, scale));
            self.hits.filter_box = fbox;
            surf.fill_rect(fbox.x, fbox.y, fbox.w, fbox.h, pal.field);
            surf.stroke_rect(fbox.x, fbox.y, fbox.w, fbox.h, b1, pal.field_border_focus);
            let drawn = if self.filter_text.is_empty() {
                surf.draw_text(
                    text,
                    fbox.x + px(5, scale),
                    fbox.y + px(14, scale),
                    fbox.x + fbox.w - 4,
                    "Type device name, driver, or hardware ID...",
                    lpx,
                    scale,
                    FontRole::UiRegular,
                    pal.text_faint,
                );
                0
            } else {
                surf.draw_text(
                    text,
                    fbox.x + px(5, scale),
                    fbox.y + px(14, scale),
                    fbox.x + fbox.w - 4,
                    &self.filter_text,
                    lpx,
                    scale,
                    FontRole::UiRegular,
                    pal.field_text,
                )
            };
            surf.fill_rect(
                (fbox.x + px(5, scale) + drawn).min(fbox.x + fbox.w - px(4, scale)),
                fbox.y + px(3, scale),
                b1,
                fbox.h - px(6, scale),
                pal.field_text,
            );
            if !count_txt.is_empty() {
                surf.draw_text(
                    text,
                    fbox.x + fbox.w + px(8, scale),
                    content_y + px(17, scale),
                    w - clear_w - px(8, scale),
                    &count_txt,
                    lpx,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            }
            let cr = Rect::new(w - clear_w - px(6, scale), content_y + px(3, scale), clear_w, fh - px(6, scale));
            self.hits.filter_clear = cr;
            surf.draw_x_mark(cr.x, cr.y, cr.w, cr.h, px(6, scale), b1, pal.text_dim);
            content_y += fh;
        }

        // 4. Status bar
        let sb_h = px(22, scale);
        let sb_y = (h - sb_h).max(content_y);
        self.hits.status_rect = Rect::new(0, sb_y, w, h - sb_y);
        surf.fill_rect(0, sb_y, w, h - sb_y, pal.window);
        surf.fill_rect(0, sb_y, w, b1, pal.line);

        let status_text = if !self.status_msg.is_empty() {
            self.status_msg.as_str()
        } else if let Some(ti) = self.hover_tool {
            self.hits
                .tool_buttons
                .get(ti)
                .map(|b| b.tip.as_str())
                .unwrap_or("")
        } else if let Some(ri) = self.hover_row {
            self.rows
                .get(ri)
                .map(|r| r.tooltip.as_str())
                .unwrap_or("")
        } else {
            ""
        };
        if !status_text.is_empty() {
            surf.draw_text(
                text,
                px(6, scale),
                sb_y + px(15, scale),
                w - px(20, scale),
                status_text,
                lpx,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
        }
        // Subtle bottom-right resize grip dots (matching devmgr-dark.png)
        let dot = px(1, scale).max(1);
        let step = px(3, scale).max(2);
        for row in 0..3 {
            for col in 0..=row {
                let gx = w - px(4, scale) - col * step;
                let gy = h - px(4, scale) - (2 - row) * step;
                surf.fill_rect(gx, gy, dot, dot, pal.text_faint);
            }
        }

        // 5. Main area (Tree OR Drivers view)
        let area_h = (sb_y - content_y).max(1);
        self.hits.tree_rect = Rect::new(0, content_y, w, area_h);

        if self.view == ViewMode::Drivers {
            // The drivers page scrolls freely: keep the menubar, toolbar, filter bar and
            // status bar pixels intact and drop hit areas that scrolled under them.
            let saved = save_rows_outside(surf, content_y, sb_y);
            self.render_drivers_view(surf, text, pal, scale, scan, 0, content_y, w, area_h);
            restore_rows_outside(surf, &saved, content_y, sb_y);
            clip_hits_to_band(&mut self.drivers_hits, content_y, sb_y);
            return;
        }

        surf.fill_rect(0, content_y, w, area_h, pal.tree);

        let row_h = px(18, scale).max(16);
        let indent = px(19, scale);
        self.hits.row_h = row_h;
        self.hits.indent = indent;
        let vis = (area_h / row_h).max(1) as usize;
        self.hits.visible_rows = vis;
        self.clamp_scroll();

        let need_sb = self.rows.len() > vis;
        let sb_w = if need_sb { px(17, scale) } else { 0 };
        let content_w = (w - sb_w).max(1);

        let start = self.scroll;
        for (vi, row) in self.rows.iter().skip(start).take(vis + 1).enumerate() {
            let idx = start + vi;
            let ry = content_y + vi as i32 * row_h;
            if ry >= sb_y {
                break;
            }
            let draw_h = row_h.min(sb_y - ry);
            let is_sel = idx == self.selected;
            let is_hov = self.hover_row == Some(idx);

            let x_item = (row.depth as i32 + 1) * indent;
            if is_sel {
                if self.window_focused {
                    if pal.light {
                        surf.fill_rect(0, ry, content_w, draw_h, pal.tree_sel);
                    } else {
                        // Exact match with devmgr-dark.png: branch gutter muted, item rect accent
                        if x_item > 0 {
                            surf.fill_rect(0, ry, x_item.min(content_w), draw_h, pal.selected);
                        }
                        if content_w > x_item {
                            surf.fill_rect(x_item, ry, content_w - x_item, draw_h, pal.tree_sel);
                        }
                    }
                } else {
                    surf.fill_rect(0, ry, content_w, draw_h, pal.selected_inactive);
                }
            } else if is_hov {
                surf.fill_rect(0, ry, content_w, draw_h, pal.hover_list);
            }

            // Branch chevron
            if row.has_children {
                let chev = icons.chevron(row.expanded, ic_sz as u32, pal).clone();
                let cx = row.depth as i32 * indent + (indent - ic_sz) / 2;
                let cy = ry + (row_h - ic_sz) / 2;
                chev.blit_to_clipped(surf, cx, cy, sb_y);
            }

            // Row icon
            let ic = icons
                .device(&row.icon_key, ic_sz as u32, row.badge, row.ghost, pal)
                .clone();
            let ix = x_item + px(2, scale);
            let iy = ry + (row_h - ic_sz) / 2;
            ic.blit_to_clipped(surf, ix, iy, sb_y);

            // Row label
            let fg = if is_sel && self.window_focused {
                pal.tree_sel_text
            } else if row.ghost {
                pal.text_dim
            } else {
                pal.tree_text
            };
            let tx_lbl = ix + ic_sz + px(4, scale);
            let baseline = ry + px(13, scale);
            if baseline <= sb_y {
                surf.draw_text(
                    text,
                    tx_lbl,
                    baseline,
                    content_w - px(4, scale),
                    &row.label,
                    lpx,
                    scale,
                    FontRole::UiRegular,
                    fg,
                );
            }
        }

        // Scrollbar
        if need_sb {
            let sx = w - sb_w;
            self.hits.scroll_track = Rect::new(sx, content_y, sb_w, area_h);
            surf.fill_rect(sx, content_y, sb_w, area_h, pal.scroll_track);
            let (thumb_off, handle_h) =
                scroll_thumb_geom(area_h, vis, self.rows.len(), self.scroll, px(24, scale));
            let ty = content_y + thumb_off;
            let thumb = Rect::new(sx + b1, ty, (sb_w - 2 * b1).max(2), handle_h);
            self.hits.scroll_thumb = thumb;
            let col = if self.dragging_scroll || self.hover_scroll {
                pal.scroll_handle_hover
            } else {
                pal.scroll_handle
            };
            surf.fill_rect(thumb.x, thumb.y, thumb.w, thumb.h, col);
        } else {
            self.hits.scroll_track = Rect::default();
            self.hits.scroll_thumb = Rect::default();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_drivers_view(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &Palette,
        scale: f32,
        scan: &Scan,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) {
        self.drivers_hits.clear();
        let m = px(14, scale);
        let b1 = px(1, scale).max(1);
        let lpx = 12.0f32;
        let sm_px = 11.0f32;
        surf.fill_rect(x, y, w, h, pal.window);

        let view_top = y;
        let view_bot = y + h;
        let mut cy = y + m - self.drivers_scroll;
        let bx = x + m;
        let bw = (w - 2 * m).max(px(240, scale));

        let draw_btn = |surf: &mut ShmSurface,
                        text: &mut TextEngine,
                        r: Rect,
                        label: &str,
                        enabled: bool,
                        primary: bool| {
            if r.y + r.h < view_top || r.y > view_bot {
                return;
            }
            let bg = if !enabled {
                pal.button
            } else if primary {
                pal.button_hover_dialog
            } else {
                pal.button
            };
            let border = if !enabled {
                pal.button_border_disabled
            } else if primary {
                pal.button_default_border
            } else {
                pal.button_border
            };
            surf.fill_rect(r.x, r.y, r.w, r.h, bg);
            surf.stroke_rect(r.x, r.y, r.w, r.h, b1, border);
            let tw = text.measure_width(label, sm_px, scale, FontRole::UiRegular);
            let tx = r.x + (r.w - tw) / 2;
            let ty = r.y + (r.h + px(8, scale)) / 2;
            surf.draw_text(
                text,
                tx.max(r.x + 4),
                ty,
                r.x + r.w - 4,
                label,
                sm_px,
                scale,
                FontRole::UiRegular,
                if enabled { pal.text } else { pal.disabled_text },
            );
        };

        // Header bar: Drivers & Firmware + Refresh + Check Firmware Updates
        let hdr_h = px(30, scale);
        if cy + hdr_h >= view_top && cy <= view_bot {
            surf.draw_text(
                text,
                bx,
                cy + px(18, scale),
                bx + bw - px(260, scale),
                "Drivers & Firmware",
                14.0,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            let fw_btn_w = px(152, scale);
            let ref_btn_w = px(82, scale);
            let btn_h = px(24, scale);
            let fw_r = Rect::new(bx + bw - fw_btn_w, cy + px(2, scale), fw_btn_w, btn_h);
            let ref_r = Rect::new(fw_r.x - px(8, scale) - ref_btn_w, cy + px(2, scale), ref_btn_w, btn_h);
            let gated = drivers::change_gate().is_some();
            draw_btn(surf, text, ref_r, "Refresh", true, false);
            draw_btn(surf, text, fw_r, "Check Firmware Updates", !gated, false);
            self.drivers_hits.push((DriversHitAction::RefreshAll, ref_r));
            if !gated {
                self.drivers_hits.push((DriversHitAction::RefreshFirmware, fw_r));
            }
        }
        cy += hdr_h + px(6, scale);

        // Gate / readiness banner
        let gate_msg = drivers::change_gate().or_else(|| {
            self.drivers_check
                .as_ref()
                .and_then(|c| c.hold.clone())
        });
        if let Some(ref banner) = gate_msg {
            let bh = px(26, scale);
            if cy + bh >= view_top && cy <= view_bot {
                surf.fill_rect(bx, cy, bw, bh, pal.dialog);
                surf.stroke_rect(bx, cy, bw, bh, b1, pal.border);
                surf.draw_text(
                    text,
                    bx + px(10, scale),
                    cy + px(17, scale),
                    bx + bw - px(10, scale),
                    banner,
                    sm_px,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            }
            cy += bh + px(10, scale);
        }

        let can_mutate = drivers::change_gate().is_none()
            && self
                .drivers_check
                .as_ref()
                .map(|c| c.hold.is_none())
                .unwrap_or(false);

        // Section 1: Distro Driver Manager (from ubuntu-drivers / dpkg-query / apt history)
        let st_opt = self.drivers_state.clone();
        if let Some(ref st) = st_opt {
            if !st.devices.is_empty() {
                for dev in &st.devices {
                    let row_h = px(22, scale);
                    let choices_h = (dev.choices.len() as i32 * row_h).max(row_h);
                    let col2 = bx + px(136, scale);
                    let val_w = (bx + bw - px(12, scale) - col2).max(px(80, scale));
                    let mut info_rows: Vec<(&str, String)> = vec![
                        ("Driver in use:", dev.in_use_label.clone()),
                        ("Variable refresh:", st.vrr.note.clone()),
                        ("Kernel builds:", st.dkms.note.clone()),
                    ];
                    if let Some(ref ld) = dev.loaded {
                        let kind = match ld.open {
                            Some(true) => "open kernel module",
                            Some(false) => "proprietary kernel module",
                            None => "loaded",
                        };
                        info_rows.insert(1, ("Loaded module:", format!("{} ({kind})", ld.version)));
                    }
                    if let Some(ref prev) = dev.previous {
                        info_rows.push((
                            "Previous driver:",
                            format!("{} ({})", prev.label, prev.date),
                        ));
                    }
                    // Long values (the variable-refresh note) wrap instead of running past the box.
                    let info_lines: Vec<(&str, Vec<String>)> = info_rows
                        .into_iter()
                        .map(|(k, v)| {
                            let mut lines = crate::props_dialog::wrap_lines(
                                text,
                                &v,
                                val_w,
                                sm_px,
                                scale,
                                FontRole::UiRegular,
                            );
                            if lines.is_empty() {
                                lines.push(String::new());
                            }
                            (k, lines)
                        })
                        .collect();
                    let meta_rows: usize = info_lines.iter().map(|(_, l)| l.len()).sum();
                    let box_h = px(32, scale)
                        + meta_rows as i32 * px(18, scale)
                        + choices_h
                        + px(46, scale);
                    if cy + box_h >= view_top && cy <= view_bot {
                        surf.fill_rect(bx, cy, bw, box_h, pal.dialog);
                        surf.stroke_rect(bx, cy, bw, box_h, b1, pal.border);
                        let title = if dev.model.is_empty() {
                            format!("Device: {}", dev.id)
                        } else if dev.display {
                            format!("Display adapter: {}", dev.model)
                        } else {
                            dev.model.clone()
                        };
                        surf.draw_text(
                            text,
                            bx + px(12, scale),
                            cy + px(19, scale),
                            bx + bw - px(12, scale),
                            &title,
                            lpx,
                            scale,
                            FontRole::UiBold,
                            pal.text,
                        );
                        let mut ry = cy + px(38, scale);
                        for (k, lines) in &info_lines {
                            surf.draw_text(text, bx + px(12, scale), ry, col2 - 4, k, sm_px, scale, FontRole::UiRegular, pal.text_dim);
                            for line in lines {
                                surf.draw_text(text, col2, ry, bx + bw - px(12, scale), line, sm_px, scale, FontRole::UiRegular, pal.text);
                                ry += px(18, scale);
                            }
                        }
                        ry += px(4, scale);
                        let sel_pkg = self
                            .drivers_selected_choice
                            .as_ref()
                            .filter(|(did, _)| did == &dev.id)
                            .map(|(_, p)| p.as_str())
                            .or(dev.in_use.as_deref());
                        for ch in &dev.choices {
                            let cr = Rect::new(bx + px(12, scale), ry - px(12, scale), bw - px(24, scale), row_h);
                            let is_sel = sel_pkg == Some(ch.package.as_str());
                            let rad = px(12, scale);
                            let rx = cr.x + px(2, scale);
                            let r_top = cr.y + (cr.h - rad) / 2;
                            surf.fill_rect(rx, r_top, rad, rad, pal.window);
                            surf.stroke_rect(
                                rx,
                                r_top,
                                rad,
                                rad,
                                b1,
                                if is_sel { pal.button_default_border } else { pal.border },
                            );
                            if is_sel {
                                let ins = px(3, scale);
                                surf.fill_rect(
                                    rx + ins,
                                    r_top + ins,
                                    rad - 2 * ins,
                                    rad - 2 * ins,
                                    pal.button_default_border,
                                );
                            }
                            let mut tags = Vec::new();
                            if ch.in_use {
                                tags.push("in use");
                            }
                            if ch.recommended {
                                tags.push("recommended");
                            }
                            if ch.installed && !ch.in_use {
                                tags.push("installed");
                            }
                            let lbl = if tags.is_empty() {
                                format!("{} — {}", ch.package, ch.label)
                            } else {
                                format!("{} — {} ({})", ch.package, ch.label, tags.join(", "))
                            };
                            surf.draw_text(
                                text,
                                rx + rad + px(8, scale),
                                ry,
                                bx + bw - px(14, scale),
                                &lbl,
                                sm_px,
                                scale,
                                if ch.in_use { FontRole::UiBold } else { FontRole::UiRegular },
                                pal.text,
                            );
                            self.drivers_hits.push((
                                DriversHitAction::SelectChoice(dev.id.clone(), ch.package.clone()),
                                cr,
                            ));
                            ry += row_h;
                        }

                        // Action buttons: Switch Driver... & Roll Back Driver...
                        let btn_y = cy + box_h - px(34, scale);
                        let btn_h = px(24, scale);
                        let sw_r = Rect::new(bx + px(12, scale), btn_y, px(124, scale), btn_h);
                        let rb_r = Rect::new(sw_r.x + sw_r.w + px(8, scale), btn_y, px(134, scale), btn_h);
                        let target_pkg = sel_pkg.map(str::to_string);
                        let can_switch = can_mutate
                            && target_pkg.is_some()
                            && target_pkg.as_deref() != dev.in_use.as_deref();
                        let can_rb = can_mutate
                            && dev
                                .previous
                                .as_ref()
                                .map(|p| p.offered)
                                .unwrap_or(false);
                        draw_btn(surf, text, sw_r, "Switch Driver...", can_switch, true);
                        draw_btn(surf, text, rb_r, "Roll Back Driver...", can_rb, false);
                        if let Some(pkg) = target_pkg {
                            if can_switch {
                                self.drivers_hits.push((
                                    DriversHitAction::SwitchDriver(dev.id.clone(), pkg),
                                    sw_r,
                                ));
                            }
                        }
                        if can_rb {
                            self.drivers_hits.push((
                                DriversHitAction::RollbackDriver(dev.id.clone()),
                                rb_r,
                            ));
                        }
                    }
                    cy += box_h + px(12, scale);
                }
            } else {
                // Fallback: show display adapters from sysfs scan
                let gpus: Vec<&Device> = scan
                    .visible(false)
                    .into_iter()
                    .filter(|d| d.category == "display")
                    .collect();
                for gpu in gpus {
                    let box_h = px(124, scale);
                    if cy + box_h >= view_top && cy <= view_bot {
                        surf.fill_rect(bx, cy, bw, box_h, pal.dialog);
                        surf.stroke_rect(bx, cy, bw, box_h, b1, pal.border);
                        let title = format!("Display adapter: {}", gpu.name);
                        surf.draw_text(text, bx + px(12, scale), cy + px(19, scale), bx + bw - px(12, scale), &title, lpx, scale, FontRole::UiBold, pal.text);
                        let di = hw::driver_info(scan, gpu);
                        let mut ry = cy + px(38, scale);
                        let col2 = bx + px(130, scale);
                        for (k, v) in [
                            ("Driver in use:", if gpu.driver.is_empty() { "(none)" } else { &gpu.driver }),
                            ("Kernel module:", if di.module.is_empty() { "built-in" } else { &di.module }),
                            ("Loaded version:", if di.version.is_empty() { "Unknown" } else { &di.version }),
                            ("Provider:", if di.provider.is_empty() { "Unknown" } else { &di.provider }),
                        ] {
                            surf.draw_text(text, bx + px(12, scale), ry, col2 - 4, k, sm_px, scale, FontRole::UiRegular, pal.text_dim);
                            surf.draw_text(text, col2, ry, bx + bw - px(12, scale), v, sm_px, scale, FontRole::UiRegular, pal.text);
                            ry += px(18, scale);
                        }
                    }
                    cy += box_h + px(12, scale);
                }
                for err in &st.errors {
                    if cy + px(20, scale) >= view_top && cy <= view_bot {
                        surf.draw_text(text, bx, cy + px(12, scale), bx + bw, err, sm_px, scale, FontRole::UiRegular, pal.text_dim);
                    }
                    cy += px(20, scale);
                }
            }
        }

        // Section 2: Firmware (`fwupd`)
        let fw_hdr_h = px(24, scale);
        if cy + fw_hdr_h >= view_top && cy <= view_bot {
            surf.draw_text(
                text,
                bx,
                cy + px(16, scale),
                bx + bw,
                "Firmware (fwupd)",
                13.0,
                scale,
                FontRole::UiBold,
                pal.text,
            );
        }
        cy += fw_hdr_h + px(4, scale);

        let fw_opt = self.firmware_state.clone();
        if let Some(ref fw) = fw_opt {
            if let Some(ref err) = fw.error {
                let bh = px(32, scale);
                if cy + bh >= view_top && cy <= view_bot {
                    surf.fill_rect(bx, cy, bw, bh, pal.dialog);
                    surf.stroke_rect(bx, cy, bw, bh, b1, pal.border);
                    surf.draw_text(text, bx + px(10, scale), cy + px(20, scale), bx + bw - px(10, scale), err, sm_px, scale, FontRole::UiRegular, pal.text_dim);
                }
                cy += bh + px(8, scale);
            } else if fw.devices.is_empty() {
                if cy + px(22, scale) >= view_top && cy <= view_bot {
                    surf.draw_text(text, bx, cy + px(14, scale), bx + bw, "No fwupd firmware devices reported.", sm_px, scale, FontRole::UiRegular, pal.text_dim);
                }
                cy += px(26, scale);
            } else {
                let fw_can_update = drivers::change_gate().is_none();
                for fd in &fw.devices {
                    let row_h = px(42, scale);
                    if cy + row_h >= view_top && cy <= view_bot {
                        surf.fill_rect(bx, cy, bw, row_h, pal.dialog);
                        surf.stroke_rect(bx, cy, bw, row_h, b1, pal.border);
                        let title = if fd.vendor.is_empty() {
                            fd.name.clone()
                        } else {
                            format!("{} ({})", fd.name, fd.vendor)
                        };
                        let right_pad = if fd.updates.is_empty() { px(12, scale) } else { px(142, scale) };
                        surf.draw_text(
                            text,
                            bx + px(10, scale),
                            cy + px(16, scale),
                            bx + bw - right_pad,
                            &title,
                            sm_px,
                            scale,
                            FontRole::UiBold,
                            pal.text,
                        );
                        let ver = if fd.version.is_empty() { "?" } else { &fd.version };
                        let mut sub = format!("Version: {ver}");
                        if let Some(u) = fd.updates.first() {
                            sub.push_str(&format!("  ->  Update available: {}", u.version));
                        } else if fd.updatable {
                            sub.push_str("  (up to date)");
                        }
                        if fd.risk.as_deref() == Some("boot-keys") {
                            sub.push_str("  [boot signature list]");
                        }
                        surf.draw_text(
                            text,
                            bx + px(10, scale),
                            cy + px(33, scale),
                            bx + bw - right_pad,
                            &sub,
                            sm_px,
                            scale,
                            FontRole::UiRegular,
                            pal.text_dim,
                        );
                        if !fd.updates.is_empty() {
                            let ub_w = px(124, scale);
                            let ub_h = px(24, scale);
                            let ub_r = Rect::new(bx + bw - ub_w - px(10, scale), cy + (row_h - ub_h) / 2, ub_w, ub_h);
                            draw_btn(surf, text, ub_r, "Update Firmware...", fw_can_update, true);
                            if fw_can_update {
                                self.drivers_hits.push((
                                    DriversHitAction::UpdateFirmware(fd.id.clone()),
                                    ub_r,
                                ));
                            }
                        }
                    }
                    cy += row_h + px(6, scale);
                }
            }
        }

        let total_content_h = (cy + self.drivers_scroll - y) + m;
        self.drivers_max_scroll = (total_content_h - h).max(0);
        if self.drivers_scroll > self.drivers_max_scroll {
            self.drivers_scroll = self.drivers_max_scroll;
        }
    }

    pub fn row_at(&self, x: i32, y: i32) -> Option<usize> {
        if self.view == ViewMode::Drivers || !self.hits.tree_rect.contains(x, y) {
            return None;
        }
        if self.hits.scroll_track.w > 0 && x >= self.hits.scroll_track.x {
            return None;
        }
        let rel = (y - self.hits.tree_rect.y) / self.hits.row_h.max(1);
        let idx = self.scroll + rel.max(0) as usize;
        if idx < self.rows.len() {
            Some(idx)
        } else {
            None
        }
    }

    pub fn is_on_chevron(&self, idx: usize, x: i32) -> bool {
        let Some(row) = self.rows.get(idx) else {
            return false;
        };
        if !row.has_children {
            return false;
        }
        let x0 = row.depth as i32 * self.hits.indent;
        let x1 = x0 + self.hits.indent;
        x >= x0 && x < x1
    }
}

fn badge_of(d: &Device) -> Badge {
    match &d.problem {
        Some((22, _)) => Badge::Disabled,
        Some(_) => Badge::Warning,
        None => Badge::None,
    }
}

fn device_row(d: &Device, depth: usize, has_children: bool, expanded: bool) -> TreeRow {
    TreeRow {
        key: RowKey::Dev(d.id.clone()),
        depth,
        label: d.name.clone(),
        icon_key: d.icon_key().to_string(),
        badge: badge_of(d),
        ghost: d.faded || d.hidden,
        has_children,
        expanded,
        dev_id: Some(d.id.clone()),
        tooltip: if d.problem.is_some() {
            d.status_text().to_string()
        } else {
            String::new()
        },
    }
}

/// Tree scrollbar thumb `(offset_from_track_top, height)`. Panic-free on very short windows:
/// the minimum thumb height is capped to the track (`area_h.max(1)`).
pub(crate) fn scroll_thumb_geom(area_h: i32, vis: usize, rows: usize, scroll: usize, min_h: i32) -> (i32, i32) {
    let raw = (area_h.max(0) as f64 * vis as f64 / rows.max(1) as f64).round() as i32;
    let handle_h = nfua_common_rs::scrollbar::clamp_len(raw, min_h, area_h);
    let max_s = rows.saturating_sub(vis).max(1) as f64;
    let off = ((area_h - handle_h).max(0) as f64 * (scroll.min(rows) as f64 / max_s).min(1.0)).round() as i32;
    (off, handle_h)
}

/// Copy of the pixel rows above `top` and from `bottom` down (BGRA, stride = width * 4).
pub(crate) fn save_rows_outside(surf: &ShmSurface, top: i32, bottom: i32) -> (Vec<u8>, Vec<u8>) {
    let stride = surf.width() as usize * 4;
    let h = surf.height() as usize;
    let top = (top.max(0) as usize).min(h);
    let bottom = (bottom.max(0) as usize).clamp(top, h);
    let px = surf.pixels();
    (px[..top * stride].to_vec(), px[bottom * stride..h * stride].to_vec())
}

/// Put back rows saved by [`save_rows_outside`] (same surface size, same band).
pub(crate) fn restore_rows_outside(surf: &mut ShmSurface, saved: &(Vec<u8>, Vec<u8>), top: i32, bottom: i32) {
    let stride = surf.width() as usize * 4;
    let h = surf.height() as usize;
    let top = (top.max(0) as usize).min(h);
    let bottom = (bottom.max(0) as usize).clamp(top, h);
    let px = surf.pixels_mut();
    if saved.0.len() == top * stride {
        px[..top * stride].copy_from_slice(&saved.0);
    }
    if saved.1.len() == (h - bottom) * stride {
        px[bottom * stride..h * stride].copy_from_slice(&saved.1);
    }
}

/// Clip every hit rect to the visible band `[top, bottom)`; rects fully outside are dropped.
pub(crate) fn clip_hits_to_band<T>(hits: &mut Vec<(T, Rect)>, top: i32, bottom: i32) {
    hits.retain_mut(|(_, r)| {
        let y0 = r.y.max(top);
        let y1 = (r.y + r.h).min(bottom);
        if y1 <= y0 {
            return false;
        }
        r.y = y0;
        r.h = y1 - y0;
        true
    });
}

fn subtree_matches<F>(scan: &Scan, dev: &Device, show_hidden: bool, matches_dev: &F) -> bool
where
    F: Fn(&Device) -> bool,
{
    if matches_dev(dev) {
        return true;
    }
    for kid in scan.children(&dev.id, show_hidden) {
        if subtree_matches(scan, kid, show_hidden, matches_dev) {
            return true;
        }
    }
    false
}

fn px(v: i32, scale: f32) -> i32 {
    ((v as f32) * scale).round() as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_short_window_scrollbar_never_panics() {
        // Normal window: proportional thumb, clamped to the 48 px (24 lpx @ 2x) minimum.
        let (off, h) = scroll_thumb_geom(800, 20, 100, 0, 48);
        assert_eq!((off, h), (0, 160));
        let (off_end, _) = scroll_thumb_geom(800, 20, 100, 80, 48);
        assert_eq!(off_end, 800 - 160);
        assert_eq!(scroll_thumb_geom(800, 2, 1000, 0, 48).1, 48);
        // Very short windows: min_h (48) > area_h used to panic in `clamp`.
        for area_h in [-5, 0, 1, 10, 47] {
            let (off, h) = scroll_thumb_geom(area_h, 1, 50, 25, 48);
            assert!(h >= 1 && h <= area_h.max(1), "area_h={area_h} h={h}");
            assert!(off >= 0, "area_h={area_h} off={off}");
        }
        // Degenerate row counts are harmless too.
        let _ = scroll_thumb_geom(10, 0, 0, 5, 48);
    }
}
