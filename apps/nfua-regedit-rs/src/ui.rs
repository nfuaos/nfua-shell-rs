//! Pixel-perfect 200% HiDPI UI state, palette, layout, hit-testing, and offscreen
//! `ShmSurface` rendering for `nfua-regedit-rs`.

use crate::icons;
use crate::registry::{self, KeyPath, Registry};
use nfua_common_rs::scrollbar::clamp_len;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode, ThemeSnapshot};
use std::collections::{BTreeMap, BTreeSet};

pub const MENUBAR_ITEMS: &[&str] = &["File", "Edit", "View", "Favorites", "Help"];
pub const DEFAULT_NAME: &str = "(Default)";

/// Alt+letter opens a menubar menu: File, Edit, View, F(a)vorites, Help (the classic access keys).
pub fn menubar_mnemonic(base_ks: u32) -> Option<usize> {
    match base_ks | 0x20 {
        0x66 => Some(0),
        0x65 => Some(1),
        0x76 => Some(2),
        0x61 => Some(3),
        0x68 => Some(4),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub light: bool,
    pub window: (u8, u8, u8),
    pub tree: (u8, u8, u8),
    pub table: (u8, u8, u8),
    pub table_text: (u8, u8, u8),
    pub text: (u8, u8, u8),
    pub text_dim: (u8, u8, u8),
    pub chevron: (u8, u8, u8),
    pub line: (u8, u8, u8),
    pub border: (u8, u8, u8),
    pub header_line: (u8, u8, u8),
    pub row_sel: (u8, u8, u8),
    pub row_sel_text: (u8, u8, u8),
    pub selected_inactive: (u8, u8, u8),
    pub hover: (u8, u8, u8),
    pub hover_list: (u8, u8, u8),
    pub address: (u8, u8, u8),
    pub status: (u8, u8, u8),
    pub accent: (u8, u8, u8),
    pub on_accent: (u8, u8, u8),
    pub dialog: (u8, u8, u8),
    pub field: (u8, u8, u8),
    pub field_text: (u8, u8, u8),
    pub field_border: (u8, u8, u8),
    pub btn: (u8, u8, u8),
    pub btn_hover: (u8, u8, u8),
    pub btn_border: (u8, u8, u8),
    pub btn_disabled_text: (u8, u8, u8),
    pub scroll_bg: (u8, u8, u8),
    pub scroll_thumb: (u8, u8, u8),
    pub danger_text: (u8, u8, u8),
    pub danger_band: (u8, u8, u8),
}

impl Palette {
    pub fn from_theme(snap: &ThemeSnapshot, override_light: Option<bool>) -> Self {
        let light = override_light.unwrap_or(snap.apps_mode == ThemeMode::Light);
        let raw = theme::hex_to_rgb(&snap.accent).unwrap_or((0x00, 0x78, 0xd7));
        let window = if light { (0xf0, 0xf0, 0xf0) } else { (0x20, 0x20, 0x20) };
        let accent = theme::ensure_visible_on_bg(raw, window, 3.5);
        let on_accent = theme::contrast_ink(accent);
        if light {
            Self {
                light: true,
                window: (0xf0, 0xf0, 0xf0),
                tree: (0xff, 0xff, 0xff),
                table: (0xff, 0xff, 0xff),
                table_text: (0x00, 0x00, 0x00),
                text: (0x00, 0x00, 0x00),
                text_dim: (0x55, 0x55, 0x55),
                chevron: (0x5f, 0x5f, 0x5f),
                line: (0xd0, 0xd0, 0xd0),
                border: (0xc8, 0xc8, 0xc8),
                header_line: (0xd7, 0xd7, 0xd7),
                row_sel: (0xcc, 0xe8, 0xff),
                row_sel_text: (0x00, 0x00, 0x00),
                selected_inactive: (0xe5, 0xe5, 0xe5),
                hover: (0xe5, 0xf3, 0xff),
                hover_list: (0xe5, 0xf3, 0xff),
                address: (0xff, 0xff, 0xff),
                status: (0xf0, 0xf0, 0xf0),
                accent,
                on_accent,
                dialog: (0xf0, 0xf0, 0xf0),
                field: (0xff, 0xff, 0xff),
                field_text: (0x00, 0x00, 0x00),
                field_border: (0xab, 0xab, 0xab),
                btn: (0xe1, 0xe1, 0xe1),
                btn_hover: (0xe5, 0xf1, 0xfb),
                btn_border: (0xad, 0xad, 0xad),
                btn_disabled_text: (0x88, 0x88, 0x88),
                scroll_bg: (0xf0, 0xf0, 0xf0),
                scroll_thumb: (0xcd, 0xcd, 0xcd),
                danger_text: (0xc4, 0x2b, 0x1c),
                danger_band: (0xc4, 0x2b, 0x1c),
            }
        } else {
            Self {
                light: false,
                window: (0x20, 0x20, 0x20),
                tree: (0x19, 0x19, 0x19),
                table: (0x19, 0x19, 0x19),
                table_text: (0xff, 0xff, 0xff),
                text: (0xff, 0xff, 0xff),
                text_dim: (0xb0, 0xb0, 0xb0),
                chevron: (0xb8, 0xb8, 0xb8),
                line: (0x3d, 0x3d, 0x3d),
                border: (0x3d, 0x3d, 0x3d),
                header_line: (0x63, 0x63, 0x63),
                row_sel: accent,
                row_sel_text: on_accent,
                selected_inactive: (0x38, 0x38, 0x38),
                hover: (0x38, 0x38, 0x38),
                hover_list: (0x2d, 0x2d, 0x2d),
                address: (0x2b, 0x2b, 0x2b),
                status: (0x2b, 0x2b, 0x2b),
                accent,
                on_accent,
                dialog: (0x20, 0x20, 0x20),
                field: (0x2b, 0x2b, 0x2b),
                field_text: (0xff, 0xff, 0xff),
                field_border: (0x55, 0x55, 0x55),
                btn: (0x33, 0x33, 0x33),
                btn_hover: (0x3e, 0x3e, 0x3e),
                btn_border: (0x55, 0x55, 0x55),
                btn_disabled_text: (0x77, 0x77, 0x77),
                scroll_bg: (0x20, 0x20, 0x20),
                scroll_thumb: (0x4d, 0x4d, 0x4d),
                danger_text: (0xff, 0x99, 0xa4),
                danger_band: (0xc4, 0x2b, 0x1c),
            }
        }
    }
}

/// Reusable single-line text input state (cursor, selection, UTF-8 char index safe).
#[derive(Debug, Clone, Default)]
pub struct TextInput {
    pub text: String,
    pub cursor: usize, // char index
    pub anchor: usize, // char index
}

impl TextInput {
    pub fn new(text: impl Into<String>) -> Self {
        let s = text.into();
        let len = s.chars().count();
        Self {
            text: s,
            cursor: len,
            anchor: len,
        }
    }

    pub fn set_text(&mut self, s: impl Into<String>) {
        self.text = s.into();
        let len = self.text.chars().count();
        self.cursor = len;
        self.anchor = len;
    }

    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.cursor = self.text.chars().count();
    }

    pub fn selection_range(&self) -> (usize, usize) {
        if self.anchor <= self.cursor {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }

    pub fn has_selection(&self) -> bool {
        self.anchor != self.cursor
    }

    fn char_to_byte(&self, ci: usize) -> usize {
        self.text
            .char_indices()
            .nth(ci)
            .map(|(b, _)| b)
            .unwrap_or(self.text.len())
    }

    pub fn selected_text(&self) -> String {
        let (a, b) = self.selection_range();
        let ba = self.char_to_byte(a);
        let bb = self.char_to_byte(b);
        self.text[ba..bb].to_string()
    }

    pub fn delete_selection(&mut self) -> bool {
        if !self.has_selection() {
            return false;
        }
        let (a, b) = self.selection_range();
        let ba = self.char_to_byte(a);
        let bb = self.char_to_byte(b);
        self.text.replace_range(ba..bb, "");
        self.cursor = a;
        self.anchor = a;
        true
    }

    pub fn insert_str(&mut self, s: &str) {
        self.delete_selection();
        let b = self.char_to_byte(self.cursor);
        self.text.insert_str(b, s);
        let added = s.chars().count();
        self.cursor += added;
        self.anchor = self.cursor;
    }

    pub fn backspace(&mut self) {
        if self.delete_selection() {
            return;
        }
        if self.cursor > 0 {
            let start = self.char_to_byte(self.cursor - 1);
            let end = self.char_to_byte(self.cursor);
            self.text.replace_range(start..end, "");
            self.cursor -= 1;
            self.anchor = self.cursor;
        }
    }

    pub fn delete_forward(&mut self) {
        if self.delete_selection() {
            return;
        }
        let len = self.text.chars().count();
        if self.cursor < len {
            let start = self.char_to_byte(self.cursor);
            let end = self.char_to_byte(self.cursor + 1);
            self.text.replace_range(start..end, "");
        }
    }

    pub fn move_left(&mut self, extend: bool) {
        if !extend && self.has_selection() {
            let (a, _) = self.selection_range();
            self.cursor = a;
            self.anchor = a;
            return;
        }
        if self.cursor > 0 {
            self.cursor -= 1;
        }
        if !extend {
            self.anchor = self.cursor;
        }
    }

    pub fn move_right(&mut self, extend: bool) {
        let len = self.text.chars().count();
        if !extend && self.has_selection() {
            let (_, b) = self.selection_range();
            self.cursor = b;
            self.anchor = b;
            return;
        }
        if self.cursor < len {
            self.cursor += 1;
        }
        if !extend {
            self.anchor = self.cursor;
        }
    }

    pub fn move_home(&mut self, extend: bool) {
        self.cursor = 0;
        if !extend {
            self.anchor = 0;
        }
    }

    pub fn move_end(&mut self, extend: bool) {
        self.cursor = self.text.chars().count();
        if !extend {
            self.anchor = self.cursor;
        }
    }
}

/// Draw a single-line text input box onto `ShmSurface`.
#[allow(clippy::too_many_arguments)]
pub fn draw_text_input(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    rect: (i32, i32, i32, i32),
    input: &TextInput,
    focused: bool,
    readonly: bool,
    border_override: Option<(u8, u8, u8)>,
    scale: f32,
    pal: &Palette,
) {
    let (x, y, w, h) = rect;
    let px1 = scale.round().max(1.0) as i32;
    let pad_x = (5.0 * scale).round() as i32;
    let bg = pal.field;
    let border = border_override.unwrap_or(if focused { pal.accent } else { pal.field_border });
    surf.fill_rect(x, y, w, h, bg);
    surf.stroke_rect(x, y, w, h, px1, border);

    let fg = if readonly { pal.text_dim } else { pal.field_text };
    let font_px = 12.0;
    let (asc, _desc, lh) = text_eng.line_metrics(font_px, scale, FontRole::UiRegular);
    let baseline = y + (h - lh) / 2 + asc;
    let inner_w = (w - pad_x * 2).max(1);
    let clip_r = x + w - pad_x;

    // Compute horizontal scroll offset so cursor stays visible
    let cursor_byte = input.char_to_byte(input.cursor);
    let cursor_px = text_eng.measure_width(&input.text[..cursor_byte], font_px, scale, FontRole::UiRegular);
    let scroll_x = if cursor_px > inner_w - (4.0 * scale) as i32 {
        cursor_px - inner_w + (8.0 * scale) as i32
    } else {
        0
    };
    let draw_x = x + pad_x - scroll_x;

    // Selection highlight
    if focused && input.has_selection() {
        let (a, b) = input.selection_range();
        let ba = input.char_to_byte(a);
        let bb = input.char_to_byte(b);
        let x0 = (draw_x + text_eng.measure_width(&input.text[..ba], font_px, scale, FontRole::UiRegular))
            .max(x + px1);
        let x1 = (draw_x + text_eng.measure_width(&input.text[..bb], font_px, scale, FontRole::UiRegular))
            .min(x + w - px1);
        if x1 > x0 {
            let sy = y + px1 * 2;
            let sh = (h - px1 * 4).max(1);
            surf.fill_rect(x0, sy, x1 - x0, sh, pal.accent);
        }
    }

    // Clip text to inside field
    let vis_text = if scroll_x == 0 {
        text_eng.elide_right(&input.text, inner_w + (6.0 * scale) as i32, font_px, scale, FontRole::UiRegular)
    } else {
        // Slice from first visible char
        let mut start_b = 0;
        for (bi, _) in input.text.char_indices() {
            let w_pre = text_eng.measure_width(&input.text[..bi], font_px, scale, FontRole::UiRegular);
            if w_pre >= scroll_x {
                start_b = bi;
                break;
            }
        }
        input.text[start_b..].to_string()
    };
    let tx = x + pad_x;
    if focused && input.has_selection() {
        let (a, b) = input.selection_range();
        let ba = input.char_to_byte(a);
        let bb = input.char_to_byte(b);
        if scroll_x == 0 {
            let pre = &input.text[..ba];
            let sel = &input.text[ba..bb];
            let post = &input.text[bb..];
            let mut cx = tx;
            if !pre.is_empty() {
                surf.draw_text(text_eng, cx, baseline, clip_r, pre, font_px, scale, FontRole::UiRegular, fg);
                cx += text_eng.measure_width(pre, font_px, scale, FontRole::UiRegular);
            }
            if !sel.is_empty() {
                surf.draw_text(
                    text_eng,
                    cx,
                    baseline,
                    clip_r,
                    sel,
                    font_px,
                    scale,
                    FontRole::UiRegular,
                    pal.on_accent,
                );
                cx += text_eng.measure_width(sel, font_px, scale, FontRole::UiRegular);
            }
            if !post.is_empty() {
                surf.draw_text(text_eng, cx, baseline, clip_r, post, font_px, scale, FontRole::UiRegular, fg);
            }
        } else {
            surf.draw_text(text_eng, tx, baseline, clip_r, &vis_text, font_px, scale, FontRole::UiRegular, fg);
        }
    } else {
        surf.draw_text(text_eng, tx, baseline, clip_r, &vis_text, font_px, scale, FontRole::UiRegular, fg);
    }

    // Caret
    if focused && !readonly {
        // `.max(lo)`: a field narrower than its padding (tiny window) must not panic in clamp.
        let cx = (draw_x + cursor_px).clamp(x + pad_x, (x + w - pad_x).max(x + pad_x));
        let cy = y + (3.0 * scale).round() as i32;
        let ch = (h - (6.0 * scale).round() as i32).max(2);
        surf.fill_rect(cx, cy, px1, ch, pal.field_text);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneFocus {
    Tree,
    Values,
    Address,
}

#[derive(Debug, Clone)]
pub struct TreeRow {
    pub path: KeyPath,
    pub label: String,
    pub depth: usize,
    pub has_children: bool,
    pub is_expanded: bool,
}

#[derive(Debug, Clone)]
pub struct ValueRow {
    /// `None` for `(Default)`, `Some(name)` for real values.
    pub name: Option<String>,
    pub display_name: String,
    pub reg_type: String,
    pub data_text: String,
    pub is_numeric: bool,
}

#[derive(Debug, Clone)]
pub struct FindOptions {
    pub text: String,
    pub keys: bool,
    pub values: bool,
    pub data: bool,
    pub whole: bool,
}

impl Default for FindOptions {
    fn default() -> Self {
        Self {
            text: String::new(),
            keys: true,
            values: true,
            data: true,
            whole: false,
        }
    }
}

#[derive(Debug, Clone)]
pub enum InlineRename {
    Key { path: KeyPath, input: TextInput },
    Value { path: KeyPath, old_name: String, row_idx: usize, input: TextInput },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragMode {
    None,
    Splitter,
    Col0,
    Col1,
    TreeScroll { grab_offset: i32 },
    ValsScroll { grab_offset: i32 },
}

pub struct UiState {
    pub expanded: BTreeSet<KeyPath>,
    pub tree_rows: Vec<TreeRow>,
    pub selected_path: KeyPath,
    pub tree_scroll_y: i32, // pixels
    pub tree_hover: Option<usize>,

    pub value_rows: Vec<ValueRow>,
    pub selected_vals: BTreeSet<usize>,
    pub active_val: Option<usize>,
    pub vals_scroll_y: i32, // pixels
    pub vals_hover: Option<usize>,

    pub focus: PaneFocus,
    pub address_input: TextInput,
    pub inline_rename: Option<InlineRename>,

    pub splitter_logical: i32, // default 260
    pub col_widths_logical: [i32; 2], // default [200, 120]
    pub show_address_bar: bool,
    pub show_status_bar: bool,
    pub favorites: BTreeMap<String, String>,
    pub find_opts: FindOptions,
    pub status_text: String,
    pub status_extra: Option<String>,

    pub hovered_menu: Option<usize>,
    pub active_menu: Option<usize>,
    pub drag: DragMode,
}

impl UiState {
    pub fn new() -> Self {
        let mut expanded = BTreeSet::new();
        expanded.insert(Vec::new()); // Computer root expanded
        Self {
            expanded,
            tree_rows: Vec::new(),
            selected_path: Vec::new(),
            tree_scroll_y: 0,
            tree_hover: None,
            value_rows: Vec::new(),
            selected_vals: BTreeSet::new(),
            active_val: None,
            vals_scroll_y: 0,
            vals_hover: None,
            focus: PaneFocus::Tree,
            address_input: TextInput::new(registry::COMPUTER),
            inline_rename: None,
            splitter_logical: 260,
            col_widths_logical: [200, 120],
            show_address_bar: true,
            show_status_bar: true,
            favorites: BTreeMap::new(),
            find_opts: FindOptions::default(),
            status_text: registry::COMPUTER.to_string(),
            status_extra: None,
            hovered_menu: None,
            active_menu: None,
            drag: DragMode::None,
        }
    }

    pub fn rebuild_tree(&mut self, reg: &mut Registry) {
        self.tree_rows.clear();
        let root_expanded = self.expanded.contains(&Vec::new());
        self.tree_rows.push(TreeRow {
            path: Vec::new(),
            label: registry::COMPUTER.to_string(),
            depth: 0,
            has_children: true,
            is_expanded: root_expanded,
        });
        if root_expanded {
            self.push_children(reg, &[], 1);
        }
    }

    fn push_children(&mut self, reg: &mut Registry, parent: &[String], depth: usize) {
        let kids = reg.keys(parent);
        for name in kids {
            let mut p = parent.to_vec();
            p.push(name.clone());
            let is_expanded = self.expanded.contains(&p);
            let has_children = reg.has_children(&p);
            self.tree_rows.push(TreeRow {
                path: p.clone(),
                label: name,
                depth,
                has_children,
                is_expanded,
            });
            if is_expanded && has_children {
                self.push_children(reg, &p, depth + 1);
            }
        }
    }

    pub fn fill_values(&mut self, reg: &mut Registry, select_name: Option<&str>) {
        self.value_rows.clear();
        self.selected_vals.clear();
        self.active_val = None;
        self.vals_scroll_y = 0;

        if !self.selected_path.is_empty() {
            self.value_rows.push(ValueRow {
                name: None,
                display_name: DEFAULT_NAME.to_string(),
                reg_type: "REG_SZ".to_string(),
                data_text: "(value not set)".to_string(),
                is_numeric: false,
            });
            let vals = reg.values(&self.selected_path);
            let mut names: Vec<String> = vals.keys().cloned().collect();
            names.sort_by_key(|a| a.to_lowercase());
            for name in names {
                if let Some(v) = vals.get(&name) {
                    let idx = self.value_rows.len();
                    self.value_rows.push(ValueRow {
                        name: Some(name.clone()),
                        display_name: name.clone(),
                        reg_type: v.reg_type(),
                        data_text: v.data_text(),
                        is_numeric: v.is_numeric_icon(),
                    });
                    if select_name == Some(name.as_str()) {
                        self.selected_vals.insert(idx);
                        self.active_val = Some(idx);
                    }
                }
            }
        }
        self.address_input
            .set_text(registry::computer_path_text(&self.selected_path));
        self.update_status(reg, None);
    }

    pub fn update_status(&mut self, reg: &Registry, extra: Option<String>) {
        self.status_extra = extra.clone();
        let mut parts: Vec<String> = Vec::new();
        if let Some(ex) = extra {
            parts.push(ex);
        }
        if let Some(err) = reg.store_error(&self.selected_path) {
            parts.push(err.to_string());
        }
        let note = reg.note(&self.selected_path);
        if !note.is_empty() {
            parts.push(note.to_string());
        }
        if !self.selected_path.is_empty()
            && reg.resolve(&self.selected_path).is_some()
            && reg.readonly_reason(&self.selected_path).is_some()
        {
            parts.push("read-only".to_string());
        }
        let base = registry::computer_path_text(&self.selected_path);
        if parts.is_empty() {
            self.status_text = base;
        } else {
            self.status_text = format!("{base}   \u{2014}  {}", parts.join("; "));
        }
    }

    pub fn select_key(&mut self, reg: &mut Registry, path: KeyPath, select_val: Option<&str>) {
        self.show_key(reg, path, select_val);
    }

    fn show_key(&mut self, reg: &mut Registry, path: KeyPath, select_val: Option<&str>) {
        // Expand all ancestors
        for i in 0..path.len() {
            self.expanded.insert(path[..i].to_vec());
        }
        self.selected_path = path;
        self.rebuild_tree(reg);
        self.fill_values(reg, select_val);
    }

    /// `quiet`: restored by the program, not asked for by the user.
    pub fn go(&mut self, reg: &mut Registry, raw_path: &[String], quiet: bool, val: Option<&str>) -> bool {
        let (found, missing) = reg.find_path(raw_path);
        self.show_key(reg, found, val);
        if let Some(miss) = missing {
            if !quiet {
                self.update_status(reg, Some(format!("Cannot find {miss}")));
            }
            return false;
        }
        true
    }

    pub fn selected_tree_idx(&self) -> Option<usize> {
        self.tree_rows
            .iter()
            .position(|r| r.path == self.selected_path)
    }

    pub fn selected_value_names(&self) -> Vec<String> {
        self.selected_vals
            .iter()
            .filter_map(|&idx| self.value_rows.get(idx).and_then(|r| r.name.clone()))
            .collect()
    }

    /// Collapse `path`. A selection inside the collapsed branch moves up to `path` itself
    /// (like every tree view), otherwise it would sit on a hidden row with its values still shown.
    pub fn collapse(&mut self, reg: &mut Registry, path: &[String]) {
        self.expanded.remove(path);
        if self.selected_path.len() > path.len() && self.selected_path.starts_with(path) {
            self.selected_path = path.to_vec();
            self.fill_values(reg, None);
        }
        self.rebuild_tree(reg);
    }

    /// Scroll both panes so the selected key and the active value are on screen (Find hits).
    pub fn reveal_selection(&mut self, tree_vh: i32, vals_vh: i32, row_h: i32) {
        if let Some(idx) = self.selected_tree_idx() {
            self.ensure_tree_visible(idx, tree_vh, row_h);
        }
        if let Some(idx) = self.active_val {
            self.ensure_val_visible(idx, vals_vh, row_h);
        }
    }

    pub fn ensure_tree_visible(&mut self, idx: usize, viewport_h: i32, row_h: i32) {
        let y0 = idx as i32 * row_h;
        let y1 = y0 + row_h;
        if y0 < self.tree_scroll_y {
            self.tree_scroll_y = y0;
        } else if y1 > self.tree_scroll_y + viewport_h {
            self.tree_scroll_y = (y1 - viewport_h).max(0);
        }
    }

    pub fn ensure_val_visible(&mut self, idx: usize, viewport_h: i32, row_h: i32) {
        let y0 = idx as i32 * row_h;
        let y1 = y0 + row_h;
        if y0 < self.vals_scroll_y {
            self.vals_scroll_y = y0;
        } else if y1 > self.vals_scroll_y + viewport_h {
            self.vals_scroll_y = (y1 - viewport_h).max(0);
        }
    }
}

/// Computed pixel rectangles for the main window.
#[derive(Debug, Clone)]
pub struct MainLayout {
    pub scale: f32,
    pub row_h: i32,
    pub indent: i32,
    pub icon_sz: i32,
    pub scroll_w: i32,

    pub menu_item_rects: Vec<(i32, i32, i32, i32)>,
    pub address_rect: Option<(i32, i32, i32, i32)>,
    pub tree_rect: (i32, i32, i32, i32),
    pub splitter_rect: (i32, i32, i32, i32),
    pub vals_rect: (i32, i32, i32, i32),
    pub vals_header_h: i32,
    pub col0_w: i32,
    pub col1_w: i32,
    pub status_rect: Option<(i32, i32, i32, i32)>,
}

impl MainLayout {
    pub fn compute(
        width: i32,
        height: i32,
        scale: f32,
        state: &UiState,
        text: &mut TextEngine,
    ) -> Self {
        let s = |v: i32| ((v as f32) * scale).round() as i32;
        let menubar_h = s(22);
        let addr_h = s(24);
        let status_h = s(22);
        let split_w = s(4).max(2);
        let row_h = s(19);
        let indent = s(19);
        let icon_sz = s(16);
        let scroll_w = s(17);
        let vals_header_h = s(22);

        let mut menu_item_rects = Vec::with_capacity(MENUBAR_ITEMS.len());
        let mut mx = s(2);
        let pad_x = s(7);
        for &label in MENUBAR_ITEMS {
            let tw = text.measure_width(label, 12.0, scale, FontRole::UiRegular);
            let iw = tw + pad_x * 2;
            menu_item_rects.push((mx, 0, iw, menubar_h));
            mx += iw;
        }

        let mut y = menubar_h;
        let address_rect = if state.show_address_bar {
            let r = (0, y, width, addr_h);
            y += addr_h;
            Some(r)
        } else {
            None
        };
        let bottom_h = if state.show_status_bar { status_h } else { 0 };
        let body_h = (height - y - bottom_h).max(40);
        let status_rect = if state.show_status_bar {
            Some((0, y + body_h, width, status_h))
        } else {
            None
        };

        let min_tree = s(100);
        let max_tree = (width - s(160) - split_w).max(min_tree);
        let tree_w = s(state.splitter_logical).clamp(min_tree, max_tree);
        let tree_rect = (0, y, tree_w, body_h);
        let splitter_rect = (tree_w, y, split_w, body_h);
        let vals_x = tree_w + split_w;
        let vals_w = (width - vals_x).max(40);
        let vals_rect = (vals_x, y, vals_w, body_h);

        let col0_w = s(state.col_widths_logical[0]).clamp(s(60), (vals_w - s(120)).max(s(60)));
        let col1_w = s(state.col_widths_logical[1]).clamp(s(50), (vals_w - col0_w - s(60)).max(s(50)));

        Self {
            scale,
            row_h,
            indent,
            icon_sz,
            scroll_w,
            menu_item_rects,
            address_rect,
            tree_rect,
            splitter_rect,
            vals_rect,
            vals_header_h,
            col0_w,
            col1_w,
            status_rect,
        }
    }

    pub fn tree_content_h(&self, row_count: usize) -> i32 {
        row_count as i32 * self.row_h
    }

    pub fn tree_viewport_h(&self) -> i32 {
        let px1 = self.scale.round().max(1.0) as i32;
        (self.tree_rect.3 - px1 * 2).max(1)
    }

    /// Rows under the pointer: `(menubar item, tree row, value row)`.
    pub fn hover_at(&self, state: &UiState, x: i32, y: i32) -> (Option<usize>, Option<usize>, Option<usize>) {
        let px1 = self.scale.round().max(1.0) as i32;
        let menu = self.menu_item_rects.iter().position(|&r| pt_in(r, x, y));
        let tree = if pt_in(self.tree_rect, x, y) {
            let idx = ((y - (self.tree_rect.1 + px1) + state.tree_scroll_y) / self.row_h) as usize;
            (idx < state.tree_rows.len()).then_some(idx)
        } else {
            None
        };
        let body_top = self.vals_rect.1 + px1 + self.vals_header_h;
        let vals = if pt_in(self.vals_rect, x, y) && y >= body_top {
            let idx = ((y - body_top + state.vals_scroll_y) / self.row_h) as usize;
            (idx < state.value_rows.len()).then_some(idx)
        } else {
            None
        };
        (menu, tree, vals)
    }

    pub fn vals_content_h(&self, row_count: usize) -> i32 {
        row_count as i32 * self.row_h
    }

    pub fn vals_viewport_h(&self) -> i32 {
        let px1 = self.scale.round().max(1.0) as i32;
        (self.vals_rect.3 - self.vals_header_h - px1 * 2).max(1)
    }

    /// Return `(track_rect, thumb_rect)` for a vertical scrollbar if needed.
    pub fn scrollbar_rects(
        &self,
        pane_rect: (i32, i32, i32, i32),
        top_offset: i32,
        content_h: i32,
        scroll_y: i32,
    ) -> Option<((i32, i32, i32, i32), (i32, i32, i32, i32))> {
        let px1 = self.scale.round().max(1.0) as i32;
        let vh = pane_rect.3 - top_offset - px1 * 2;
        if content_h <= vh || vh <= 8 {
            return None;
        }
        let tx = pane_rect.0 + pane_rect.2 - px1 - self.scroll_w;
        let ty = pane_rect.1 + px1 + top_offset;
        let track = (tx, ty, self.scroll_w, vh);
        let min_thumb = ((24.0 * self.scale).round() as i32).min(vh);
        let thumb_h = clamp_len((vh as f64 * vh as f64 / content_h as f64).round() as i32, min_thumb, vh);
        let max_scroll = (content_h - vh).max(1);
        let ratio = (scroll_y.clamp(0, max_scroll) as f64) / (max_scroll as f64);
        let thumb_y = ty + ((vh - thumb_h) as f64 * ratio).round() as i32;
        let thumb = (tx, thumb_y, self.scroll_w, thumb_h);
        Some((track, thumb))
    }
}

pub fn pt_in(rect: (i32, i32, i32, i32), x: i32, y: i32) -> bool {
    x >= rect.0 && y >= rect.1 && x < rect.0 + rect.2 && y < rect.1 + rect.3
}

/// Render the entire Registry Editor window atomically into `surf` (zero flicker!).
pub fn render_main_window(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    state: &UiState,
    layout: &MainLayout,
    pal: &Palette,
) {
    let scale = layout.scale;
    let px1 = scale.round().max(1.0) as i32;
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let (asc, _desc, lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);

    // 1. Background (covers menubar + splitter handle)
    surf.clear(pal.window);

    // 2. Menubar
    for (idx, (&label, &rect)) in MENUBAR_ITEMS
        .iter()
        .zip(layout.menu_item_rects.iter())
        .enumerate()
    {
        if state.active_menu == Some(idx) {
            surf.fill_rect(rect.0, rect.1, rect.2, rect.3, pal.hover_list);
        } else if state.hovered_menu == Some(idx) {
            surf.fill_rect(rect.0, rect.1, rect.2, rect.3, pal.hover);
        }
        let tx = rect.0 + s(7);
        let ty = rect.1 + (rect.3 - lh) / 2 + asc;
        surf.draw_text(text, tx, ty, rect.0 + rect.2, label, 12.0, scale, FontRole::UiRegular, pal.text);
    }

    // 3. Address Bar
    if let Some((ax, ay, aw, ah)) = layout.address_rect {
        surf.fill_rect(ax, ay, aw, ah, pal.address);
        surf.fill_rect(ax, ay, aw, px1, pal.line);
        surf.fill_rect(ax, ay + ah - px1, aw, px1, pal.line);
        if state.focus == PaneFocus::Address {
            draw_text_input(
                surf,
                text,
                (ax, ay, aw, ah),
                &state.address_input,
                true,
                false,
                Some(pal.accent),
                scale,
                pal,
            );
        } else {
            let pad = s(6);
            let elided = text.elide_right(&state.address_input.text, (aw - pad * 2).max(1), 12.0, scale, FontRole::UiRegular);
            let ty = ay + (ah - lh) / 2 + asc;
            surf.draw_text(text, ax + pad, ty, ax + aw - pad, &elided, 12.0, scale, FontRole::UiRegular, pal.text);
        }
    }

    // 4. Left Pane: Key Tree
    {
        let (tx, ty, tw, th) = layout.tree_rect;
        surf.fill_rect(tx, ty, tw, th, pal.tree);
        let tree_sb = layout.scrollbar_rects(
            layout.tree_rect,
            0,
            layout.tree_content_h(state.tree_rows.len()),
            state.tree_scroll_y,
        );
        let usable_w = tw - px1 * 2 - if tree_sb.is_some() { layout.scroll_w } else { 0 };
        let clip_top = ty + px1;
        let clip_bot = ty + th - px1;
        let first_idx = (state.tree_scroll_y / layout.row_h).max(0) as usize;
        let visible_rows = ((clip_bot - clip_top) / layout.row_h + 2) as usize;
        let end_idx = (first_idx + visible_rows).min(state.tree_rows.len());

        for idx in first_idx..end_idx {
            let row = &state.tree_rows[idx];
            let ry = clip_top + idx as i32 * layout.row_h - state.tree_scroll_y;
            if ry + layout.row_h <= clip_top || ry >= clip_bot {
                continue;
            }
            let row_clip_y0 = ry.max(clip_top);
            let row_clip_y1 = (ry + layout.row_h).min(clip_bot);
            let row_clip_h = row_clip_y1 - row_clip_y0;
            if row_clip_h <= 0 {
                continue;
            }

            let is_sel = row.path == state.selected_path;
            let is_hover = state.tree_hover == Some(idx);
            let indent_x = tx + px1 + s(2) + (row.depth as i32) * layout.indent;
            let icon_x = indent_x + layout.indent;
            let label_x = icon_x + layout.icon_sz + s(4);

            // Selection / hover bar starts at icon_x (`show-decoration-selected: 0`!)
            let bar_x = icon_x.saturating_sub(s(2)).max(tx + px1);
            let bar_w = (tx + px1 + usable_w - bar_x).max(0);
            let fg = if is_sel {
                let bg = if state.focus == PaneFocus::Tree {
                    pal.row_sel
                } else {
                    pal.selected_inactive
                };
                surf.fill_rect(bar_x, row_clip_y0, bar_w, row_clip_h, bg);
                if state.focus == PaneFocus::Tree {
                    pal.row_sel_text
                } else {
                    pal.table_text
                }
            } else {
                if is_hover {
                    surf.fill_rect(bar_x, row_clip_y0, bar_w, row_clip_h, pal.hover_list);
                }
                pal.table_text
            };

            // Only draw icon/chevron/text if row is mostly inside clip
            if ry >= clip_top - s(2) && ry + layout.row_h <= clip_bot + s(4) {
                let icon_y = ry + (layout.row_h - layout.icon_sz) / 2;
                if row.has_children {
                    icons::draw_branch_chevron(
                        surf,
                        indent_x,
                        icon_y,
                        layout.icon_sz,
                        row.is_expanded,
                        pal.chevron,
                    );
                }
                if row.path.is_empty() {
                    icons::draw_computer_icon(surf, icon_x, icon_y, layout.icon_sz);
                } else {
                    icons::draw_folder_icon(surf, icon_x, icon_y, layout.icon_sz, is_sel);
                }

                // Inline rename overlay or text label
                if let Some(InlineRename::Key {
                    path: ref rpath,
                    ref input,
                }) = state.inline_rename
                {
                    if *rpath == row.path {
                        let rw = (tx + px1 + usable_w - label_x - s(2)).max(s(60));
                        draw_text_input(
                            surf,
                            text,
                            (label_x - s(2), ry, rw, layout.row_h),
                            input,
                            true,
                            false,
                            Some(pal.accent),
                            scale,
                            pal,
                        );
                        continue;
                    }
                }
                let avail_w = (tx + px1 + usable_w - label_x - s(4)).max(1);
                let elided = text.elide_right(&row.label, avail_w, 12.0, scale, FontRole::UiRegular);
                let text_y = ry + (layout.row_h - lh) / 2 + asc;
                surf.draw_text(text, label_x, text_y, tx + px1 + usable_w - s(2), &elided, 12.0, scale, FontRole::UiRegular, fg);
            }
        }

        // Clean bottom/top edge clipping over partial rows
        if let Some((track, thumb)) = tree_sb {
            surf.fill_rect(track.0, track.1, track.2, track.3, pal.scroll_bg);
            surf.fill_rect(
                thumb.0 + s(2),
                thumb.1,
                (thumb.2 - s(4)).max(2),
                thumb.3,
                pal.scroll_thumb,
            );
        }
        surf.stroke_rect(tx, ty, tw, th, px1, pal.border);
    }

    // 5. Right Pane: Value List
    {
        let (vx, vy, vw, vh) = layout.vals_rect;
        surf.fill_rect(vx, vy, vw, vh, pal.table);

        // Header row
        let hy = vy + px1;
        let hh = layout.vals_header_h;
        let c0_x = vx + px1;
        let c1_x = c0_x + layout.col0_w;
        let c2_x = c1_x + layout.col1_w;
        let right_edge = vx + vw - px1;

        let hdr_text_y = hy + (hh - lh) / 2 + asc;
        surf.draw_text(text, c0_x + s(4), hdr_text_y, c1_x - s(2), "Name", 12.0, scale, FontRole::UiRegular, pal.text_dim);
        surf.draw_text(text, c1_x + s(4), hdr_text_y, c2_x - s(2), "Type", 12.0, scale, FontRole::UiRegular, pal.text_dim);
        surf.draw_text(text, c2_x + s(4), hdr_text_y, right_edge - s(2), "Data", 12.0, scale, FontRole::UiRegular, pal.text_dim);

        // Column dividers and bottom header line
        surf.fill_rect(c1_x - px1, hy, px1, hh, pal.header_line);
        surf.fill_rect(c2_x - px1, hy, px1, hh, pal.header_line);
        surf.fill_rect(vx + px1, hy + hh - px1, vw - px1 * 2, px1, pal.line);

        // Value rows
        let vals_sb = layout.scrollbar_rects(
            layout.vals_rect,
            hh,
            layout.vals_content_h(state.value_rows.len()),
            state.vals_scroll_y,
        );
        let row_right = right_edge - if vals_sb.is_some() { layout.scroll_w } else { 0 };
        let clip_top = hy + hh;
        let clip_bot = vy + vh - px1;

        let first_idx = (state.vals_scroll_y / layout.row_h).max(0) as usize;
        let visible_rows = ((clip_bot - clip_top) / layout.row_h + 2) as usize;
        let end_idx = (first_idx + visible_rows).min(state.value_rows.len());

        for idx in first_idx..end_idx {
            let row = &state.value_rows[idx];
            let ry = clip_top + idx as i32 * layout.row_h - state.vals_scroll_y;
            if ry + layout.row_h <= clip_top || ry >= clip_bot {
                continue;
            }
            let y0 = ry.max(clip_top);
            let y1 = (ry + layout.row_h).min(clip_bot);
            let rh = y1 - y0;
            if rh <= 0 {
                continue;
            }

            let is_sel = state.selected_vals.contains(&idx);
            let is_hover = state.vals_hover == Some(idx);
            let fg = if is_sel {
                let bg = if state.focus == PaneFocus::Values {
                    pal.row_sel
                } else {
                    pal.selected_inactive
                };
                surf.fill_rect(c0_x, y0, (row_right - c0_x).max(0), rh, bg);
                if state.focus == PaneFocus::Values {
                    pal.row_sel_text
                } else {
                    pal.table_text
                }
            } else {
                if is_hover {
                    surf.fill_rect(c0_x, y0, (row_right - c0_x).max(0), rh, pal.hover_list);
                }
                pal.table_text
            };

            if ry >= clip_top - s(2) && ry + layout.row_h <= clip_bot + s(4) {
                let icon_x = c0_x + s(3);
                let icon_y = ry + (layout.row_h - layout.icon_sz) / 2;
                icons::draw_value_icon(
                    surf,
                    text,
                    icon_x,
                    icon_y,
                    layout.icon_sz,
                    scale,
                    row.is_numeric,
                );

                let text_y = ry + (layout.row_h - lh) / 2 + asc;
                let name_x = icon_x + layout.icon_sz + s(4);
                let name_w = (c1_x - name_x - s(6)).max(1);

                let mut drew_inline = false;
                if let Some(InlineRename::Value {
                    row_idx,
                    ref input,
                    ..
                }) = state.inline_rename
                {
                    if row_idx == idx {
                        draw_text_input(
                            surf,
                            text,
                            (name_x - s(2), ry, name_w + s(4), layout.row_h),
                            input,
                            true,
                            false,
                            Some(pal.accent),
                            scale,
                            pal,
                        );
                        drew_inline = true;
                    }
                }
                if !drew_inline {
                    let el_name =
                        text.elide_right(&row.display_name, name_w, 12.0, scale, FontRole::UiRegular);
                    surf.draw_text(text, name_x, text_y, c1_x - s(2), &el_name, 12.0, scale, FontRole::UiRegular, fg);
                }

                let type_w = (c2_x - c1_x - s(8)).max(1);
                let el_type = text.elide_right(&row.reg_type, type_w, 12.0, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    c1_x + s(4),
                    text_y,
                    c2_x - s(2),
                    &el_type,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    fg,
                );

                let data_w = (row_right - c2_x - s(8)).max(1);
                let el_data = text.elide_right(&row.data_text, data_w, 12.0, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    c2_x + s(4),
                    text_y,
                    row_right - s(2),
                    &el_data,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    fg,
                );
            }
        }

        if let Some((track, thumb)) = vals_sb {
            surf.fill_rect(track.0, track.1, track.2, track.3, pal.scroll_bg);
            surf.fill_rect(
                thumb.0 + s(2),
                thumb.1,
                (thumb.2 - s(4)).max(2),
                thumb.3,
                pal.scroll_thumb,
            );
        }
        surf.stroke_rect(vx, vy, vw, vh, px1, pal.border);
    }

    // 6. Status Bar
    if let Some((sx, sy, sw, sh)) = layout.status_rect {
        surf.fill_rect(sx, sy, sw, sh, pal.status);
        surf.fill_rect(sx, sy, sw, px1, pal.line);
        let pad = s(6);
        let elided = text.elide_right(&state.status_text, (sw - pad * 2).max(1), 12.0, scale, FontRole::UiRegular);
        let ty = sy + (sh - lh) / 2 + asc;
        surf.draw_text(text, sx + pad, ty, sx + sw - pad, &elided, 12.0, scale, FontRole::UiRegular, pal.text);
    }
}

#[cfg(test)]
mod contrast_tests {
    use super::*;

    fn snap(acc: &str) -> ThemeSnapshot {
        ThemeSnapshot {
            apps_mode: ThemeMode::Dark,
            shell_mode: ThemeMode::Dark,
            accent: acc.into(),
            font_smoothing: nfua_common_rs::theme::FontSmoothing::Off,
        }
    }

    /// Pitch-black, pure-white and mid-tone accents must never blend into the window.
    #[test]
    fn accent_stays_visible_and_readable() {
        for light in [false, true] {
            for acc in ["#000000", "#ffffff", "#202020", "#f0f0f0", "#ffff00", "#0078d7"] {
                let p = Palette::from_theme(&snap(acc), Some(light));
                let r = nfua_common_rs::theme::contrast_ratio_rgb(p.accent, p.window);
                assert!(r >= 3.5, "{acc} light={light}: {r:.2}");
                assert_eq!(p.on_accent, nfua_common_rs::theme::contrast_ink(p.accent), "{acc} light={light}");
            }
        }
    }
}

#[cfg(test)]
mod qa_tests {
    use super::*;
    use crate::registry::parse_path;
    use crate::registry::tests::{sandbox, Sandbox};
    use std::fs;

    /// A settings folder with many files (a long tree) and one file with many values.
    fn long_registry() -> (Registry, Sandbox) {
        let (reg, sb) = sandbox("long");
        for i in 0..60 {
            let d = sb.root.join(format!("chan{i:02}"));
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("x.json"), format!("{{\"x\": {i}}}")).unwrap();
        }
        let vals: Vec<String> = (0..80).map(|i| format!("\"v{i:02}\": {i}")).collect();
        fs::write(
            sb.root.join("chan59/deep.json"),
            format!("{{{}}}", vals.join(", ")),
        )
        .unwrap();
        (reg, sb)
    }

    #[test]
    fn collapsing_an_ancestor_moves_the_selection_up_to_it() {
        // Manual QA 2026-12-03: collapsing "Computer" left the selection (and its values and
        // address) on a row that was no longer in the tree.
        let mut reg = Registry::new();
        let mut ui = UiState::new();
        ui.select_key(&mut reg, parse_path("HKCU\\Software"), None);
        assert!(ui.selected_tree_idx().is_some());
        ui.collapse(&mut reg, &[]);
        assert!(ui.selected_path.is_empty(), "{:?}", ui.selected_path);
        assert_eq!(ui.selected_tree_idx(), Some(0));
        assert_eq!(ui.tree_rows.len(), 1);
        assert!(ui.value_rows.is_empty(), "Computer has no values");
        assert_eq!(ui.address_input.text, "Computer");

        // Collapsing the selected key itself or an unrelated key keeps the selection.
        ui.select_key(&mut reg, parse_path("HKCU\\Software"), None);
        let sel = ui.selected_path.clone();
        ui.collapse(&mut reg, &parse_path("HKLM"));
        assert_eq!(ui.selected_path, sel);
        ui.collapse(&mut reg, &sel);
        assert_eq!(ui.selected_path, sel);
        assert!(ui.selected_tree_idx().is_some());
    }

    #[test]
    fn find_hit_reveals_the_key_in_the_tree_and_the_value_in_the_list() {
        // Manual QA 2026-12-03: a value hit scrolled only the value list; the key stayed off-screen.
        let (mut reg, _sb) = long_registry();
        let mut ui = UiState::new();
        let key = parse_path("HKCU\\Software\\NFUA\\chan59\\deep");
        ui.select_key(&mut reg, key, Some("v79"));
        let (row_h, tree_vh, vals_vh) = (38, 38 * 20, 38 * 20);
        ui.reveal_selection(tree_vh, vals_vh, row_h);
        let t = ui.selected_tree_idx().unwrap() as i32 * row_h;
        assert!(t >= ui.tree_scroll_y && t + row_h <= ui.tree_scroll_y + tree_vh, "tree row hidden");
        let v = ui.active_val.unwrap() as i32 * row_h;
        assert!(v >= ui.vals_scroll_y && v + row_h <= ui.vals_scroll_y + vals_vh, "value row hidden");
    }

    #[test]
    fn hover_follows_the_rows_that_scroll_under_the_pointer() {
        // Manual QA 2026-12-03: after a wheel scroll the hover bar stayed on the old row.
        let Some(mut text) = TextEngine::new(None) else { return };
        let (mut reg, _sb) = long_registry();
        let mut ui = UiState::new();
        ui.select_key(&mut reg, parse_path("HKCU\\Software\\NFUA\\chan59\\deep"), None);
        let lay = MainLayout::compute(1720, 1120, 2.0, &ui, &mut text);
        let px1 = 2;
        let x = lay.vals_rect.0 + lay.vals_rect.2 / 2;
        let y = lay.vals_rect.1 + px1 + lay.vals_header_h + lay.row_h * 3 + lay.row_h / 2;
        assert_eq!(lay.hover_at(&ui, x, y).2, Some(3));
        ui.vals_scroll_y = lay.row_h * 5;
        assert_eq!(lay.hover_at(&ui, x, y).2, Some(8));
        // Same for the tree pane.
        let tx = lay.tree_rect.0 + lay.tree_rect.2 / 2;
        let ty = lay.tree_rect.1 + px1 + lay.row_h / 2;
        assert_eq!(lay.hover_at(&ui, tx, ty).1, Some(0));
        ui.tree_scroll_y = lay.row_h * 2;
        assert_eq!(lay.hover_at(&ui, tx, ty).1, Some(2));
        // Menubar.
        let m = lay.menu_item_rects[3];
        assert_eq!(lay.hover_at(&ui, m.0 + 2, m.1 + 2).0, Some(3));
    }

    #[test]
    fn menubar_access_keys() {
        let keys: Vec<Option<usize>> = "fevahx".bytes().map(|b| menubar_mnemonic(b as u32)).collect();
        assert_eq!(keys, vec![Some(0), Some(1), Some(2), Some(3), Some(4), None]);
        assert_eq!(menubar_mnemonic('F' as u32), Some(0));
        assert_eq!(MENUBAR_ITEMS[3], "Favorites");
        assert_eq!(menubar_mnemonic(0xffc0), None); // F3 is not a letter
    }
}
