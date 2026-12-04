//! Pixel-perfect 1:1 `appwiz.cpl` ("Uninstall a program") UI state, layout,
//! hit-testing, and zero-flicker MIT-SHM renderer.

use crate::icons::ProgramIcons;
use crate::inventory::{fmt_date, fmt_num, fmt_size, EnvCtx, Inventory, Program};
use crate::theme::Palette;
use crate::uninstall;
use nfua_common_rs::scrollbar::clamp_len;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use std::collections::HashSet;
use std::time::{Duration, Instant};

/// Text colour on the accent-coloured selection of an edit field.
const SELECTED_TEXT: (u8, u8, u8) = (255, 255, 255);

pub const DEFAULT_W_LOGICAL: u32 = 1010;
pub const DEFAULT_H_LOGICAL: u32 = 640;
pub const MIN_W_LOGICAL: u32 = 680;
pub const MIN_H_LOGICAL: u32 = 420;

pub const PROG_COLUMNS: &[&str] = &["Name", "Publisher", "Installed On", "Size", "Version", "Source"];
pub const PROG_DEFAULT_WIDTHS: &[i32] = &[270, 170, 96, 84, 150, 84];

pub const UPD_COLUMNS: &[&str] = &["Name", "Version", "Previous version", "Installed On", "Installed by"];
pub const UPD_DEFAULT_WIDTHS: &[i32] = &[260, 170, 170, 96, 240];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewKind {
    Programs,
    Updates,
}

impl ViewKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Programs => "programs",
            Self::Updates => "updates",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceFilter {
    All,
    Deb,
    Flatpak,
    Snap,
    AppImageAndFolder,
    Steam,
    Shell,
}

impl SourceFilter {
    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All sources",
            Self::Deb => "APT packages",
            Self::Flatpak => "Flatpak",
            Self::Snap => "Snap",
            Self::AppImageAndFolder => "AppImage & Folders",
            Self::Steam => "Steam",
            Self::Shell => "NFUA OS",
        }
    }

    pub fn matches(self, kind: &str) -> bool {
        match self {
            Self::All => true,
            Self::Deb => kind == "deb",
            Self::Flatpak => kind == "flatpak",
            Self::Snap => kind == "snap",
            Self::AppImageAndFolder => kind == "appimage" || kind == "folder",
            Self::Steam => kind == "steam",
            Self::Shell => kind == "shell",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusArea {
    List,
    Search,
    Address,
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
    NavBack,
    NavForward,
    NavRecent,
    NavUp,
    AddressBar,
    AddressCrumb(String),
    AddressChevron(String),
    AddressRefresh,
    SearchBox,
    SearchClear,
    LeftLinkHome,
    LeftLinkUpdates,
    CmdOrganize,
    CmdUninstall,
    CmdRepair,
    CmdSourceClear,
    CmdView,
    HeaderCol(usize),
    HeaderResize(usize),
    Row(usize),
    ScrollThumb,
    ScrollTrack,
    DetailsLink,
}

#[derive(Debug, Clone, Default)]
pub struct Layout {
    pub nav_back: Rect,
    pub nav_forward: Rect,
    pub nav_recent: Rect,
    pub nav_up: Rect,
    pub address: Rect,
    pub address_refresh: Rect,
    pub address_crumbs: Vec<(Rect, String, bool)>,   // (rect, place, usable)
    pub address_chevrons: Vec<(Rect, String)>,       // (rect, place)
    pub search: Rect,
    pub search_btn: Rect,
    pub left_pane: Rect,
    pub link_home: Rect,
    pub link_updates: Rect,
    pub header_area: Rect,
    pub cmd_bar: Rect,
    pub cmd_organize: Rect,
    pub cmd_uninstall: Rect,
    pub cmd_repair: Rect,
    pub cmd_source_clear: Rect,
    pub cmd_view: Rect,
    pub table_header: Rect,
    pub table_body: Rect,
    pub col_rects: Vec<(usize, Rect)>,     // (logical col index, header rect)
    pub scroll_track: Rect,
    pub scroll_thumb: Rect,
    pub details: Rect,
    pub details_link: Rect,
    pub row_h: i32,
    pub visible_rows: usize,
}

pub struct History {
    pub items: Vec<ViewKind>,
    pub idx: usize,
}

impl History {
    pub fn new(first: ViewKind) -> Self {
        Self {
            items: vec![first],
            idx: 0,
        }
    }

    pub fn current(&self) -> ViewKind {
        self.items[self.idx]
    }

    pub fn visit(&mut self, v: ViewKind) {
        if v == self.current() {
            return;
        }
        self.items.truncate(self.idx + 1);
        self.items.push(v);
        self.idx = self.items.len() - 1;
    }

    pub fn can_back(&self) -> bool {
        self.idx > 0
    }

    pub fn can_forward(&self) -> bool {
        self.idx + 1 < self.items.len()
    }

    pub fn back(&mut self) -> ViewKind {
        if self.can_back() {
            self.idx -= 1;
        }
        self.current()
    }

    pub fn forward(&mut self) -> ViewKind {
        if self.can_forward() {
            self.idx += 1;
        }
        self.current()
    }

    pub fn jump(&mut self, index: usize) -> ViewKind {
        if index < self.items.len() {
            self.idx = index;
        }
        self.current()
    }
}

pub struct AppUi {
    pub view: ViewKind,
    pub history: History,
    pub focus: FocusArea,
    pub window_active: bool,
    pub can_leave_cp: bool,

    // Filters & settings
    pub show_tools: bool,
    pub show_system: bool,
    pub show_source_col: bool,
    pub max_also_removed: usize,
    pub source_filter: SourceFilter,
    pub search_text: String,
    /// Ctrl+A in the search box: the whole text is selected and the next key replaces it.
    pub search_all_selected: bool,
    pub address_text: String,
    /// The address bar enters edit mode with its whole path selected (typing replaces it).
    pub address_all_selected: bool,
    pub forced_keys: HashSet<String>,

    // Columns & sorting
    pub prog_widths_dp: Vec<i32>,
    pub upd_widths_dp: Vec<i32>,
    pub hidden_cols: HashSet<usize>, // indices into PROG_COLUMNS (1..=5)
    pub prog_sort_col: usize,
    pub prog_sort_asc: bool,
    pub upd_sort_col: usize,
    pub upd_sort_asc: bool,

    // Display list state
    pub filtered_prog_indices: Vec<usize>, // indices into inv.programs
    pub filtered_upd_indices: Vec<usize>,  // indices into inv.updates
    pub selected_key: Option<String>,
    pub selected_upd_idx: Option<usize>,
    pub scroll_px: i32,

    // Type-ahead search in list
    pub type_ahead: String,
    pub type_ahead_at: Option<Instant>,

    // Interactive hover / drag state
    pub hover: HitTarget,
    pub resizing_col: Option<(usize, i32, i32)>, // (col_idx, start_mouse_x, orig_width_dp)
    pub dragging_scroll: Option<(i32, i32)>,     // (start_mouse_y, start_scroll_px)

    // Status message override (e.g. during scan/simulation or error)
    pub status_override: Option<String>,
    pub warn_override: Option<String>,

    pub layout: Layout,
    pub dirty: bool,
}

impl AppUi {
    pub fn new(show_tools: bool, show_system: bool, max_also_removed: usize, show_source_col: bool) -> Self {
        let mut hidden_cols = HashSet::new();
        if !show_source_col {
            hidden_cols.insert(5); // Source column hidden by default for 1:1 5-col Python parity
        }
        Self {
            view: ViewKind::Programs,
            history: History::new(ViewKind::Programs),
            focus: FocusArea::List,
            window_active: true,
            can_leave_cp: true,
            show_tools,
            show_system,
            show_source_col,
            max_also_removed,
            source_filter: SourceFilter::All,
            search_text: String::new(),
            search_all_selected: false,
            address_text: String::new(),
            address_all_selected: false,
            forced_keys: HashSet::new(),
            prog_widths_dp: PROG_DEFAULT_WIDTHS.to_vec(),
            upd_widths_dp: UPD_DEFAULT_WIDTHS.to_vec(),
            hidden_cols,
            prog_sort_col: 0,
            prog_sort_asc: true,
            upd_sort_col: 3,
            upd_sort_asc: false,
            filtered_prog_indices: Vec::new(),
            filtered_upd_indices: Vec::new(),
            selected_key: None,
            selected_upd_idx: None,
            scroll_px: 0,
            type_ahead: String::new(),
            type_ahead_at: None,
            hover: HitTarget::None,
            resizing_col: None,
            dragging_scroll: None,
            status_override: None,
            warn_override: None,
            layout: Layout::default(),
            dirty: true,
        }
    }

    pub fn set_view(&mut self, view: ViewKind, record_history: bool, inv: &Inventory) {
        if record_history {
            self.history.visit(view);
        }
        if self.view != view {
            self.view = view;
            self.search_text.clear();
            self.search_all_selected = false;
            self.scroll_px = 0;
            self.focus = FocusArea::List;
            self.rebuild_filtered(inv);
        }
        self.dirty = true;
    }

    pub fn set_show_source_col(&mut self, on: bool) {
        self.show_source_col = on;
        if on {
            self.hidden_cols.remove(&5);
        } else {
            self.hidden_cols.insert(5);
        }
        self.dirty = true;
    }

    pub fn toggle_column(&mut self, col_idx: usize) {
        if col_idx == 0 || col_idx >= PROG_COLUMNS.len() {
            return;
        }
        if self.hidden_cols.contains(&col_idx) {
            self.hidden_cols.remove(&col_idx);
        } else {
            self.hidden_cols.insert(col_idx);
        }
        self.show_source_col = !self.hidden_cols.contains(&5);
        self.dirty = true;
    }

    pub fn visible_columns(&self) -> Vec<usize> {
        match self.view {
            ViewKind::Programs => (0..PROG_COLUMNS.len())
                .filter(|c| !self.hidden_cols.contains(c))
                .collect(),
            ViewKind::Updates => (0..UPD_COLUMNS.len()).collect(),
        }
    }

    pub fn rebuild_filtered(&mut self, inv: &Inventory) {
        let needle = self.search_text.trim().to_lowercase();

        // Programs view
        let mut progs: Vec<usize> = inv
            .programs
            .iter()
            .enumerate()
            .filter(|(_, p)| {
                let tier_ok = self.forced_keys.contains(&p.key)
                    || if p.system {
                        self.show_system
                    } else if p.tool {
                        self.show_tools || self.show_system
                    } else {
                        true
                    };
                if !tier_ok {
                    return false;
                }
                if !self.source_filter.matches(&p.kind) {
                    return false;
                }
                if needle.is_empty() {
                    return true;
                }
                p.name.to_lowercase().contains(&needle)
                    || p.publisher.to_lowercase().contains(&needle)
                    || p.packages.iter().any(|n| n.to_lowercase().contains(&needle))
                    || p.source_short().to_lowercase().contains(&needle)
            })
            .map(|(i, _)| i)
            .collect();

        let col = self.prog_sort_col;
        let asc = self.prog_sort_asc;
        progs.sort_by(|&ai, &bi| {
            let a = &inv.programs[ai];
            let b = &inv.programs[bi];
            let ord = match col {
                0 => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                1 => a
                    .publisher
                    .to_lowercase()
                    .cmp(&b.publisher.to_lowercase())
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
                2 => a
                    .installed
                    .unwrap_or(0)
                    .cmp(&b.installed.unwrap_or(0))
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
                3 => a
                    .shown_size()
                    .unwrap_or(0)
                    .cmp(&b.shown_size().unwrap_or(0))
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
                4 => natural_cmp(&a.version, &b.version)
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
                5 => a
                    .source_short()
                    .cmp(b.source_short())
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
                _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            };
            if asc { ord } else { ord.reverse() }
        });
        self.filtered_prog_indices = progs;

        // Clear selection if hidden
        if let Some(ref sk) = self.selected_key {
            let still_shown = self
                .filtered_prog_indices
                .iter()
                .any(|&i| inv.programs[i].key == *sk);
            if !still_shown {
                self.selected_key = None;
            }
        }

        // Updates view
        let mut upds: Vec<usize> = inv
            .updates
            .iter()
            .enumerate()
            .filter(|(_, u)| {
                if needle.is_empty() {
                    return true;
                }
                u.name.to_lowercase().contains(&needle)
                    || u.version.to_lowercase().contains(&needle)
                    || u.previous.to_lowercase().contains(&needle)
                    || u.installed_by.to_lowercase().contains(&needle)
            })
            .map(|(i, _)| i)
            .collect();

        let ucol = self.upd_sort_col;
        let uasc = self.upd_sort_asc;
        upds.sort_by(|&ai, &bi| {
            let a = &inv.updates[ai];
            let b = &inv.updates[bi];
            let ord = match ucol {
                0 => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                1 => natural_cmp(&a.version, &b.version),
                2 => natural_cmp(&a.previous, &b.previous),
                3 => a.when.unwrap_or(0).cmp(&b.when.unwrap_or(0)),
                4 => a.installed_by.to_lowercase().cmp(&b.installed_by.to_lowercase()),
                _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            };
            if uasc { ord } else { ord.reverse() }
        });
        self.filtered_upd_indices = upds;
        self.clamp_scroll();
        self.dirty = true;
    }

    pub fn selected_program<'a>(&self, inv: &'a Inventory) -> Option<&'a Program> {
        if self.view != ViewKind::Programs {
            return None;
        }
        let k = self.selected_key.as_deref()?;
        inv.get(k)
    }

    pub fn selected_row_index(&self, inv: &Inventory) -> Option<usize> {
        match self.view {
            ViewKind::Programs => {
                let k = self.selected_key.as_deref()?;
                self.filtered_prog_indices
                    .iter()
                    .position(|&i| inv.programs[i].key == k)
            }
            ViewKind::Updates => self.selected_upd_idx,
        }
    }

    /// Text shown in an empty list (None when rows are shown).
    pub fn empty_list_message(&self, inv: &Inventory) -> Option<&'static str> {
        if self.row_count() > 0 {
            return None;
        }
        let searching = !self.search_text.trim().is_empty();
        Some(match self.view {
            _ if searching => "No items match your search.",
            ViewKind::Programs if self.source_filter != SourceFilter::All => {
                "No programs from this source are installed."
            }
            ViewKind::Programs if inv.programs.is_empty() => "No programs are installed.",
            ViewKind::Programs => "No programs to show. Organize > Show system components lists more.",
            ViewKind::Updates => "No updates are recorded in the package history.",
        })
    }

    pub fn row_count(&self) -> usize {
        match self.view {
            ViewKind::Programs => self.filtered_prog_indices.len(),
            ViewKind::Updates => self.filtered_upd_indices.len(),
        }
    }

    pub fn max_scroll_px(&self) -> i32 {
        max_scroll_for(self.row_count(), self.layout.row_h, self.layout.table_body.h)
    }

    /// Keep the scroll offset in range and on a whole row, so the top row is never cut
    /// (a cut top row used to paint as an empty band while dragging the scrollbar).
    pub fn clamp_scroll(&mut self) {
        let rh = self.layout.row_h.max(1);
        let snapped = (self.scroll_px.max(0) + rh / 2) / rh * rh;
        self.scroll_px = snapped.clamp(0, self.max_scroll_px());
    }

    pub fn ensure_row_visible(&mut self, row_idx: usize) {
        let rh = self.layout.row_h.max(1);
        let top = row_idx as i32 * rh;
        let bot = top + rh;
        if top < self.scroll_px {
            self.scroll_px = top;
        } else if bot > self.scroll_px + self.layout.table_body.h {
            // Round up to a whole row so the row ends up fully visible.
            let need = (bot - self.layout.table_body.h).max(0);
            self.scroll_px = (need + rh - 1) / rh * rh;
        }
        self.clamp_scroll();
    }

    pub fn center_row(&mut self, row_idx: usize) {
        let rh = self.layout.row_h.max(1);
        let target = row_idx as i32 * rh - (self.layout.table_body.h - rh) / 2;
        self.scroll_px = target.max(0);
        self.clamp_scroll();
    }

    pub fn select_row(&mut self, row_idx: usize, inv: &Inventory) {
        match self.view {
            ViewKind::Programs => {
                if let Some(&pi) = self.filtered_prog_indices.get(row_idx) {
                    self.selected_key = Some(inv.programs[pi].key.clone());
                    self.ensure_row_visible(row_idx);
                    self.dirty = true;
                }
            }
            ViewKind::Updates => {
                if row_idx < self.filtered_upd_indices.len() {
                    self.selected_upd_idx = Some(row_idx);
                    self.ensure_row_visible(row_idx);
                    self.dirty = true;
                }
            }
        }
    }

    pub fn move_selection(&mut self, delta: i32, inv: &Inventory) {
        let count = self.row_count();
        if count == 0 {
            return;
        }
        let cur = self.selected_row_index(inv);
        let next = match cur {
            Some(i) => (i as i32 + delta).clamp(0, count as i32 - 1) as usize,
            None => {
                if delta >= 0 { 0 } else { count - 1 }
            }
        };
        self.select_row(next, inv);
    }

    pub fn select_program_by_query(&mut self, query: &str, inv: &Inventory) -> Result<String, String> {
        let Some(p) = inv.find(query) else {
            return Err(format!("no installed program matches {query:?}"));
        };
        let key = p.key.clone();
        let name = p.name.clone();
        self.set_view(ViewKind::Programs, true, inv);
        self.search_text.clear();
        self.source_filter = SourceFilter::All;
        self.forced_keys.insert(key.clone());
        self.rebuild_filtered(inv);
        self.selected_key = Some(key);
        if let Some(ri) = self.selected_row_index(inv) {
            self.ensure_row_visible(ri);
        }
        self.focus = FocusArea::List;
        self.dirty = true;
        Ok(name)
    }

    pub fn handle_type_ahead(&mut self, ch: char, inv: &Inventory) {
        if !ch.is_alphanumeric() && ch != ' ' && ch != '-' && ch != '_' {
            return;
        }
        let now = Instant::now();
        let fresh = self
            .type_ahead_at
            .map(|t| now.duration_since(t) < Duration::from_secs(1))
            .unwrap_or(false);
        if !fresh {
            self.type_ahead.clear();
        }
        self.type_ahead.extend(ch.to_lowercase());
        self.type_ahead_at = Some(now);

        let count = self.row_count();
        if count == 0 {
            return;
        }
        let cur = self.selected_row_index(inv).map(|i| i as i32).unwrap_or(-1);
        // Char-based (not byte-based): Cyrillic letters are two bytes in UTF-8.
        let first_len = self.type_ahead.chars().next().map_or(0, char::len_utf8);
        let single = self.type_ahead.len() == first_len;
        let all_same = !single
            && self
                .type_ahead
                .chars()
                .all(|c| self.type_ahead.starts_with(c));
        let needle = if all_same {
            &self.type_ahead[..first_len]
        } else {
            self.type_ahead.as_str()
        };
        let start = if single || all_same {
            (cur + 1) as usize % count
        } else {
            cur.max(0) as usize
        };

        for off in 0..count {
            let idx = (start + off) % count;
            let row_name = match self.view {
                ViewKind::Programs => inv.programs[self.filtered_prog_indices[idx]].name.to_lowercase(),
                ViewKind::Updates => inv.updates[self.filtered_upd_indices[idx]].name.to_lowercase(),
            };
            if row_name.starts_with(needle) {
                self.select_row(idx, inv);
                break;
            }
        }
    }

    /// Type one character into the search box (replacing a Ctrl+A selection).
    pub fn search_type(&mut self, ch: char, inv: &Inventory) {
        if self.search_all_selected {
            self.search_text.clear();
            self.search_all_selected = false;
        }
        self.search_text.push(ch);
        self.rebuild_filtered(inv);
    }

    /// Backspace in the search box: clears a Ctrl+A selection, Ctrl+Backspace drops a word.
    pub fn search_backspace(&mut self, word: bool, inv: &Inventory) {
        if self.search_all_selected {
            self.search_text.clear();
            self.search_all_selected = false;
        } else if word {
            pop_word(&mut self.search_text);
        } else {
            self.search_text.pop();
        }
        self.rebuild_filtered(inv);
    }

    /// Ctrl+A in the search box.
    pub fn search_select_all(&mut self) {
        self.search_all_selected = !self.search_text.is_empty();
        self.dirty = true;
    }

    /// Type one character into the address bar (replacing the selected path).
    pub fn address_type(&mut self, ch: char) {
        if self.address_all_selected {
            self.address_text.clear();
            self.address_all_selected = false;
        }
        self.address_text.push(ch);
        self.dirty = true;
    }

    /// Backspace in the address bar.
    pub fn address_backspace(&mut self, word: bool) {
        if self.address_all_selected {
            self.address_text.clear();
            self.address_all_selected = false;
        } else if word {
            pop_word(&mut self.address_text);
        } else {
            self.address_text.pop();
        }
        self.dirty = true;
    }

    /// Move keyboard focus, dropping any text selection of the field being left.
    pub fn set_focus(&mut self, f: FocusArea) {
        if f != FocusArea::Search {
            self.search_all_selected = false;
        }
        if f != FocusArea::Address {
            self.address_all_selected = false;
        }
        self.focus = f;
        self.dirty = true;
    }

    pub fn start_address_edit(&mut self) {
        self.focus = FocusArea::Address;
        self.search_all_selected = false;
        self.address_all_selected = true;
        self.address_text = match self.view {
            ViewKind::Programs => "Control Panel\\Programs\\Uninstall a program".to_string(),
            ViewKind::Updates => {
                "Control Panel\\Programs\\Uninstall a program\\Installed Updates".to_string()
            }
        };
        self.dirty = true;
    }

    pub fn resolve_address(&self, text: &str) -> Option<&'static str> {
        let raw = text.trim().trim_matches('"').to_lowercase();
        if raw.is_empty() {
            return None;
        }
        let norm = raw
            .replace(['\\', '/', '>', '▸', '›'], "\n");
        let last = norm.lines().map(str::trim).filter(|s| !s.is_empty()).last()?;
        match last {
            "installed updates" | "view installed updates" => Some("updates"),
            "programs and features"
            | "uninstall a program"
            | "uninstall or change a program"
            | "installed programs"
            | "add or remove programs"
            | "appwiz.cpl"
            | "nfua-programs" => Some("programs"),
            "control panel" | "control" | "control.exe" | "control panel home" => Some("cp:home"),
            "programs" => Some("cp:programs"),
            _ => None,
        }
    }

    // -----------------------------------------------------------------------
    // Layout & Hit-testing
    // -----------------------------------------------------------------------

    pub fn compute_layout(
        &mut self,
        w: i32,
        h: i32,
        scale: f32,
        text: &mut TextEngine,
        ctx: &EnvCtx,
        inv: &Inventory,
    ) {
        let px = |dp: i32| ((dp as f32) * scale).round() as i32;
        let b1 = (scale.round() as i32).max(1);
        let mut lo = Layout::default();

        // 1. Navigation row (height 36dp = 6 + 24 + 6)
        let nav_y = px(6);
        let ctrl_h = px(24);
        let mut nx = px(6);
        lo.nav_back = Rect::new(nx, nav_y, px(24), ctrl_h);
        nx += px(26);
        lo.nav_forward = Rect::new(nx, nav_y, px(24), ctrl_h);
        nx += px(26);
        lo.nav_recent = Rect::new(nx, nav_y, px(14), ctrl_h);
        nx += px(16);
        lo.nav_up = Rect::new(nx, nav_y, px(24), ctrl_h);
        nx += px(30);

        let search_w = px(240).min((w / 3).max(px(140)));
        let search_x = (w - px(8) - search_w).max(nx + px(120));
        lo.search = Rect::new(search_x, nav_y, search_w, ctrl_h);
        lo.search_btn = Rect::new(
            lo.search.x + lo.search.w - b1 - px(24),
            lo.search.y + b1,
            px(24),
            (ctrl_h - 2 * b1).max(1),
        );

        let addr_w = (search_x - px(8) - nx).max(px(100));
        lo.address = Rect::new(nx, nav_y, addr_w, ctrl_h);
        lo.address_refresh = Rect::new(
            lo.address.x + lo.address.w - b1 - px(24),
            lo.address.y + b1,
            px(24),
            (ctrl_h - 2 * b1).max(1),
        );

        // Breadcrumbs inside address bar
        let crumbs: &[(&str, &str)] = match self.view {
            ViewKind::Programs => &[
                ("Control Panel", "cp:home"),
                ("Programs", "cp:programs"),
                ("Uninstall a program", "programs"),
            ],
            ViewKind::Updates => &[
                ("Control Panel", "cp:home"),
                ("Programs", "cp:programs"),
                ("Uninstall a program", "programs"),
                ("Installed Updates", "updates"),
            ],
        };
        let mut cx = lo.address.x + px(24);
        let max_cx = lo.address_refresh.x - px(4);
        let cur_place = self.view.as_str();
        let inner_y = lo.address.y + b1;
        let inner_h = (ctrl_h - 2 * b1).max(1);
        for &(label, place) in crumbs {
            let tw = text.measure_width(label, 12.0, scale, FontRole::UiRegular);
            let cw = tw + px(8);
            if cx + cw > max_cx {
                break;
            }
            let usable = place != cur_place && (place == "programs" || place == "updates" || self.can_leave_cp);
            lo.address_crumbs
                .push((Rect::new(cx, inner_y, cw, inner_h), place.to_string(), usable));
            cx += cw;
            if place != "updates" && cx + px(16) <= max_cx {
                lo.address_chevrons
                    .push((Rect::new(cx, inner_y, px(16), inner_h), place.to_string()));
                cx += px(16);
            }
        }

        // 2. Body below nav bar
        let body_y = px(36);
        let body_h = (h - body_y).max(px(100));
        let left_w = px(190);
        lo.left_pane = Rect::new(0, body_y, left_w, body_h);

        let mut ly = body_y + px(14);
        let lx = px(18);
        let lw = left_w - px(28);
        let link_h = px(20);
        if self.can_leave_cp {
            lo.link_home = Rect::new(lx, ly, lw, link_h);
            ly += px(28);
        }
        lo.link_updates = Rect::new(lx, ly, lw, link_h);

        // 3. Right pane
        let rx = left_w;
        let rw = (w - rx).max(px(200));

        // Page header: 12dp top + 20dp title + 8dp gap + 16dp hint + 12dp bottom = 68dp
        let head_h = px(68);
        lo.header_area = Rect::new(rx, body_y, rw, head_h);

        // Command bar: height 28dp
        let cmd_y = body_y + head_h;
        let cmd_h = px(28);
        lo.cmd_bar = Rect::new(rx, cmd_y, rw, cmd_h);

        let mut bx = rx + px(8);
        let by = cmd_y + px(2);
        let bh = cmd_h - px(4);
        let org_w = text.measure_width("Organize", 12.0, scale, FontRole::UiRegular) + px(28);
        lo.cmd_organize = Rect::new(bx, by, org_w, bh);
        bx += org_w + px(4);

        if self.view == ViewKind::Programs {
            let un_w = text.measure_width("Uninstall", 12.0, scale, FontRole::UiRegular) + px(18);
            lo.cmd_uninstall = Rect::new(bx, by, un_w, bh);
            bx += un_w + px(4);

            let repair_vis = self
                .selected_program(inv)
                .map(|p| uninstall::can_repair(ctx, p, inv))
                .unwrap_or(false);
            if repair_vis {
                let rep_w = text.measure_width("Repair", 12.0, scale, FontRole::UiRegular) + px(18);
                lo.cmd_repair = Rect::new(bx, by, rep_w, bh);
                bx += rep_w + px(4);
            }
            if self.source_filter != SourceFilter::All {
                let fl = format!("{}  ×", self.source_filter.label());
                let fw = text.measure_width(&fl, 11.5, scale, FontRole::UiRegular) + px(16);
                lo.cmd_source_clear = Rect::new(bx, by, fw, bh);
            }
        }

        let view_w = px(38);
        lo.cmd_view = Rect::new(rx + rw - px(8) - view_w, by, view_w, bh);

        // 4. Bottom details pane (height 78dp)
        let det_h = px(78);
        let det_y = (h - det_h).max(cmd_y + cmd_h + px(60));
        lo.details = Rect::new(rx, det_y, rw, det_h);

        // 5. Table header (23dp) + table body
        let th_y = cmd_y + cmd_h;
        let th_h = px(23);
        let sb_w = px(17);
        lo.table_header = Rect::new(rx, th_y, rw, th_h);
        let tb_y = th_y + th_h;
        let tb_h = (det_y - tb_y).max(px(21));
        lo.row_h = px(21).max(16);
        lo.visible_rows = (tb_h / lo.row_h).max(1) as usize;

        let need_scroll = (self.row_count() as i32 * lo.row_h) > tb_h;
        let content_w = if need_scroll { (rw - sb_w).max(px(100)) } else { rw };
        lo.table_body = Rect::new(rx, tb_y, content_w, tb_h);

        // Column header rects
        let vis_cols = self.visible_columns();
        let widths_dp = match self.view {
            ViewKind::Programs => &self.prog_widths_dp,
            ViewKind::Updates => &self.upd_widths_dp,
        };
        let mut col_x = rx;
        for (i, &cidx) in vis_cols.iter().enumerate() {
            let is_last = i + 1 == vis_cols.len();
            let cw = if is_last {
                (rx + content_w - col_x).max(px(60))
            } else {
                px(widths_dp.get(cidx).copied().unwrap_or(100).max(40))
            };
            lo.col_rects.push((cidx, Rect::new(col_x, th_y, cw, th_h)));
            col_x += cw;
        }

        // Scrollbar track & thumb
        if need_scroll {
            lo.scroll_track = Rect::new(rx + content_w, tb_y, sb_w, tb_h);
            let total_h = (self.row_count() as i32 * lo.row_h).max(1);
            let max_scroll = max_scroll_for(self.row_count(), lo.row_h, tb_h).max(1);
            let min_thumb = px(24);
            // clamp_len: a track shorter than the minimum thumb can never panic.
            let thumb_h = clamp_len((tb_h as i64 * tb_h as i64 / total_h as i64) as i32, min_thumb, tb_h);
            let travel = (tb_h - thumb_h).max(0);
            let clamped = self.scroll_px.clamp(0, max_scroll);
            let thumb_y = tb_y + ((clamped as i64 * travel as i64) / max_scroll as i64) as i32;
            lo.scroll_thumb = Rect::new(rx + content_w + px(1), thumb_y, sb_w - px(2), thumb_h);
        }

        // Details homepage link rect (if selected program has http(s) homepage)
        if let Some(p) = self.selected_program(inv) {
            if p.homepage.starts_with("http://") || p.homepage.starts_with("https://") {
                let tx = lo.details.x + px(14 + 48 + 12);
                let lw = text.measure_width(&format!("Help link: {}", p.homepage), 12.0, scale, FontRole::UiRegular);
                lo.details_link = Rect::new(tx, lo.details.y + px(42), lw.min(rw - px(80)), px(16));
            }
        }

        self.layout = lo;
        self.clamp_scroll();
    }

    pub fn hit_test(&self, x: i32, y: i32, scale: f32) -> HitTarget {
        let lo = &self.layout;
        if lo.nav_back.contains(x, y) {
            return HitTarget::NavBack;
        }
        if lo.nav_forward.contains(x, y) {
            return HitTarget::NavForward;
        }
        if lo.nav_recent.contains(x, y) {
            return HitTarget::NavRecent;
        }
        if lo.nav_up.contains(x, y) {
            return HitTarget::NavUp;
        }
        if lo.search.contains(x, y) {
            if !self.search_text.is_empty() && lo.search_btn.contains(x, y) {
                return HitTarget::SearchClear;
            }
            return HitTarget::SearchBox;
        }
        if lo.address.contains(x, y) {
            if self.focus != FocusArea::Address {
                if lo.address_refresh.contains(x, y) {
                    return HitTarget::AddressRefresh;
                }
                for (r, place) in &lo.address_chevrons {
                    if r.contains(x, y) {
                        return HitTarget::AddressChevron(place.clone());
                    }
                }
                for (r, place, _) in &lo.address_crumbs {
                    if r.contains(x, y) {
                        return HitTarget::AddressCrumb(place.clone());
                    }
                }
            }
            return HitTarget::AddressBar;
        }
        if lo.link_home.w > 0 && lo.link_home.contains(x, y) {
            return HitTarget::LeftLinkHome;
        }
        if lo.link_updates.contains(x, y) {
            return HitTarget::LeftLinkUpdates;
        }
        if lo.cmd_organize.contains(x, y) {
            return HitTarget::CmdOrganize;
        }
        if lo.cmd_uninstall.w > 0 && lo.cmd_uninstall.contains(x, y) {
            return HitTarget::CmdUninstall;
        }
        if lo.cmd_repair.w > 0 && lo.cmd_repair.contains(x, y) {
            return HitTarget::CmdRepair;
        }
        if lo.cmd_source_clear.w > 0 && lo.cmd_source_clear.contains(x, y) {
            return HitTarget::CmdSourceClear;
        }
        if lo.cmd_view.contains(x, y) {
            return HitTarget::CmdView;
        }
        if lo.table_header.contains(x, y) {
            let grab = ((4.0 * scale).round() as i32).max(4);
            for (i, &(cidx, r)) in lo.col_rects.iter().enumerate() {
                let is_last = i + 1 == lo.col_rects.len();
                if !is_last && (x - (r.x + r.w)).abs() <= grab {
                    return HitTarget::HeaderResize(cidx);
                }
                if r.contains(x, y) {
                    return HitTarget::HeaderCol(cidx);
                }
            }
        }
        if lo.scroll_thumb.w > 0 && lo.scroll_thumb.contains(x, y) {
            return HitTarget::ScrollThumb;
        }
        if lo.scroll_track.w > 0 && lo.scroll_track.contains(x, y) {
            return HitTarget::ScrollTrack;
        }
        if lo.table_body.contains(x, y) {
            let rel_y = y - lo.table_body.y + self.scroll_px;
            let row = (rel_y / lo.row_h.max(1)) as usize;
            if row < self.row_count() {
                return HitTarget::Row(row);
            }
        }
        if lo.details_link.w > 0 && lo.details_link.contains(x, y) {
            return HitTarget::DetailsLink;
        }
        HitTarget::None
    }

    // -----------------------------------------------------------------------
    // Full atomic offscreen MIT-SHM render
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons_mgr: &mut ProgramIcons,
        pal: &Palette,
        scale: f32,
        ctx: &EnvCtx,
        inv: &Inventory,
    ) {
        let w = surf.width() as i32;
        let h = surf.height() as i32;
        if w <= 0 || h <= 0 {
            return;
        }
        let px = |dp: i32| ((dp as f32) * scale).round() as i32;
        let b1 = (scale.round() as i32).max(1);

        self.compute_layout(w, h, scale, text, ctx, inv);
        let lo = self.layout.clone();

        // Background
        surf.clear(pal.window);

        // --- 1. Navigation bar
        let draw_nav_btn = |surf: &mut ShmSurface,
                                icons_mgr: &mut ProgramIcons,
                                r: Rect,
                                enabled: bool,
                                hovered: bool,
                                glyph_name: &'static str| {
            if enabled && hovered {
                surf.fill_rect(r.x, r.y, r.w, r.h, pal.cmd_hover);
            }
            let gsz = px(16);
            let gx = r.x + (r.w - gsz) / 2;
            let gy = r.y + (r.h - gsz) / 2;
            icons_mgr.draw_glyph(
                surf,
                glyph_name,
                gx,
                gy,
                gsz,
                if enabled { pal.glyph } else { pal.glyph_dim },
            );
        };

        draw_nav_btn(
            surf,
            icons_mgr,
            lo.nav_back,
            self.history.can_back(),
            self.hover == HitTarget::NavBack,
            "back",
        );
        draw_nav_btn(
            surf,
            icons_mgr,
            lo.nav_forward,
            self.history.can_forward(),
            self.hover == HitTarget::NavForward,
            "forward",
        );
        draw_nav_btn(
            surf,
            icons_mgr,
            lo.nav_recent,
            self.history.items.len() > 1,
            self.hover == HitTarget::NavRecent,
            "down",
        );
        let can_up = self.view == ViewKind::Updates || self.can_leave_cp;
        draw_nav_btn(
            surf,
            icons_mgr,
            lo.nav_up,
            can_up,
            self.hover == HitTarget::NavUp,
            "up",
        );

        // Address bar
        surf.fill_rect(lo.address.x, lo.address.y, lo.address.w, lo.address.h, pal.pane);
        let addr_border = if self.focus == FocusArea::Address {
            pal.accent
        } else {
            pal.border
        };
        surf.stroke_rect(
            lo.address.x,
            lo.address.y,
            lo.address.w,
            lo.address.h,
            b1,
            addr_border,
        );
        let app_ic_16 = icons_mgr.app_icon(px(16).max(16) as u32).clone();
        surf.blit_icon(
            lo.address.x + px(4),
            lo.address.y + (lo.address.h - app_ic_16.h as i32) / 2,
            &app_ic_16,
        );

        let (asc12, desc12, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let baseline_in = |r: Rect| r.y + (r.h + asc12 - desc12) / 2;

        if self.focus == FocusArea::Address {
            let tx = lo.address.x + px(26);
            let max_x = lo.address.x + lo.address.w - px(4);
            let by = baseline_in(lo.address);
            let sel = self.address_all_selected && !self.address_text.is_empty();
            if sel {
                let sw = text
                    .measure_width(&self.address_text, 12.0, scale, FontRole::UiRegular)
                    .min(max_x - tx);
                surf.fill_rect(tx, lo.address.y + px(4), sw, lo.address.h - px(8), pal.accent);
            }
            let drawn_w = surf.draw_text(
                text,
                tx,
                by,
                max_x,
                &self.address_text,
                12.0,
                scale,
                FontRole::UiRegular,
                if sel { SELECTED_TEXT } else { pal.text },
            );
            if !sel {
                let caret_x = (tx + drawn_w + b1).min(max_x - b1);
                surf.fill_rect(caret_x, lo.address.y + px(4), b1, lo.address.h - px(8), pal.text);
            }
        } else {
            for (r, place, usable) in &lo.address_crumbs {
                let hovered = self.hover == HitTarget::AddressCrumb(place.clone()) && *usable;
                if hovered {
                    surf.fill_rect(r.x, r.y, r.w, r.h, pal.cmd_hover);
                    surf.stroke_rect(r.x, r.y, r.w, r.h, b1, pal.cmd_border);
                }
                let lbl = match place.as_str() {
                    "cp:home" => "Control Panel",
                    "cp:programs" => "Programs",
                    "programs" => "Uninstall a program",
                    "updates" => "Installed Updates",
                    other => other,
                };
                surf.draw_text(
                    text,
                    r.x + px(4),
                    baseline_in(*r),
                    r.x + r.w - px(2),
                    lbl,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
            for (r, place) in &lo.address_chevrons {
                if self.hover == HitTarget::AddressChevron(place.clone()) {
                    surf.fill_rect(r.x, r.y, r.w, r.h, pal.cmd_hover);
                    surf.stroke_rect(r.x, r.y, r.w, r.h, b1, pal.cmd_border);
                }
                let gsz = px(16);
                icons_mgr.draw_glyph(
                    surf,
                    "right",
                    r.x + (r.w - gsz) / 2,
                    r.y + (r.h - gsz) / 2,
                    gsz,
                    pal.glyph_faint,
                );
            }
            // Refresh button
            if self.hover == HitTarget::AddressRefresh {
                surf.fill_rect(
                    lo.address_refresh.x,
                    lo.address_refresh.y,
                    lo.address_refresh.w,
                    lo.address_refresh.h,
                    pal.cmd_hover,
                );
                surf.stroke_rect(
                    lo.address_refresh.x,
                    lo.address_refresh.y,
                    lo.address_refresh.w,
                    lo.address_refresh.h,
                    b1,
                    pal.cmd_border,
                );
            }
            let gsz = px(16);
            icons_mgr.draw_glyph(
                surf,
                "refresh",
                lo.address_refresh.x + (lo.address_refresh.w - gsz) / 2,
                lo.address_refresh.y + (lo.address_refresh.h - gsz) / 2,
                gsz,
                pal.glyph,
            );
        }

        // Search box
        surf.fill_rect(lo.search.x, lo.search.y, lo.search.w, lo.search.h, pal.pane);
        let search_border = if self.focus == FocusArea::Search {
            pal.accent
        } else if self.hover == HitTarget::SearchBox || self.hover == HitTarget::SearchClear {
            pal.field_border_hover
        } else {
            pal.border
        };
        surf.stroke_rect(lo.search.x, lo.search.y, lo.search.w, lo.search.h, b1, search_border);
        let stx = lo.search.x + px(6);
        let s_max_x = lo.search_btn.x - px(2);
        let s_base = baseline_in(lo.search);
        if self.search_text.is_empty() {
            let ph = match self.view {
                ViewKind::Programs => "Search programs",
                ViewKind::Updates => "Search Installed Updates",
            };
            surf.draw_text(
                text,
                stx,
                s_base,
                s_max_x,
                ph,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            if self.focus == FocusArea::Search {
                surf.fill_rect(stx, lo.search.y + px(4), b1, lo.search.h - px(8), pal.text);
            }
            let gsz = px(16);
            icons_mgr.draw_glyph(
                surf,
                "search",
                lo.search_btn.x + (lo.search_btn.w - gsz) / 2,
                lo.search_btn.y + (lo.search_btn.h - gsz) / 2,
                gsz,
                pal.glyph_faint,
            );
        } else {
            let sel = self.search_all_selected && self.focus == FocusArea::Search;
            if sel {
                let sw = text
                    .measure_width(&self.search_text, 12.0, scale, FontRole::UiRegular)
                    .min(s_max_x - stx);
                surf.fill_rect(stx, lo.search.y + px(4), sw, lo.search.h - px(8), pal.accent);
            }
            let dw = surf.draw_text(
                text,
                stx,
                s_base,
                s_max_x,
                &self.search_text,
                12.0,
                scale,
                FontRole::UiRegular,
                if sel { SELECTED_TEXT } else { pal.text },
            );
            if self.focus == FocusArea::Search && !sel {
                let cx = (stx + dw + b1).min(s_max_x - b1);
                surf.fill_rect(cx, lo.search.y + px(4), b1, lo.search.h - px(8), pal.text);
            }
            if self.hover == HitTarget::SearchClear {
                surf.fill_rect(
                    lo.search_btn.x,
                    lo.search_btn.y,
                    lo.search_btn.w,
                    lo.search_btn.h,
                    pal.cmd_hover,
                );
            }
            let gsz = px(16);
            icons_mgr.draw_glyph(
                surf,
                "clear",
                lo.search_btn.x + (lo.search_btn.w - gsz) / 2,
                lo.search_btn.y + (lo.search_btn.h - gsz) / 2,
                gsz,
                if self.hover == HitTarget::SearchClear {
                    pal.glyph
                } else {
                    pal.glyph_faint
                },
            );
        }

        // --- 2. Left pane
        surf.fill_rect(
            lo.left_pane.x,
            lo.left_pane.y,
            lo.left_pane.w,
            lo.left_pane.h,
            pal.window,
        );
        if lo.link_home.w > 0 {
            let by = baseline_in(lo.link_home);
            let lw = surf.draw_text(
                text,
                lo.link_home.x,
                by,
                lo.link_home.x + lo.link_home.w,
                "Control Panel Home",
                12.0,
                scale,
                FontRole::UiRegular,
                pal.link,
            );
            if self.hover == HitTarget::LeftLinkHome {
                surf.fill_rect(lo.link_home.x, by + px(2), lw, b1, pal.link);
            }
        }
        {
            let lbl = match self.view {
                ViewKind::Programs => "View installed updates",
                ViewKind::Updates => "Uninstall a program",
            };
            let by = baseline_in(lo.link_updates);
            let lw = surf.draw_text(
                text,
                lo.link_updates.x,
                by,
                lo.link_updates.x + lo.link_updates.w,
                lbl,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.link,
            );
            if self.hover == HitTarget::LeftLinkUpdates {
                surf.fill_rect(lo.link_updates.x, by + px(2), lw, b1, pal.link);
            }
        }

        // --- 3. Page header (title + hint)
        let (asc16, _, _) = text.line_metrics(16.0, scale, FontRole::UiRegular);
        let (title_txt, hint_txt) = match self.view {
            ViewKind::Programs => (
                "Uninstall or change a program",
                "To uninstall a program, select it from the list and then click Uninstall, Change, or Repair.",
            ),
            ViewKind::Updates => (
                "Installed updates",
                "The package upgrades recorded in the apt history, newest first. This list is read-only: an update is not taken back from here.",
            ),
        };
        let hx = lo.header_area.x + px(14);
        let hmax = lo.header_area.x + lo.header_area.w - px(14);
        surf.draw_text(
            text,
            hx,
            lo.header_area.y + px(12) + asc16,
            hmax,
            title_txt,
            16.0,
            scale,
            FontRole::UiRegular,
            pal.title_text,
        );
        let hint_elided = text.elide_right(hint_txt, hmax - hx, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            hx,
            lo.header_area.y + px(40) + asc12,
            hmax,
            &hint_elided,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );

        // --- 4. Command bar
        surf.fill_rect(lo.cmd_bar.x, lo.cmd_bar.y, lo.cmd_bar.w, lo.cmd_bar.h, pal.bar);
        surf.fill_rect(lo.cmd_bar.x, lo.cmd_bar.y, lo.cmd_bar.w, b1, pal.line);
        surf.fill_rect(
            lo.cmd_bar.x,
            lo.cmd_bar.y + lo.cmd_bar.h - b1,
            lo.cmd_bar.w,
            b1,
            pal.line,
        );

        // Organize button
        if self.hover == HitTarget::CmdOrganize {
            surf.fill_rect(
                lo.cmd_organize.x,
                lo.cmd_organize.y,
                lo.cmd_organize.w,
                lo.cmd_organize.h,
                pal.cmd_hover,
            );
            surf.stroke_rect(
                lo.cmd_organize.x,
                lo.cmd_organize.y,
                lo.cmd_organize.w,
                lo.cmd_organize.h,
                b1,
                pal.cmd_border,
            );
        }
        let ow = surf.draw_text(
            text,
            lo.cmd_organize.x + px(8),
            baseline_in(lo.cmd_organize),
            lo.cmd_organize.x + lo.cmd_organize.w,
            "Organize",
            12.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        icons_mgr.draw_glyph(
            surf,
            "down",
            lo.cmd_organize.x + px(8) + ow + px(2),
            lo.cmd_organize.y + (lo.cmd_organize.h - px(16)) / 2,
            px(16),
            pal.arrow,
        );

        // Uninstall button
        if lo.cmd_uninstall.w > 0 {
            let enabled = self.selected_program(inv).is_some();
            if enabled && self.hover == HitTarget::CmdUninstall {
                surf.fill_rect(
                    lo.cmd_uninstall.x,
                    lo.cmd_uninstall.y,
                    lo.cmd_uninstall.w,
                    lo.cmd_uninstall.h,
                    pal.cmd_hover,
                );
                surf.stroke_rect(
                    lo.cmd_uninstall.x,
                    lo.cmd_uninstall.y,
                    lo.cmd_uninstall.w,
                    lo.cmd_uninstall.h,
                    b1,
                    pal.cmd_border,
                );
            }
            surf.draw_text(
                text,
                lo.cmd_uninstall.x + px(8),
                baseline_in(lo.cmd_uninstall),
                lo.cmd_uninstall.x + lo.cmd_uninstall.w,
                "Uninstall",
                12.0,
                scale,
                FontRole::UiRegular,
                if enabled { pal.text } else { pal.disabled_text },
            );
        }

        // Repair button
        if lo.cmd_repair.w > 0 {
            if self.hover == HitTarget::CmdRepair {
                surf.fill_rect(
                    lo.cmd_repair.x,
                    lo.cmd_repair.y,
                    lo.cmd_repair.w,
                    lo.cmd_repair.h,
                    pal.cmd_hover,
                );
                surf.stroke_rect(
                    lo.cmd_repair.x,
                    lo.cmd_repair.y,
                    lo.cmd_repair.w,
                    lo.cmd_repair.h,
                    b1,
                    pal.cmd_border,
                );
            }
            surf.draw_text(
                text,
                lo.cmd_repair.x + px(8),
                baseline_in(lo.cmd_repair),
                lo.cmd_repair.x + lo.cmd_repair.w,
                "Repair",
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
        }

        // Active source filter pill (only shown when filtered)
        if lo.cmd_source_clear.w > 0 {
            surf.fill_rect(
                lo.cmd_source_clear.x,
                lo.cmd_source_clear.y,
                lo.cmd_source_clear.w,
                lo.cmd_source_clear.h,
                if self.hover == HitTarget::CmdSourceClear {
                    pal.cmd_hover
                } else {
                    pal.row_selected
                },
            );
            surf.stroke_rect(
                lo.cmd_source_clear.x,
                lo.cmd_source_clear.y,
                lo.cmd_source_clear.w,
                lo.cmd_source_clear.h,
                b1,
                pal.cmd_border,
            );
            let fl = format!("{}  ×", self.source_filter.label());
            surf.draw_text(
                text,
                lo.cmd_source_clear.x + px(8),
                baseline_in(lo.cmd_source_clear),
                lo.cmd_source_clear.x + lo.cmd_source_clear.w - px(4),
                &fl,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.row_selected_text,
            );
        }

        // View button (right side)
        if self.hover == HitTarget::CmdView {
            surf.fill_rect(
                lo.cmd_view.x,
                lo.cmd_view.y,
                lo.cmd_view.w,
                lo.cmd_view.h,
                pal.cmd_hover,
            );
            surf.stroke_rect(
                lo.cmd_view.x,
                lo.cmd_view.y,
                lo.cmd_view.w,
                lo.cmd_view.h,
                b1,
                pal.cmd_border,
            );
        }
        icons_mgr.draw_glyph(
            surf,
            "view",
            lo.cmd_view.x + px(4),
            lo.cmd_view.y + (lo.cmd_view.h - px(16)) / 2,
            px(16),
            pal.glyph,
        );
        icons_mgr.draw_glyph(
            surf,
            "down",
            lo.cmd_view.x + px(20),
            lo.cmd_view.y + (lo.cmd_view.h - px(16)) / 2,
            px(16),
            pal.arrow,
        );

        // --- 5. Table Header
        surf.fill_rect(
            lo.table_header.x,
            lo.table_header.y,
            lo.table_header.w,
            lo.table_header.h,
            pal.header,
        );
        let col_names = match self.view {
            ViewKind::Programs => PROG_COLUMNS,
            ViewKind::Updates => UPD_COLUMNS,
        };
        let (sort_col, sort_asc) = match self.view {
            ViewKind::Programs => (self.prog_sort_col, self.prog_sort_asc),
            ViewKind::Updates => (self.upd_sort_col, self.upd_sort_asc),
        };
        for &(cidx, r) in &lo.col_rects {
            if self.hover == HitTarget::HeaderCol(cidx) {
                surf.fill_rect(r.x, r.y, r.w, r.h, pal.cmd_hover);
            }
            let lbl = col_names.get(cidx).copied().unwrap_or("");
            let elided = text.elide_right(lbl, (r.w - px(10)).max(8), 12.0, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                r.x + px(6),
                baseline_in(r),
                r.x + r.w - px(4),
                &elided,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            if cidx == sort_col {
                let ssz = px(8).max(7);
                icons_mgr.draw_glyph(
                    surf,
                    if sort_asc { "sort_asc" } else { "sort_desc" },
                    r.x + (r.w - ssz) / 2,
                    // Glyph box top above the header edge: the arrow ink sits in the top margin
                    // and no longer touches tall letters of the label (e.g. "Installed On").
                    r.y - px(1),
                    ssz,
                    pal.arrow,
                );
            }
            // Right column divider
            surf.fill_rect(r.x + r.w - b1, r.y, b1, r.h, pal.header_line);
        }

        // --- 6. Table Body & Rows
        surf.fill_rect(
            lo.table_body.x,
            lo.table_body.y,
            lo.table_body.w,
            lo.table_body.h,
            pal.list_bg,
        );

        let rh = lo.row_h.max(1);
        let first_row = (self.scroll_px / rh).max(0) as usize;
        let max_rows = (lo.table_body.h / rh + 2) as usize;
        let last_row = (first_row + max_rows).min(self.row_count());
        let icon_sz = px(16).max(16) as u32;
        let sel_row = self.selected_row_index(inv);

        for ri in first_row..last_row {
            let ry = lo.table_body.y + (ri as i32) * rh - self.scroll_px;
            if ry + rh <= lo.table_body.y || ry >= lo.table_body.y + lo.table_body.h {
                continue;
            }
            // Clip vertically inside table_body
            let draw_y0 = ry.max(lo.table_body.y);
            let draw_y1 = (ry + rh).min(lo.table_body.y + lo.table_body.h);
            let draw_h = draw_y1 - draw_y0;
            if draw_h <= 0 {
                continue;
            }
            let is_sel = sel_row == Some(ri);
            let is_hov = self.hover == HitTarget::Row(ri);
            let row_bg = if is_sel {
                if self.window_active {
                    pal.row_selected
                } else {
                    pal.row_selected_inactive
                }
            } else if is_hov {
                pal.row_hover
            } else {
                pal.list_bg
            };
            if row_bg != pal.list_bg {
                surf.fill_rect(lo.table_body.x, draw_y0, lo.table_body.w, draw_h, row_bg);
            }
            // A row cut at the top is skipped (scrolling is row-snapped, so this is rare). A row
            // cut at the bottom is drawn whole: the details bar painted afterwards hides the rest,
            // instead of leaving an empty band at the bottom of the list.
            if ry < lo.table_body.y {
                continue;
            }
            let row_fg = if is_sel { pal.row_selected_text } else { pal.text };
            let r_rect = Rect::new(lo.table_body.x, ry, lo.table_body.w, rh);
            let row_base = baseline_in(r_rect);

            match self.view {
                ViewKind::Programs => {
                    let p = &inv.programs[self.filtered_prog_indices[ri]];
                    let shielded = !p.reasons().is_empty();
                    let gap = p.cpu_gap.is_some();
                    let size_str = p.shown_size().map(fmt_size).unwrap_or_default();
                    let date_str = p.installed.map(fmt_date).unwrap_or_default();
                    for &(cidx, cr) in &lo.col_rects {
                        match cidx {
                            0 => {
                                let ic = icons_mgr
                                    .program_icon(&p.icon, icon_sz, p.system, shielded, gap)
                                    .clone();
                                let ix = cr.x + px(4);
                                let iy = ry + (rh - ic.h as i32) / 2;
                                surf.blit_icon(ix, iy, &ic);
                                let tx = ix + ic.w as i32 + px(5);
                                let max_w = (cr.x + cr.w - px(4) - tx).max(4);
                                let el = text.elide_right(&p.name, max_w, 12.0, scale, FontRole::UiRegular);
                                surf.draw_text(
                                    text,
                                    tx,
                                    row_base,
                                    cr.x + cr.w - px(4),
                                    &el,
                                    12.0,
                                    scale,
                                    FontRole::UiRegular,
                                    row_fg,
                                );
                            }
                            3 => {
                                // Right-aligned Size
                                if !size_str.is_empty() {
                                    let sw = text.measure_width(&size_str, 12.0, scale, FontRole::UiRegular);
                                    let tx = (cr.x + cr.w - px(6) - sw).max(cr.x + px(4));
                                    surf.draw_text(
                                        text,
                                        tx,
                                        row_base,
                                        cr.x + cr.w - px(4),
                                        &size_str,
                                        12.0,
                                        scale,
                                        FontRole::UiRegular,
                                        row_fg,
                                    );
                                }
                            }
                            _ => {
                                let cell = match cidx {
                                    1 => p.publisher.as_str(),
                                    2 => date_str.as_str(),
                                    4 => p.version.as_str(),
                                    5 => p.source_short(),
                                    _ => "",
                                };
                                if !cell.is_empty() {
                                    let tx = cr.x + px(6);
                                    let max_w = (cr.x + cr.w - px(4) - tx).max(4);
                                    let el = text.elide_right(cell, max_w, 12.0, scale, FontRole::UiRegular);
                                    surf.draw_text(
                                        text,
                                        tx,
                                        row_base,
                                        cr.x + cr.w - px(4),
                                        &el,
                                        12.0,
                                        scale,
                                        FontRole::UiRegular,
                                        row_fg,
                                    );
                                }
                            }
                        }
                    }
                }
                ViewKind::Updates => {
                    let u = &inv.updates[self.filtered_upd_indices[ri]];
                    let date_str = u.when.map(fmt_date).unwrap_or_default();
                    for &(cidx, cr) in &lo.col_rects {
                        match cidx {
                            0 => {
                                let ic = icons_mgr
                                    .program_icon("", icon_sz, true, false, false)
                                    .clone();
                                let ix = cr.x + px(4);
                                let iy = ry + (rh - ic.h as i32) / 2;
                                surf.blit_icon(ix, iy, &ic);
                                let tx = ix + ic.w as i32 + px(5);
                                let max_w = (cr.x + cr.w - px(4) - tx).max(4);
                                let el = text.elide_right(&u.name, max_w, 12.0, scale, FontRole::UiRegular);
                                surf.draw_text(
                                    text,
                                    tx,
                                    row_base,
                                    cr.x + cr.w - px(4),
                                    &el,
                                    12.0,
                                    scale,
                                    FontRole::UiRegular,
                                    row_fg,
                                );
                            }
                            _ => {
                                let cell = match cidx {
                                    1 => u.version.as_str(),
                                    2 => u.previous.as_str(),
                                    3 => date_str.as_str(),
                                    4 => u.installed_by.as_str(),
                                    _ => "",
                                };
                                if !cell.is_empty() {
                                    let tx = cr.x + px(6);
                                    let max_w = (cr.x + cr.w - px(4) - tx).max(4);
                                    let el = text.elide_right(cell, max_w, 12.0, scale, FontRole::UiRegular);
                                    surf.draw_text(
                                        text,
                                        tx,
                                        row_base,
                                        cr.x + cr.w - px(4),
                                        &el,
                                        12.0,
                                        scale,
                                        FontRole::UiRegular,
                                        row_fg,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        // Empty list: say why instead of showing a blank pane.
        if let Some(msg) = self.empty_list_message(inv) {
            let mw = text.measure_width(msg, 12.0, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                lo.table_body.x + ((lo.table_body.w - mw) / 2).max(px(8)),
                lo.table_body.y + px(14) + asc12,
                lo.table_body.x + lo.table_body.w - px(4),
                msg,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
        }

        // Scrollbar
        if lo.scroll_track.w > 0 {
            surf.fill_rect(
                lo.scroll_track.x,
                lo.scroll_track.y,
                lo.scroll_track.w,
                lo.scroll_track.h,
                pal.scroll_track,
            );
            let thumb_col = if self.dragging_scroll.is_some() || self.hover == HitTarget::ScrollThumb {
                pal.scroll_handle_hover
            } else {
                pal.scroll_handle
            };
            surf.fill_rect(
                lo.scroll_thumb.x,
                lo.scroll_thumb.y,
                lo.scroll_thumb.w,
                lo.scroll_thumb.h,
                thumb_col,
            );
        }

        // --- 7. Bottom details bar
        surf.fill_rect(lo.details.x, lo.details.y, lo.details.w, lo.details.h, pal.window);
        surf.fill_rect(lo.details.x, lo.details.y, lo.details.w, b1, pal.line);

        let ic48 = px(48).max(32) as u32;
        let det_ix = lo.details.x + px(14);
        let det_iy = lo.details.y + (lo.details.h - ic48 as i32) / 2;
        let det_tx = det_ix + ic48 as i32 + px(12);
        let det_max_x = lo.details.x + lo.details.w - px(14);
        let det_w = (det_max_x - det_tx).max(40);
        let line_step = px(16);
        let mut dy = lo.details.y + px(10) + asc12;

        match self.view {
            ViewKind::Updates => {
                let app_ic = icons_mgr.app_icon(ic48).clone();
                surf.blit_icon(det_ix, det_iy, &app_ic);
                surf.draw_text(
                    text,
                    det_tx,
                    dy,
                    det_max_x,
                    "Currently installed updates",
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
                dy += line_step;
                let n = self.filtered_upd_indices.len();
                let cnt = format!("{} update{} installed", fmt_num(n), if n == 1 { "" } else { "s" });
                surf.draw_text(
                    text,
                    det_tx,
                    dy,
                    det_max_x,
                    &cnt,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            }
            ViewKind::Programs => {
                if let Some(p) = self.selected_program(inv) {
                    let why = p.reasons();
                    let ic = icons_mgr
                        .program_icon(&p.icon, ic48, p.system, !why.is_empty(), p.cpu_gap.is_some())
                        .clone();
                    surf.blit_icon(det_ix, det_iy, &ic);

                    // Line 1: Name   Publisher
                    let line1 = if p.publisher.is_empty() {
                        p.name.clone()
                    } else {
                        format!("{}   {}", p.name, p.publisher)
                    };
                    let l1 = text.elide_right(&line1, det_w, 12.0, scale, FontRole::UiRegular);
                    surf.draw_text(text, det_tx, dy, det_max_x, &l1, 12.0, scale, FontRole::UiRegular, pal.text);
                    dy += line_step;

                    // Line 2: facts
                    let line2 = if let Some(ref ov) = self.status_override {
                        ov.clone()
                    } else {
                        let mut facts = Vec::new();
                        if !p.version.is_empty() {
                            facts.push(format!("Product version: {}", p.version));
                        }
                        if let Some(sz) = p.shown_size().filter(|&s| s > 0) {
                            facts.push(format!("Size: {}", fmt_size(sz)));
                        }
                        if let Some(ref also) = p.also {
                            if !also.is_empty() {
                                facts.push(format!(
                                    "with {} other package{}",
                                    also.len(),
                                    if also.len() == 1 { "" } else { "s" }
                                ));
                            }
                        }
                        facts.push(package_fact(p));
                        facts.join("     ")
                    };
                    let l2 = text.elide_right(&line2, det_w, 12.0, scale, FontRole::UiRegular);
                    surf.draw_text(text, det_tx, dy, det_max_x, &l2, 12.0, scale, FontRole::UiRegular, pal.text_dim);
                    dy += line_step;

                    // Line 3: Help link or summary
                    if !p.homepage.is_empty() {
                        let pref_w = surf.draw_text(
                            text,
                            det_tx,
                            dy,
                            det_max_x,
                            "Help link: ",
                            12.0,
                            scale,
                            FontRole::UiRegular,
                            pal.text_dim,
                        );
                        let url_el = text.elide_right(&p.homepage, (det_w - pref_w).max(20), 12.0, scale, FontRole::UiRegular);
                        let is_url = p.homepage.starts_with("http://") || p.homepage.starts_with("https://");
                        let uw = surf.draw_text(
                            text,
                            det_tx + pref_w,
                            dy,
                            det_max_x,
                            &url_el,
                            12.0,
                            scale,
                            FontRole::UiRegular,
                            if is_url { pal.link } else { pal.text },
                        );
                        if is_url && self.hover == HitTarget::DetailsLink {
                            surf.fill_rect(det_tx + pref_w, dy + px(2), uw, b1, pal.link);
                        }
                        dy += line_step;
                    } else if !p.summary.is_empty() {
                        let s3 = text.elide_right(&p.summary, det_w, 12.0, scale, FontRole::UiRegular);
                        surf.draw_text(text, det_tx, dy, det_max_x, &s3, 12.0, scale, FontRole::UiRegular, pal.text);
                        dy += line_step;
                    }

                    // Line 4: Warning / Protected
                    let mut warns = Vec::new();
                    if let Some(ref g) = p.cpu_gap {
                        warns.push(g.clone());
                    }
                    if !why.is_empty() {
                        warns.push(format!("Protected: {}", why.join("; ")));
                    }
                    if let Some(ref wov) = self.warn_override {
                        warns.push(wov.clone());
                    }
                    if !warns.is_empty() {
                        let wline = text.elide_right(&warns.join("     "), det_w, 12.0, scale, FontRole::UiRegular);
                        surf.draw_text(text, det_tx, dy, det_max_x, &wline, 12.0, scale, FontRole::UiRegular, pal.warn);
                    }
                } else {
                    let app_ic = icons_mgr.app_icon(ic48).clone();
                    surf.blit_icon(det_ix, det_iy, &app_ic);
                    let total: u64 = self
                        .filtered_prog_indices
                        .iter()
                        .filter_map(|&i| inv.programs[i].shown_size())
                        .sum();
                    let line1 = format!(
                        "Currently installed programs   Total size: {}",
                        if total > 0 { fmt_size(total) } else { "0 bytes".to_string() }
                    );
                    surf.draw_text(
                        text,
                        det_tx,
                        dy,
                        det_max_x,
                        &line1,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text,
                    );
                    dy += line_step;
                    let n = self.filtered_prog_indices.len();
                    let line2 = self.status_override.clone().unwrap_or_else(|| {
                        format!("{} program{} installed", fmt_num(n), if n == 1 { "" } else { "s" })
                    });
                    surf.draw_text(
                        text,
                        det_tx,
                        dy,
                        det_max_x,
                        &line2,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text_dim,
                    );
                    if let Some(ref wov) = self.warn_override {
                        dy += line_step;
                        surf.draw_text(text, det_tx, dy, det_max_x, wov, 12.0, scale, FontRole::UiRegular, pal.warn);
                    }
                }
            }
        }

        self.dirty = false;
    }
}

/// Ctrl+Backspace: drop trailing spaces, then the last word.
fn pop_word(s: &mut String) {
    while s.ends_with(char::is_whitespace) {
        s.pop();
    }
    while s.chars().last().is_some_and(|c| !c.is_whitespace()) {
        s.pop();
    }
}

/// Natural ("logical") comparison: runs of digits compare by value, the rest case-insensitively.
/// `9.0` sorts before `10.0`, `157.0.8103` after `18.19841`, like the file manager's name order.
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (mut ai, mut bi) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (ai.peek().copied(), bi.peek().copied()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let mut na = String::new();
                while let Some(c) = ai.peek().copied().filter(char::is_ascii_digit) {
                    na.push(c);
                    ai.next();
                }
                let mut nb = String::new();
                while let Some(c) = bi.peek().copied().filter(char::is_ascii_digit) {
                    nb.push(c);
                    bi.next();
                }
                let ta = na.trim_start_matches('0');
                let tb = nb.trim_start_matches('0');
                let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(x), Some(y)) => {
                let ord = x.to_lowercase().cmp(y.to_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
                ai.next();
                bi.next();
            }
        }
    }
}

/// Largest scroll offset for `rows` rows of `row_h` in a body `body_h` tall, rounded up to a whole
/// row so the last row can be scrolled fully into view.
pub fn max_scroll_for(rows: usize, row_h: i32, body_h: i32) -> i32 {
    let rh = row_h.max(1);
    let over = rows as i32 * rh - body_h;
    if over <= 0 {
        0
    } else {
        (over + rh - 1) / rh * rh
    }
}

/// Details-bar fact naming the package(s): "Package: xterm", "System component: package libfoo".
pub fn package_fact(p: &Program) -> String {
    let mut what = p.kind_label();
    if p.kind == "deb" && !p.packages.is_empty() {
        let names = p.packages.join(", ");
        if what == "Package" {
            let plural = if p.packages.len() == 1 { "" } else { "s" };
            what = format!("Package{plural}: {names}");
        } else {
            what.push_str(&format!(": package {names}"));
        }
    }
    what
}

#[cfg(test)]
mod qa_regression_tests {
    use super::*;
    use crate::inventory::Inventory;
    use std::cmp::Ordering;

    fn inv_with(names: &[(&str, &str)]) -> Inventory {
        let mut inv = Inventory::new();
        for (i, (name, ver)) in names.iter().enumerate() {
            let mut p = Program::new(format!("deb:p{i}"), "deb", *name);
            p.version = ver.to_string();
            p.packages = vec![format!("p{i}")];
            inv.add(p);
        }
        inv
    }

    fn ui_for(inv: &Inventory, body_rows: i32) -> AppUi {
        let mut ui = AppUi::new(false, false, 30, false);
        ui.layout.row_h = 42;
        ui.layout.table_body = Rect::new(0, 0, 800, 42 * body_rows + 20);
        ui.rebuild_filtered(inv);
        ui
    }

    fn shown_names(ui: &AppUi, inv: &Inventory) -> Vec<String> {
        ui.filtered_prog_indices.iter().map(|&i| inv.programs[i].name.clone()).collect()
    }

    #[test]
    fn version_column_sorts_numerically_not_as_text() {
        assert_eq!(natural_cmp("9.0", "10.0"), Ordering::Less);
        assert_eq!(natural_cmp("18.19841.1", "157.0.8103.78-1"), Ordering::Less);
        assert_eq!(natural_cmp("1.2.10", "1.2.9"), Ordering::Greater);
        assert_eq!(natural_cmp("2.0", "2.0"), Ordering::Equal);
        assert_eq!(natural_cmp("", "0.1"), Ordering::Less);
        assert_eq!(natural_cmp("App 007", "app 7"), natural_cmp("App 007", "app 7")); // total, no panic
        let inv = inv_with(&[("A", "157.0.8103.78-1"), ("B", "18.19841.1"), ("C", "9.1"), ("D", "")]);
        let mut ui = ui_for(&inv, 10);
        ui.prog_sort_col = 4;
        ui.prog_sort_asc = true;
        ui.rebuild_filtered(&inv);
        assert_eq!(shown_names(&ui, &inv), ["D", "C", "B", "A"]);
    }

    #[test]
    fn scrolling_is_row_snapped_and_last_row_reachable() {
        // 30 rows of 42 px in a body of 10 rows + 20 px.
        assert_eq!(max_scroll_for(30, 42, 42 * 10 + 20), 20 * 42);
        assert_eq!(max_scroll_for(5, 42, 42 * 10), 0);
        let names: Vec<(String, String)> = (0..30).map(|i| (format!("Prog {i:02}"), String::new())).collect();
        let refs: Vec<(&str, &str)> = names.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        let inv = inv_with(&refs);
        let mut ui = ui_for(&inv, 10);
        // Scrollbar drag lands between rows: snapped to a whole row.
        for raw in [1, 20, 22, 63, 400, 841, 5000] {
            ui.scroll_px = raw;
            ui.clamp_scroll();
            assert_eq!(ui.scroll_px % 42, 0, "raw {raw} -> {}", ui.scroll_px);
            assert!(ui.scroll_px <= ui.max_scroll_px());
        }
        // End: the last row is fully visible and the offset is still whole rows.
        ui.select_row(29, &inv);
        assert_eq!(ui.scroll_px % 42, 0);
        let bottom = 30 * 42 - ui.scroll_px;
        assert!(bottom <= ui.layout.table_body.h, "last row cut: {bottom}");
        // Top row hit-test matches the row drawn at the top edge.
        ui.layout.table_header = Rect::new(0, -50, 0, 0);
        assert_eq!(ui.hit_test(5, 1, 2.0), HitTarget::Row((ui.scroll_px / 42) as usize));
    }

    #[test]
    fn type_ahead_with_cyrillic_letters_does_not_panic() {
        let inv = inv_with(&[("Яблуко", ""), ("Ялинка", ""), ("Їжак", ""), ("Zeta", "")]);
        let mut ui = ui_for(&inv, 10);
        // Same letter twice cycles (this sliced a 2-byte letter at byte 1 and panicked).
        ui.handle_type_ahead('я', &inv);
        ui.handle_type_ahead('я', &inv);
        assert!(ui.selected_key.is_some());
        // Upper-case Cyrillic input matches lower-cased names.
        ui.type_ahead_at = None;
        ui.handle_type_ahead('Ї', &inv);
        assert_eq!(ui.selected_program(&inv).map(|p| p.name.as_str()), Some("Їжак"));
    }

    #[test]
    fn ctrl_a_in_search_replaces_text_on_next_key() {
        let inv = inv_with(&[("Google Chrome", ""), ("Htop", "")]);
        let mut ui = ui_for(&inv, 10);
        ui.set_focus(FocusArea::Search);
        for ch in "chrome".chars() {
            ui.search_type(ch, &inv);
        }
        assert_eq!(ui.row_count(), 1);
        ui.search_select_all();
        assert!(ui.search_all_selected);
        for ch in "htop".chars() {
            ui.search_type(ch, &inv);
        }
        assert_eq!(ui.search_text, "htop");
        assert_eq!(shown_names(&ui, &inv), ["Htop"]);
        // Ctrl+A then Backspace clears everything.
        ui.search_select_all();
        ui.search_backspace(false, &inv);
        assert_eq!(ui.search_text, "");
        assert_eq!(ui.row_count(), 2);
        // Ctrl+A on an empty box selects nothing; leaving the box drops the selection.
        ui.search_select_all();
        assert!(!ui.search_all_selected);
        ui.search_type('g', &inv);
        ui.search_select_all();
        ui.set_focus(FocusArea::List);
        assert!(!ui.search_all_selected);
        // Ctrl+Backspace removes the last word.
        ui.search_text = "google chr".into();
        ui.search_backspace(true, &inv);
        assert_eq!(ui.search_text, "google ");
    }

    #[test]
    fn typing_into_address_bar_replaces_the_path() {
        let inv = inv_with(&[("A", "")]);
        let mut ui = ui_for(&inv, 10);
        ui.start_address_edit();
        assert!(ui.address_all_selected);
        for ch in "appwiz.cpl".chars() {
            ui.address_type(ch);
        }
        assert_eq!(ui.address_text, "appwiz.cpl");
        assert_eq!(ui.resolve_address(&ui.address_text), Some("programs"));
        ui.start_address_edit();
        ui.address_backspace(false);
        assert_eq!(ui.address_text, "");
    }

    #[test]
    fn empty_search_says_no_items_match() {
        let inv = inv_with(&[("Htop", "")]);
        let mut ui = ui_for(&inv, 10);
        assert_eq!(ui.empty_list_message(&inv), None);
        ui.search_text = "zzz".into();
        ui.rebuild_filtered(&inv);
        assert_eq!(ui.empty_list_message(&inv), Some("No items match your search."));
        ui.search_text.clear();
        ui.source_filter = SourceFilter::Snap;
        ui.rebuild_filtered(&inv);
        assert!(ui.empty_list_message(&inv).is_some());
    }

    #[test]
    fn details_package_fact_has_no_doubled_word() {
        let inv = inv_with(&[("xterm", "")]);
        assert_eq!(package_fact(&inv.programs[0]), "Package: p0");
        let mut p = inv.programs[0].clone();
        p.packages.push("p9".into());
        assert_eq!(package_fact(&p), "Packages: p0, p9");
        p.system = true;
        assert_eq!(package_fact(&p), "System component: package p0, p9");
    }
}
