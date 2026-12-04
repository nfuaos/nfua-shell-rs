//! 1:1 Fonts Folder window (Large icons & Details views, search, navigation, XDND install,
//! hide/show, delete to Recycle Bin, task pane links, details pane, and context menus).

use crate::appconf;
use crate::fontdb::{self, Conflict, Decision, Face, Family};
use crate::fontface::FaceRenderer;
use crate::text_input::{keysym_ascii_lower, TextField, XK_BACKSPACE, XK_DELETE};
use crate::theme_pal::{
    calc_scrollbar, draw_font_tile, draw_glyph_back, draw_glyph_details, draw_glyph_down,
    draw_glyph_forward, draw_glyph_icons, draw_glyph_refresh, draw_glyph_up, draw_scrollbar,
    draw_sort_triangle, smooth_describe, Palette, Rect, ScrollbarGeom,
};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::context_menu::{show_context_menu_with_expose, MenuItem, MenuMark};
use nfua_common_rs::dialogs::{self, AboutInfo, ConfirmOpts};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::shm_surface::{
    ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::window_geom::{self, ZeroFlickerWindow};
use nfua_common_rs::xcursor::CursorKind;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, Window};
use x11rb::rust_connection::RustConnection;

pub const HEADING: &str = "Preview, delete, or show and hide the fonts installed on your computer";
pub const CRUMBS: &[&str] = &["Control Panel", "Appearance and Personalization", "Fonts"];
pub const COLS: &[(&str, f32)] = &[
    ("Name", 220.0),
    ("Font style", 150.0),
    ("Show/hide", 70.0),
    ("Designed for", 160.0),
    ("Category", 70.0),
    ("Designer/foundry", 200.0),
    ("Font embeddability", 110.0),
];

/// Minimum logical widths the Details columns may shrink to (same order as `COLS`).
const COL_MIN: &[f32] = &[140.0, 90.0, 70.0, 90.0, 70.0, 90.0, 90.0];

/// Logical Details column widths for `avail` logical pixels: the `COLS` defaults when they fit,
/// otherwise every column gives up width in proportion to its slack above `COL_MIN`.
pub fn fit_col_widths(avail: f32) -> Vec<f32> {
    let total: f32 = COLS.iter().map(|c| c.1).sum();
    if avail >= total {
        return COLS.iter().map(|c| c.1).collect();
    }
    let slack: f32 = COLS.iter().zip(COL_MIN).map(|(c, m)| c.1 - m).sum();
    let ratio = ((total - avail) / slack).clamp(0.0, 1.0);
    COLS.iter()
        .zip(COL_MIN)
        .map(|(c, m)| (c.1 - (c.1 - m) * ratio).floor())
        .collect()
}

const XK_F1: u32 = 0xffbe;
const XK_F3: u32 = 0xffc0;
const XK_F4: u32 = 0xffc1;
const XK_F5: u32 = 0xffc2;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    Icons,
    Details,
}

impl ViewMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Icons => "icons",
            Self::Details => "details",
        }
    }

    pub fn from_str(s: &str) -> Self {
        if s == "details" {
            Self::Details
        } else {
            Self::Icons
        }
    }
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub family: Family,
    /// `None` at top level (a family entry); `Some(idx)` inside a family (one face).
    pub face_idx: Option<usize>,
}

impl Entry {
    pub fn is_family(&self) -> bool {
        self.face_idx.is_none()
    }

    pub fn faces(&self) -> Vec<&Face> {
        match self.face_idx {
            None => self.family.faces.iter().collect(),
            Some(i) => self.family.faces.get(i).into_iter().collect(),
        }
    }

    pub fn show_face(&self) -> &Face {
        match self.face_idx {
            None => self.family.regular(),
            Some(i) => self
                .family
                .faces
                .get(i)
                .unwrap_or_else(|| self.family.regular()),
        }
    }

    pub fn name(&self) -> String {
        match self.face_idx {
            None => self.family.name.clone(),
            Some(i) => self
                .family
                .faces
                .get(i)
                .map(Face::name)
                .unwrap_or_else(|| self.family.name.clone()),
        }
    }

    pub fn hidden(&self) -> bool {
        match self.face_idx {
            None => self.family.hidden(),
            Some(i) => self
                .family
                .faces
                .get(i)
                .map(|f| f.hidden)
                .unwrap_or(false),
        }
    }

    pub fn stacked(&self) -> bool {
        self.is_family() && self.family.faces.len() > 1
    }
}

#[derive(Debug, Clone)]
pub enum FolderAction {
    OpenViewer(PathBuf, i32),
}

#[derive(Debug, Clone, Default)]
struct FolderLayout {
    back_btn: Rect,
    fwd_btn: Rect,
    down_btn: Rect,
    up_btn: Rect,
    addr_rect: Rect,
    crumb_rects: Vec<Rect>,
    refresh_btn: Rect,
    search_rect: Rect,
    link_rects: Vec<(&'static str, Rect)>,
    cmd_preview: Rect,
    cmd_delete: Rect,
    cmd_hide: Rect,
    view_btn: Rect,
    preview_bar_field: Option<Rect>,
    header_rect: Rect,
    header_cols: Vec<Rect>,
    viewport_rect: Rect,
    grid_cols: usize,
    cell_w: i32,
    cell_h: i32,
    cell_stride_x: i32,
    cell_stride_y: i32,
    row_h: i32,
}

pub struct FontsFolderWin {
    pub win: ZeroFlickerWindow,
    pub surf: ShmSurface,
    pub width: u32,
    pub height: u32,
    pub active: bool,
    pub closed: bool,

    pub view: ViewMode,
    pub level: Option<String>,
    pub history: Vec<(Option<String>, String)>,
    pub future: Vec<(Option<String>, String)>,
    pub faces: Vec<Face>,
    pub fams: HashMap<String, Family>,
    pub entries: Vec<Entry>,
    pub selected: HashSet<usize>,
    pub anchor_sel: Option<usize>,
    pub sort_col: usize,
    pub sort_asc: bool,

    pub search: TextField,
    pub addr_edit: TextField,
    pub addr_editing: bool,
    pub custom_preview_open: bool,
    pub custom_preview: TextField,
    pub notice: String,
    pub refreshes: usize,
    pub drops: usize,
    pub xdnd_hovering: bool,
    pub charmap_cmd: Option<String>,

    pub scroll_y: i32,
    pub content_h: i32,
    pub hover_pos: (i32, i32),
    pub sb_drag_offset: Option<i32>,
    pub last_sb: Option<ScrollbarGeom>,
    layout: FolderLayout,
    row_text_cache: HashMap<String, [String; 7]>,
}

impl FontsFolderWin {
    pub fn open(
        conn: &RustConnection,
        screen_num: usize,
        scale: f32,
        initial_view: ViewMode,
        geom_store: &window_geom::WindowGeomStore,
        event_mask: x11rb::protocol::xproto::EventMask,
    ) -> Result<Self, String> {
        let px = |v: f32| (v * scale).round().max(1.0) as u32;
        let def_w = px(900.0);
        let def_h = px(620.0);
        let min_w = px(640.0);
        let min_h = px(420.0);

        let saved = geom_store
            .load("main", scale)
            .unwrap_or_else(|| window_geom::SavedGeom::new(120, 80, def_w, def_h, false, scale));
        let (x, y, w, h) = window_geom::clamp_to_workarea(
            conn, screen_num, saved.x, saved.y, saved.w, saved.h, min_w, min_h,
        );
        let win = window_geom::create_zero_flicker_window(
            conn, screen_num, x, y, w, h, min_w, min_h, None, event_mask,
        )?;
        window_geom::set_window_title(conn, win.window, "Fonts");
        window_geom::set_wm_class(conn, win.window, "nfua-fontmgr", "nfua-fontmgr");

        let surf = ShmSurface::new(conn);
        let mut folder = Self {
            win,
            surf,
            width: w,
            height: h,
            active: true,
            closed: false,
            view: initial_view,
            level: None,
            history: Vec::new(),
            future: Vec::new(),
            faces: Vec::new(),
            fams: HashMap::new(),
            entries: Vec::new(),
            selected: HashSet::new(),
            anchor_sel: None,
            sort_col: 0,
            sort_asc: true,
            search: TextField::new("Search Fonts", true),
            addr_edit: TextField::new("", false),
            addr_editing: false,
            custom_preview_open: false,
            custom_preview: TextField::new("Type custom preview text...", true),
            notice: String::new(),
            refreshes: 0,
            drops: 0,
            xdnd_hovering: false,
            charmap_cmd: appconf::find_charmap(),
            scroll_y: 0,
            content_h: 0,
            hover_pos: (-1, -1),
            sb_drag_offset: None,
            last_sb: None,
            layout: FolderLayout::default(),
            row_text_cache: HashMap::new(),
        };
        folder.load(conn, None);
        Ok(folder)
    }

    pub fn window_id(&self) -> Window {
        self.win.window
    }

    pub fn load(&mut self, conn: &RustConnection, faces_renderer: Option<&mut FaceRenderer>) {
        let before = self.selected_names();
        self.faces = fontdb::all_faces();
        self.fams = fontdb::build_families(&self.faces);
        self.refreshes += 1;
        self.row_text_cache.clear();
        if let Some(ref lv) = self.level {
            if !self.fams.contains_key(lv) {
                self.level = None;
            }
        }
        self.rebuild_entries(conn, faces_renderer);
        if !before.is_empty() {
            self.select_names(&before);
        }
    }

    pub fn set_view(&mut self, conn: &RustConnection, mode: ViewMode, save: bool) {
        if self.view == mode {
            return;
        }
        let before = self.selected_names();
        self.view = mode;
        self.scroll_y = 0;
        self.rebuild_entries(conn, None);
        self.select_names(&before);
        if save {
            appconf::save_view_option(mode.as_str());
        }
    }

    fn rebuild_entries(
        &mut self,
        conn: &RustConnection,
        mut face_renderer: Option<&mut FaceRenderer>,
    ) {
        let mut raw: Vec<Entry> = match &self.level {
            None => fontdb::sorted_families(&self.fams)
                .into_iter()
                .map(|fam| Entry {
                    family: fam,
                    face_idx: None,
                })
                .collect(),
            Some(lv) => match self.fams.get(lv) {
                Some(fam) => (0..fam.faces.len())
                    .map(|i| Entry {
                        family: fam.clone(),
                        face_idx: Some(i),
                    })
                    .collect(),
                None => Vec::new(),
            },
        };

        let query = self.search.text.trim().to_lowercase();
        if !query.is_empty() {
            let words: Vec<&str> = query.split_whitespace().collect();
            raw.retain(|e| {
                let mut hay = e.name().to_lowercase();
                if e.is_family() {
                    for f in &e.family.faces {
                        hay.push(' ');
                        hay.push_str(&f.name().to_lowercase());
                    }
                }
                words.iter().all(|w| hay.contains(w))
            });
        }

        if self.level.is_none() {
            if self.view == ViewMode::Details && self.sort_col > 0 {
                let col = self.sort_col;
                let asc = self.sort_asc;
                let mut keyed: Vec<(String, Entry)> = raw
                    .into_iter()
                    .map(|e| {
                        let cols = self.entry_texts(&e, face_renderer.as_deref_mut());
                        (cols[col].to_lowercase(), e)
                    })
                    .collect();
                keyed.sort_by(|a, b| {
                    let ord = a.0.cmp(&b.0);
                    if asc { ord } else { ord.reverse() }
                });
                raw = keyed.into_iter().map(|(_, e)| e).collect();
            } else {
                let asc = if self.view == ViewMode::Details {
                    self.sort_asc
                } else {
                    true
                };
                raw.sort_by(|a, b| {
                    let ord = a.name().to_lowercase().cmp(&b.name().to_lowercase());
                    if asc { ord } else { ord.reverse() }
                });
            }
        }

        self.entries = raw;
        self.selected.clear();
        self.anchor_sel = None;
        let title = self.level.as_deref().unwrap_or("Fonts");
        window_geom::set_window_title(conn, self.win.window, title);
    }

    fn entry_texts(&mut self, e: &Entry, faces: Option<&mut FaceRenderer>) -> [String; 7] {
        let key = format!("{}|{}|{}", e.name(), e.is_family(), e.hidden());
        if let Some(hit) = self.row_text_cache.get(&key) {
            return hit.clone();
        }
        let f = e.show_face();
        let info = fontdb::font_info(&f.file, f.index);
        let style = if e.is_family() {
            let mut uniq = Vec::new();
            for x in &e.family.faces {
                if !uniq.contains(&x.style) {
                    uniq.push(x.style.clone());
                }
            }
            uniq.join("; ")
        } else {
            f.style.clone()
        };
        let show = if e.hidden() { "Hide" } else { "Show" }.to_string();
        let has_faces = faces.is_some();
        let designed = match faces {
            Some(fr) => fr.designed_for(&f.file, f.index),
            None => String::new(),
        };
        let cols = [
            e.name(),
            style,
            show,
            designed,
            fontdb::category(f).to_string(),
            fontdb::designer(f, Some(&info)),
            info.embedding,
        ];
        if has_faces {
            self.row_text_cache.insert(key, cols.clone());
        }
        cols
    }

    pub fn selected_indices(&self) -> Vec<usize> {
        let mut v: Vec<usize> = self
            .selected
            .iter()
            .copied()
            .filter(|&i| i < self.entries.len())
            .collect();
        v.sort_unstable();
        v
    }

    pub fn selected_names(&self) -> Vec<String> {
        self.selected_indices()
            .into_iter()
            .map(|i| self.entries[i].name())
            .collect()
    }

    pub fn select_names(&mut self, names: &[String]) {
        self.selected.clear();
        let mut first = None;
        for (i, e) in self.entries.iter().enumerate() {
            let en = e.name();
            if names.iter().any(|n| n == &en) {
                self.selected.insert(i);
                if first.is_none() {
                    first = Some(i);
                }
            }
        }
        self.anchor_sel = first;
        if let Some(idx) = first {
            self.ensure_index_visible(idx);
        }
    }

    pub fn select_index(&mut self, idx: usize) {
        if idx < self.entries.len() {
            self.selected.clear();
            self.selected.insert(idx);
            self.anchor_sel = Some(idx);
        }
    }

    fn all_selected_hidden(&self) -> bool {
        let sel = self.selected_indices();
        !sel.is_empty() && sel.iter().all(|&i| self.entries[i].hidden())
    }

    fn crumbs(&self) -> Vec<String> {
        let mut c: Vec<String> = CRUMBS.iter().map(|s| (*s).to_string()).collect();
        if let Some(ref lv) = self.level {
            c.push(lv.clone());
        }
        c
    }

    fn addr_path(&self) -> String {
        self.crumbs().join("\\")
    }

    fn recent_places(&self) -> Vec<Option<String>> {
        let mut out: Vec<Option<String>> = Vec::new();
        for (lv, _) in self.history.iter().rev().chain(self.future.iter()) {
            if *lv != self.level
                && !out.contains(lv)
                && (lv.is_none() || lv.as_ref().is_some_and(|n| self.fams.contains_key(n)))
            {
                out.push(lv.clone());
            }
        }
        out
    }

    fn enter_family(&mut self, conn: &RustConnection, name: &str) {
        if !self.fams.contains_key(name) {
            return;
        }
        self.history.push((self.level.clone(), self.search.text.clone()));
        self.future.clear();
        self.level = Some(name.to_string());
        self.search.clear();
        self.scroll_y = 0;
        self.rebuild_entries(conn, None);
    }

    fn navigate_to(&mut self, conn: &RustConnection, target: Option<String>) -> bool {
        if let Some(ref lv) = target {
            if !self.fams.contains_key(lv) {
                return false;
            }
        }
        if target == self.level && self.search.text.is_empty() {
            return true;
        }
        let was = self.level.clone();
        self.history.push((self.level.clone(), self.search.text.clone()));
        self.future.clear();
        self.level = target.clone();
        self.search.clear();
        self.scroll_y = 0;
        self.rebuild_entries(conn, None);
        if target.is_none() {
            if let Some(prev) = was {
                self.select_names(&[prev]);
            }
        }
        true
    }

    fn go_back(&mut self, conn: &RustConnection) {
        let Some((lv, q)) = self.history.pop() else {
            return;
        };
        self.future.push((self.level.clone(), self.search.text.clone()));
        self.level = lv.filter(|n| self.fams.contains_key(n));
        self.search.set_text(q);
        self.scroll_y = 0;
        self.rebuild_entries(conn, None);
    }

    fn go_forward(&mut self, conn: &RustConnection) {
        let Some((lv, q)) = self.future.pop() else {
            return;
        };
        self.history.push((self.level.clone(), self.search.text.clone()));
        self.level = lv.filter(|n| self.fams.contains_key(n));
        self.search.set_text(q);
        self.scroll_y = 0;
        self.rebuild_entries(conn, None);
    }

    fn go_up(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        text_eng: &mut TextEngine,
        pal: &Palette,
        scale: f32,
    ) {
        if self.level.is_none() {
            self.launch_or_say(
                conn,
                screen_num,
                text_eng,
                pal,
                scale,
                &["nfua-settings", "--control", "appearance"],
                "Control Panel",
            );
            return;
        }
        let was = self.level.clone();
        self.history.push((self.level.clone(), self.search.text.clone()));
        self.future.clear();
        self.level = None;
        self.search.clear();
        self.scroll_y = 0;
        self.rebuild_entries(conn, None);
        if let Some(prev) = was {
            self.select_names(&[prev]);
        }
    }

    fn start_addr_edit(&mut self) {
        self.addr_edit.set_text(self.addr_path());
        self.addr_edit.select_all();
        self.addr_edit.focused = true;
        self.search.focused = false;
        self.custom_preview.focused = false;
        self.addr_editing = true;
    }

    fn commit_addr_edit(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        text_eng: &mut TextEngine,
        pal: &Palette,
        scale: f32,
    ) -> Option<FolderAction> {
        let raw = self.addr_edit.text.trim().trim_matches('"').to_string();
        self.addr_editing = false;
        self.addr_edit.focused = false;
        if raw.is_empty() || raw == self.addr_path() {
            return None;
        }
        if raw.starts_with('/') || raw.starts_with('~') {
            let expanded = if let Some(rest) = raw.strip_prefix("~/") {
                fontdb::home_dir().join(rest)
            } else if raw == "~" {
                fontdb::home_dir()
            } else {
                PathBuf::from(&raw)
            };
            if expanded.is_dir() {
                let s = expanded.to_string_lossy().into_owned();
                self.launch_or_say(
                    conn,
                    screen_num,
                    text_eng,
                    pal,
                    scale,
                    &["nfua-explorer", &s],
                    "File Explorer",
                );
                return None;
            }
            if expanded.is_file() && fontdb::is_font_ext(&expanded) {
                return Some(FolderAction::OpenViewer(expanded, 0));
            }
        }

        let norm = raw.replace('/', "\\");
        let low = norm.to_lowercase();
        let low_trim = low.trim_end_matches('\\');
        let parts: Vec<&str> = low_trim
            .split('\\')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        let cp = ["control panel", "appearance and personalization", "fonts"];

        if matches!(
            low_trim,
            "fonts" | "shell:fonts" | "font" | "control panel\\fonts"
        ) || parts.as_slice() == cp
        {
            self.navigate_to(conn, None);
            return None;
        }
        if parts.len() == 1 && matches!(parts[0], "control panel" | "control") {
            self.launch_or_say(
                conn,
                screen_num,
                text_eng,
                pal,
                scale,
                &["nfua-settings", "--page", "control"],
                "Settings",
            );
            return None;
        }
        if parts.as_slice() == &cp[..2] || low_trim == "appearance and personalization" {
            self.launch_or_say(
                conn,
                screen_num,
                text_eng,
                pal,
                scale,
                &["nfua-settings", "--control", "appearance"],
                "Control Panel",
            );
            return None;
        }
        if let Some(&last) = parts.last() {
            let matched = self
                .fams
                .keys()
                .find(|k| k.to_lowercase() == last)
                .cloned();
            if let Some(fam_name) = matched {
                if parts.len() == 1 || parts.get(parts.len() - 2) == Some(&"fonts") {
                    self.navigate_to(conn, Some(fam_name));
                    return None;
                }
            }
        }

        self.show_info_dialog(
            conn,
            screen_num,
            text_eng,
            pal,
            scale,
            "Fonts",
            &format!("Can't find '{raw}'. Check the spelling and try again."),
            "",
        );
        None
    }

    // -----------------------------------------------------------------------
    // Rendering
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        conn: &RustConnection,
        text_eng: &mut TextEngine,
        faces: &mut FaceRenderer,
        pal: &Palette,
        scale: f32,
        present: bool,
    ) {
        let w = self.width.max(1);
        let h = self.height.max(1);
        self.surf.ensure_size(conn, w, h);
        self.surf.clear(pal.cp_bg);

        let px = |v: f32| (v * scale).round() as i32;
        let bdr = scale.round().max(1.0) as i32;
        let (hx, hy) = self.hover_pos;

        // ---- 1. Top Navigation Bar ----
        let nav_h = px(38.0);
        self.surf.fill_rect(0, 0, w as i32, nav_h, pal.cp_bar);

        let btn_y = px(6.0);
        let btn_h = px(26.0);
        let nav_w = px(24.0);
        let down_w = px(16.0);
        let mut x = px(6.0);

        let back_btn = Rect::new(x, btn_y, nav_w, btn_h);
        x += nav_w + px(2.0);
        let fwd_btn = Rect::new(x, btn_y, nav_w, btn_h);
        x += nav_w + px(2.0);
        let down_btn = Rect::new(x, btn_y, down_w, btn_h);
        x += down_w + px(2.0);
        let up_btn = Rect::new(x, btn_y, nav_w, btn_h);
        x += nav_w + px(6.0);

        let back_en = !self.history.is_empty();
        let fwd_en = !self.future.is_empty();
        let down_en = !self.recent_places().is_empty();

        if back_en && back_btn.contains(hx, hy) {
            self.surf
                .fill_rect(back_btn.x, back_btn.y, back_btn.w, back_btn.h, pal.cmd_hover);
        }
        draw_glyph_back(
            &mut self.surf,
            Rect::new(
                back_btn.x + (back_btn.w - px(16.0)) / 2,
                back_btn.y + (back_btn.h - px(16.0)) / 2,
                px(16.0),
                px(16.0),
            ),
            if back_en { pal.cp_glyph } else { pal.cp_glyph_off },
        );

        if fwd_en && fwd_btn.contains(hx, hy) {
            self.surf
                .fill_rect(fwd_btn.x, fwd_btn.y, fwd_btn.w, fwd_btn.h, pal.cmd_hover);
        }
        draw_glyph_forward(
            &mut self.surf,
            Rect::new(
                fwd_btn.x + (fwd_btn.w - px(16.0)) / 2,
                fwd_btn.y + (fwd_btn.h - px(16.0)) / 2,
                px(16.0),
                px(16.0),
            ),
            if fwd_en { pal.cp_glyph } else { pal.cp_glyph_off },
        );

        if down_en && down_btn.contains(hx, hy) {
            self.surf
                .fill_rect(down_btn.x, down_btn.y, down_btn.w, down_btn.h, pal.cmd_hover);
        }
        draw_glyph_down(
            &mut self.surf,
            Rect::new(
                down_btn.x + (down_btn.w - px(12.0)) / 2,
                down_btn.y + (down_btn.h - px(12.0)) / 2,
                px(12.0),
                px(12.0),
            ),
            if down_en { pal.cp_glyph } else { pal.cp_glyph_off },
        );

        if up_btn.contains(hx, hy) {
            self.surf
                .fill_rect(up_btn.x, up_btn.y, up_btn.w, up_btn.h, pal.cmd_hover);
        }
        draw_glyph_up(
            &mut self.surf,
            Rect::new(
                up_btn.x + (up_btn.w - px(16.0)) / 2,
                up_btn.y + (up_btn.h - px(16.0)) / 2,
                px(16.0),
                px(16.0),
            ),
            pal.cp_glyph,
        );

        let search_w = px(220.0);
        let search_rect = Rect::new(w as i32 - px(6.0) - search_w, btn_y, search_w, btn_h);
        let refresh_btn = Rect::new(search_rect.x - px(4.0) - nav_w, btn_y, nav_w, btn_h);
        let addr_rect = Rect::new(x, btn_y, (refresh_btn.x - px(2.0) - x).max(px(80.0)), btn_h);

        // Address bar (breadcrumb strip or editable TextField)
        let mut crumb_rects = Vec::new();
        if self.addr_editing {
            self.addr_edit.draw(
                &mut self.surf,
                text_eng,
                pal,
                addr_rect,
                scale,
                addr_rect.contains(hx, hy),
            );
        } else {
            let addr_hov = addr_rect.contains(hx, hy);
            self.surf
                .fill_rect(addr_rect.x, addr_rect.y, addr_rect.w, addr_rect.h, pal.cp_field);
            self.surf.stroke_rect(
                addr_rect.x,
                addr_rect.y,
                addr_rect.w,
                addr_rect.h,
                bdr,
                if addr_hov {
                    pal.cp_field_hover
                } else {
                    pal.cp_field_border
                },
            );
            let crumbs = self.crumbs();
            let (asc, desc, _) = text_eng.line_metrics(12.0, scale, FontRole::UiRegular);
            let cy_base = addr_rect.y + (addr_rect.h + asc - desc) / 2;
            let mut cx = addr_rect.x + px(4.0);
            let max_cx = addr_rect.x + addr_rect.w - px(4.0);
            let bw = self.surf.width();
            let bh = self.surf.height();
            for (i, name) in crumbs.iter().enumerate() {
                if i > 0 {
                    let sep_w = text_eng.measure_width("›", 12.0, scale, FontRole::UiRegular);
                    if cx + sep_w + px(4.0) < max_cx {
                        text_eng.draw_line_bgra(
                            self.surf.pixels_mut(),
                            bw,
                            bh,
                            cx + px(2.0),
                            cy_base,
                            max_cx,
                            "›",
                            12.0,
                            scale,
                            FontRole::UiRegular,
                            pal.cp_bar_text,
                        );
                    }
                    cx += sep_w + px(6.0);
                }
                let tw = text_eng.measure_width(name, 12.0, scale, FontRole::UiRegular);
                let cr = Rect::new(
                    cx,
                    addr_rect.y + bdr,
                    (tw + px(10.0)).min((max_cx - cx).max(0)),
                    addr_rect.h - 2 * bdr,
                );
                if cr.w > 0 {
                    if cr.contains(hx, hy) {
                        self.surf.fill_rect(cr.x, cr.y, cr.w, cr.h, pal.cmd_hover);
                        self.surf
                            .stroke_rect(cr.x, cr.y, cr.w, cr.h, bdr, pal.cmd_hover_border);
                    }
                    text_eng.draw_line_bgra(
                        self.surf.pixels_mut(),
                        bw,
                        bh,
                        cr.x + px(5.0),
                        cy_base,
                        cr.x + cr.w - px(2.0),
                        name,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.cp_bar_text,
                    );
                }
                crumb_rects.push(cr);
                cx += tw + px(10.0);
            }
        }

        // Refresh button
        if refresh_btn.contains(hx, hy) {
            self.surf.fill_rect(
                refresh_btn.x,
                refresh_btn.y,
                refresh_btn.w,
                refresh_btn.h,
                pal.cmd_hover,
            );
        }
        draw_glyph_refresh(
            &mut self.surf,
            Rect::new(
                refresh_btn.x + (refresh_btn.w - px(16.0)) / 2,
                refresh_btn.y + (refresh_btn.h - px(16.0)) / 2,
                px(16.0),
                px(16.0),
            ),
            pal.cp_glyph,
        );

        // Search box
        self.search.draw(
            &mut self.surf,
            text_eng,
            pal,
            search_rect,
            scale,
            search_rect.contains(hx, hy),
        );

        // ---- 2. Left Task Pane ----
        let pane_w = px(210.0);
        let body_y = nav_h;
        let body_h = (h as i32 - body_y).max(1);
        self.surf
            .fill_rect(0, body_y, pane_w, body_h, pal.pane_bg);

        let mut link_rects: Vec<(&'static str, Rect)> = Vec::new();
        let (asc12, desc12, lh12) = text_eng.line_metrics(12.0, scale, FontRole::UiRegular);
        let mut top_links: Vec<(&'static str, &'static str)> = vec![
            ("home", "Control Panel Home"),
            ("settings", "Font settings"),
            ("smoothing", "Adjust text smoothing"),
        ];
        if self.charmap_cmd.is_some() {
            top_links.push(("charmap", "Find a character"));
        }
        top_links.push(("size", "Change font size"));

        let link_x = px(16.0);
        let link_max_w = pane_w - px(26.0);
        let mut ly = body_y + px(14.0);
        let bw = self.surf.width();
        let bh = self.surf.height();
        for (key, label) in top_links {
            let tw = text_eng.measure_width(label, 12.0, scale, FontRole::UiRegular);
            let r = Rect::new(link_x, ly, tw.min(link_max_w), lh12 + px(4.0));
            let hov = r.contains(hx, hy);
            let col = if hov { pal.cp_link_hover } else { pal.cp_link };
            let base = r.y + px(2.0) + asc12;
            text_eng.draw_line_bgra(
                self.surf.pixels_mut(),
                bw,
                bh,
                r.x,
                base,
                r.x + link_max_w,
                label,
                12.0,
                scale,
                FontRole::UiRegular,
                col,
            );
            if hov {
                self.surf.fill_rect(r.x, base + bdr, r.w, bdr, col);
            }
            link_rects.push((key, r));
            ly += lh12 + px(10.0);
        }

        // Bottom "See also" links
        let bottom_links: &[(&'static str, &'static str)] = &[
            ("language", "Text Services and Input Language"),
            ("personal", "Personalization"),
        ];
        let see_block_h = lh12 + px(6.0) + (lh12 + px(10.0)) * bottom_links.len() as i32;
        let mut by = (h as i32 - px(12.0) - see_block_h).max(ly + px(12.0));
        text_eng.draw_line_bgra(
            self.surf.pixels_mut(),
            bw,
            bh,
            link_x,
            by + asc12,
            link_x + link_max_w,
            "See also",
            12.0,
            scale,
            FontRole::UiRegular,
            pal.cp_dim,
        );
        by += lh12 + px(8.0);
        for &(key, label) in bottom_links {
            let tw = text_eng.measure_width(label, 12.0, scale, FontRole::UiRegular);
            let r = Rect::new(link_x, by, tw.min(link_max_w), lh12 + px(4.0));
            let hov = r.contains(hx, hy);
            let col = if hov { pal.cp_link_hover } else { pal.cp_link };
            let base = r.y + px(2.0) + asc12;
            text_eng.draw_line_bgra(
                self.surf.pixels_mut(),
                bw,
                bh,
                r.x,
                base,
                r.x + link_max_w,
                label,
                12.0,
                scale,
                FontRole::UiRegular,
                col,
            );
            if hov {
                self.surf.fill_rect(r.x, base + bdr, r.w, bdr, col);
            }
            link_rects.push((key, r));
            by += lh12 + px(10.0);
        }

        // ---- 3. Right Content Header + Notice ----
        let content_x = pane_w;
        let content_w = (w as i32 - content_x).max(1);
        let (asc15, _desc15, lh15) = text_eng.line_metrics(15.0, scale, FontRole::UiRegular);
        let mut cy = body_y + px(12.0);
        let head_text = text_eng.elide_right(
            HEADING,
            (content_w - px(24.0)).max(20),
            15.0,
            scale,
            FontRole::UiRegular,
        );
        text_eng.draw_line_bgra(
            self.surf.pixels_mut(),
            bw,
            bh,
            content_x + px(12.0),
            cy + asc15,
            content_x + content_w - px(12.0),
            &head_text,
            15.0,
            scale,
            FontRole::UiRegular,
            pal.cp_heading,
        );
        cy += lh15 + px(10.0);

        if !self.notice.is_empty() {
            let note_w = (content_w - px(24.0)).max(20);
            let note_lines = wrap_text(text_eng, &self.notice, 12.0, scale, note_w - px(16.0), 3);
            let note_h = px(8.0) + note_lines.len() as i32 * lh12;
            let nr = Rect::new(content_x + px(12.0), cy - px(4.0), note_w, note_h);
            self.surf.fill_rect(nr.x, nr.y, nr.w, nr.h, pal.note_bg);
            for (i, line) in note_lines.iter().enumerate() {
                text_eng.draw_line_bgra(
                    self.surf.pixels_mut(),
                    bw,
                    bh,
                    nr.x + px(8.0),
                    nr.y + px(4.0) + i as i32 * lh12 + asc12,
                    nr.x + nr.w - px(8.0),
                    line,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.note_text,
                );
            }
            cy = nr.y + nr.h + px(8.0);
        }

        // ---- 4. Command Bar ----
        let cmd_h = px(30.0);
        self.surf
            .fill_rect(content_x, cy, content_w, cmd_h, pal.cmdbar);
        self.surf
            .fill_rect(content_x, cy, content_w, bdr, pal.cmdbar_line);
        self.surf
            .fill_rect(content_x, cy + cmd_h - bdr, content_w, bdr, pal.cmdbar_line);

        let has_sel = !self.selected_indices().is_empty();
        let hide_label = if self.all_selected_hidden() {
            "Show"
        } else {
            "Hide"
        };
        let mut bx = content_x + px(6.0);
        let cmd_btn_y = cy + px(3.0);
        let cmd_btn_h = cmd_h - px(6.0);

        let mut draw_cmd_btn = |surf: &mut ShmSurface, label: &str, enabled: bool| -> Rect {
            let tw = text_eng.measure_width(label, 12.0, scale, FontRole::UiRegular);
            let r = Rect::new(bx, cmd_btn_y, tw + px(16.0), cmd_btn_h);
            let hov = enabled && r.contains(hx, hy);
            if hov {
                surf.fill_rect(r.x, r.y, r.w, r.h, pal.cmd_hover);
                surf.stroke_rect(r.x, r.y, r.w, r.h, bdr, pal.cmd_hover_border);
            }
            let fg = if enabled {
                pal.item_text
            } else {
                pal.text_disabled
            };
            text_eng.draw_line_bgra(
                surf.pixels_mut(),
                bw,
                bh,
                r.x + px(8.0),
                r.y + (r.h + asc12 - desc12) / 2,
                r.x + r.w - px(4.0),
                label,
                12.0,
                scale,
                FontRole::UiRegular,
                fg,
            );
            bx += r.w + px(2.0);
            r
        };

        let cmd_preview = draw_cmd_btn(&mut self.surf, "Preview", has_sel);
        let cmd_delete = draw_cmd_btn(&mut self.surf, "Delete", has_sel);
        let cmd_hide = draw_cmd_btn(&mut self.surf, hide_label, has_sel);

        // Right side of command bar: "<N> items" + view toggle icon button
        let view_btn = Rect::new(
            content_x + content_w - px(6.0) - px(26.0),
            cmd_btn_y,
            px(26.0),
            cmd_btn_h,
        );
        if view_btn.contains(hx, hy) {
            self.surf
                .fill_rect(view_btn.x, view_btn.y, view_btn.w, view_btn.h, pal.cmd_hover);
            self.surf.stroke_rect(
                view_btn.x,
                view_btn.y,
                view_btn.w,
                view_btn.h,
                bdr,
                pal.cmd_hover_border,
            );
        }
        let v_ico = Rect::new(
            view_btn.x + (view_btn.w - px(16.0)) / 2,
            view_btn.y + (view_btn.h - px(16.0)) / 2,
            px(16.0),
            px(16.0),
        );
        match self.view {
            ViewMode::Icons => draw_glyph_icons(&mut self.surf, v_ico, pal.cp_glyph),
            ViewMode::Details => draw_glyph_details(&mut self.surf, v_ico, pal.cp_glyph),
        }

        let item_count = self.entries.len();
        let count_str = format!(
            "{item_count} item{}",
            if item_count == 1 { "" } else { "s" }
        );
        let count_w = text_eng.measure_width(&count_str, 12.0, scale, FontRole::UiRegular);
        text_eng.draw_line_bgra(
            self.surf.pixels_mut(),
            bw,
            bh,
            view_btn.x - px(8.0) - count_w,
            cy + (cmd_h + asc12 - desc12) / 2,
            view_btn.x - px(4.0),
            &count_str,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.cp_dim,
        );
        cy += cmd_h;

        // Optional Custom Preview Text bar (toggled via View menu / Ctrl+T)
        let preview_bar_field = if self.custom_preview_open {
            let pbh = px(32.0);
            self.surf
                .fill_rect(content_x, cy, content_w, pbh, pal.cmdbar);
            self.surf
                .fill_rect(content_x, cy + pbh - bdr, content_w, bdr, pal.cmdbar_line);
            let lbl = "Preview text:";
            let lw = text_eng.measure_width(lbl, 12.0, scale, FontRole::UiRegular);
            text_eng.draw_line_bgra(
                self.surf.pixels_mut(),
                bw,
                bh,
                content_x + px(10.0),
                cy + (pbh + asc12 - desc12) / 2,
                content_x + px(12.0) + lw,
                lbl,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.cp_dim,
            );
            let fx = content_x + px(18.0) + lw;
            let fr = Rect::new(
                fx,
                cy + px(4.0),
                (content_x + content_w - px(10.0) - fx).max(px(120.0)),
                pbh - px(8.0),
            );
            self.custom_preview
                .draw(&mut self.surf, text_eng, pal, fr, scale, fr.contains(hx, hy));
            cy += pbh;
            Some(fr)
        } else {
            None
        };

        // ---- 5. Main Viewport (Tiles or Details) ----
        let dpane_h = px(86.0);
        let dpane_y = (h as i32 - dpane_h).max(cy + px(40.0));
        let full_vp_h = (dpane_y - cy).max(1);

        let mut header_rect = Rect::default();
        let mut header_cols = Vec::new();
        let viewport_rect: Rect;
        let cell_w = px(100.0);
        let cell_h = px(117.0); // 72 + 4 + 5 + 30 + 6
        let cell_stride_x = cell_w + px(4.0);
        let cell_stride_y = cell_h + px(4.0);
        let row_h = px(24.0);
        let mut grid_cols = 1usize;

        let custom_prev_opt = if self.custom_preview.text.trim().is_empty() {
            None
        } else {
            Some(self.custom_preview.text.clone())
        };

        match self.view {
            ViewMode::Icons => {
                viewport_rect = Rect::new(content_x, cy, content_w, full_vp_h);
                let sb_w_est = px(17.0);
                let usable_w = (viewport_rect.w - px(12.0) - sb_w_est).max(cell_stride_x);
                grid_cols = (usable_w / cell_stride_x).max(1) as usize;
                let total_rows = self.entries.len().div_ceil(grid_cols);
                self.content_h = px(8.0) + total_rows as i32 * cell_stride_y + px(8.0);

                let sb = calc_scrollbar(viewport_rect, self.content_h, self.scroll_y, scale);
                let max_s = sb.map(|g| g.max_scroll).unwrap_or(0);
                self.scroll_y = self.scroll_y.clamp(0, max_s);
                let sb = calc_scrollbar(viewport_rect, self.content_h, self.scroll_y, scale);
                self.last_sb = sb;

                let start_row = ((self.scroll_y - px(8.0)).max(0) / cell_stride_y) as usize;
                let end_row =
                    (((self.scroll_y + viewport_rect.h) / cell_stride_y) as usize + 1).min(total_rows);
                let origin_x = viewport_rect.x + px(6.0);
                let origin_y = viewport_rect.y + px(6.0) - self.scroll_y;

                for r in start_row..end_row {
                    for c in 0..grid_cols {
                        let idx = r * grid_cols + c;
                        if idx >= self.entries.len() {
                            break;
                        }
                        let cell = Rect::new(
                            origin_x + c as i32 * cell_stride_x,
                            origin_y + r as i32 * cell_stride_y,
                            cell_w,
                            cell_h,
                        );
                        if cell.y + cell.h <= viewport_rect.y
                            || cell.y >= viewport_rect.y + viewport_rect.h
                        {
                            continue;
                        }
                        let ir = Rect::new(
                            cell.x + bdr,
                            cell.y + bdr,
                            cell.w - 2 * bdr,
                            cell.h - 2 * bdr,
                        );
                        let sel = self.selected.contains(&idx);
                        let hov = ir.contains(hx, hy) && viewport_rect.contains(hx, hy);
                        if sel {
                            let bg = if self.active {
                                pal.item_sel
                            } else {
                                pal.item_sel_inactive
                            };
                            self.surf.fill_rect(ir.x, ir.y, ir.w, ir.h, bg);
                            if self.active {
                                self.surf
                                    .stroke_rect(ir.x, ir.y, ir.w, ir.h, bdr, pal.item_sel_border);
                            }
                        } else if hov {
                            self.surf
                                .fill_rect(ir.x, ir.y, ir.w, ir.h, pal.item_hover);
                        }

                        let e = &self.entries[idx];
                        let sf = e.show_face();
                        let tile_rect = Rect::new(ir.x, ir.y + px(4.0), ir.w, px(72.0));
                        draw_font_tile(
                            &mut self.surf,
                            faces,
                            pal,
                            tile_rect,
                            &sf.file,
                            sf.index,
                            e.stacked(),
                            e.hidden(),
                            scale,
                            custom_prev_opt.as_deref(),
                        );

                        let text_col = if e.hidden() && !sel {
                            pal.item_text_hidden
                        } else {
                            pal.item_text
                        };
                        let name = e.name();
                        let lines =
                            wrap_text(text_eng, &name, 12.0, scale, (ir.w - px(6.0)).max(12), 2);
                        let text_top = tile_rect.y + tile_rect.h + px(5.0);
                        for (li, line) in lines.iter().enumerate() {
                            let line_y = text_top + li as i32 * lh12;
                            if line_y + lh12 <= viewport_rect.y
                                || line_y >= viewport_rect.y + viewport_rect.h
                            {
                                continue;
                            }
                            let lw = text_eng.measure_width(line, 12.0, scale, FontRole::UiRegular);
                            let lx = ir.x + (ir.w - lw) / 2;
                            text_eng.draw_line_bgra(
                                self.surf.pixels_mut(),
                                bw,
                                bh,
                                lx.max(ir.x + px(2.0)),
                                line_y + asc12,
                                ir.x + ir.w - px(2.0),
                                line,
                                12.0,
                                scale,
                                FontRole::UiRegular,
                                text_col,
                            );
                        }
                    }
                }
            }
            ViewMode::Details => {
                let hdr_h = px(24.0);
                header_rect = Rect::new(content_x, cy, content_w, hdr_h);
                viewport_rect = Rect::new(content_x, cy + hdr_h, content_w, (full_vp_h - hdr_h).max(1));
                self.content_h = self.entries.len() as i32 * row_h + px(4.0);

                let sb = calc_scrollbar(viewport_rect, self.content_h, self.scroll_y, scale);
                let max_s = sb.map(|g| g.max_scroll).unwrap_or(0);
                self.scroll_y = self.scroll_y.clamp(0, max_s);
                let sb = calc_scrollbar(viewport_rect, self.content_h, self.scroll_y, scale);
                self.last_sb = sb;

                // Column header rects
                // Shrink the columns to the visible width (down to readable minimums) so every
                // column stays visible and sortable in the default window size.
                let sb_w = sb.map(|g| g.track.w).unwrap_or(0);
                let avail_log = (content_w - sb_w).max(1) as f32 / scale;
                let mut col_x = header_rect.x;
                for cw_log in fit_col_widths(avail_log) {
                    let cw = px(cw_log);
                    header_cols.push(Rect::new(col_x, header_rect.y, cw, hdr_h));
                    col_x += cw;
                }

                // Draw visible rows first
                let right_lim = sb
                    .map(|g| g.track.x)
                    .unwrap_or(viewport_rect.x + viewport_rect.w);
                let first_row = (self.scroll_y / row_h).max(0) as usize;
                let last_row =
                    (((self.scroll_y + viewport_rect.h) / row_h) as usize + 1).min(self.entries.len());

                for idx in first_row..last_row {
                    let ry = viewport_rect.y + idx as i32 * row_h - self.scroll_y;
                    if ry + row_h <= viewport_rect.y || ry >= viewport_rect.y + viewport_rect.h {
                        continue;
                    }
                    let row_r = Rect::new(viewport_rect.x, ry, right_lim - viewport_rect.x, row_h);
                    let sel = self.selected.contains(&idx);
                    let hov = row_r.contains(hx, hy) && viewport_rect.contains(hx, hy);
                    if sel {
                        let bg = if self.active {
                            pal.item_sel
                        } else {
                            pal.item_sel_inactive
                        };
                        self.surf.fill_rect(row_r.x, row_r.y, row_r.w, row_r.h, bg);
                    } else if hov {
                        self.surf
                            .fill_rect(row_r.x, row_r.y, row_r.w, row_r.h, pal.item_hover);
                    }

                    let e = self.entries[idx].clone();
                    let cols_txt = self.entry_texts(&e, Some(faces));
                    let sf = e.show_face();
                    let fg = if e.hidden() && !sel {
                        pal.item_text_hidden
                    } else {
                        pal.item_text
                    };

                    // Mini 16x16 font tile in column 0
                    let ico_r = Rect::new(
                        header_cols[0].x + px(4.0),
                        ry + (row_h - px(16.0)) / 2,
                        px(16.0),
                        px(16.0),
                    );
                    draw_font_tile(
                        &mut self.surf,
                        faces,
                        pal,
                        ico_r,
                        &sf.file,
                        sf.index,
                        e.stacked(),
                        e.hidden(),
                        scale * 0.25,
                        custom_prev_opt.as_deref(),
                    );

                    for (ci, cr) in header_cols.iter().enumerate() {
                        if cr.x >= right_lim {
                            break;
                        }
                        let cell_x = if ci == 0 {
                            cr.x + px(24.0)
                        } else {
                            cr.x + px(6.0)
                        };
                        let avail_w = (cr.x + cr.w).min(right_lim) - cell_x - px(4.0);
                        if avail_w <= 4 {
                            continue;
                        }
                        let elided = text_eng.elide_right(
                            &cols_txt[ci],
                            avail_w,
                            12.0,
                            scale,
                            FontRole::UiRegular,
                        );
                        text_eng.draw_line_bgra(
                            self.surf.pixels_mut(),
                            bw,
                            bh,
                            cell_x,
                            ry + (row_h + asc12 - desc12) / 2,
                            cell_x + avail_w,
                            &elided,
                            12.0,
                            scale,
                            FontRole::UiRegular,
                            fg,
                        );
                    }
                }

                // Draw column header bar on top (clean clipping over scrolled rows)
                self.surf.fill_rect(
                    header_rect.x,
                    header_rect.y,
                    header_rect.w,
                    header_rect.h,
                    pal.cp_bg,
                );
                for (ci, (cr, &(cname, _))) in header_cols.iter().zip(COLS.iter()).enumerate() {
                    if cr.x >= header_rect.x + header_rect.w {
                        break;
                    }
                    let cw = (cr.x + cr.w).min(header_rect.x + header_rect.w) - cr.x;
                    if cw <= 0 {
                        break;
                    }
                    if cr.contains(hx, hy) {
                        self.surf
                            .fill_rect(cr.x, cr.y, cw, cr.h, pal.item_hover);
                    }
                    let reserve = if self.level.is_none() && ci == self.sort_col {
                        px(18.0)
                    } else {
                        px(8.0)
                    };
                    let elided = text_eng.elide_right(
                        cname,
                        (cw - reserve).max(8),
                        12.0,
                        scale,
                        FontRole::UiRegular,
                    );
                    text_eng.draw_line_bgra(
                        self.surf.pixels_mut(),
                        bw,
                        bh,
                        cr.x + px(6.0),
                        cr.y + (cr.h + asc12 - desc12) / 2,
                        cr.x + cw - px(2.0),
                        &elided,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.cp_dim,
                    );
                    if self.level.is_none() && ci == self.sort_col && cw > px(20.0) {
                        draw_sort_triangle(
                            &mut self.surf,
                            cr.x + cw - px(10.0),
                            cr.y + cr.h / 2,
                            self.sort_asc,
                            scale,
                            pal.cp_dim,
                        );
                    }
                    self.surf
                        .fill_rect(cr.x + cw - bdr, cr.y, bdr, cr.h, pal.header_line);
                }
                self.surf.fill_rect(
                    header_rect.x,
                    header_rect.y + header_rect.h - bdr,
                    header_rect.w,
                    bdr,
                    pal.header_line,
                );
            }
        }

        // Scrollbar
        if let Some(sb) = self.last_sb {
            let sb_hov = sb.thumb.contains(hx, hy) || self.sb_drag_offset.is_some();
            draw_scrollbar(&mut self.surf, sb, pal, sb_hov);
        }

        // XDND hover outline
        if self.xdnd_hovering {
            self.surf.stroke_rect(
                viewport_rect.x + bdr,
                viewport_rect.y + bdr,
                (viewport_rect.w - 2 * bdr).max(1),
                (viewport_rect.h - 2 * bdr).max(1),
                (2.0 * scale).round().max(2.0) as i32,
                pal.accent,
            );
        }

        // ---- 6. Bottom Details Pane (painted AFTER viewport so partially clipped tiles never bleed) ----
        let dpane = Rect::new(content_x, dpane_y, content_w, h as i32 - dpane_y);
        self.surf
            .fill_rect(dpane.x, dpane.y, dpane.w, dpane.h, pal.details_bg);
        self.surf
            .fill_rect(dpane.x, dpane.y, dpane.w, bdr, pal.cmdbar_line);

        let sel_idx = self.selected_indices();
        let dtile_r = Rect::new(dpane.x + px(12.0), dpane.y + px(7.0), px(72.0), px(72.0));
        let name_x = dtile_r.x + dtile_r.w + px(14.0);
        let smooth_w = px(190.0);
        let smooth_x = (dpane.x + dpane.w - px(12.0) - smooth_w).max(name_x + px(80.0));

        // Right-side smoothing description (wrapped)
        let is_smooth = faces.mode() == nfua_common_rs::text::TextMode::Smooth;
        let sm_lines = wrap_text(
            text_eng,
            smooth_describe(is_smooth),
            12.0,
            scale,
            smooth_w,
            4,
        );
        let sm_total_h = sm_lines.len() as i32 * lh12;
        let sm_top = dpane.y + (dpane.h - sm_total_h) / 2;
        for (i, line) in sm_lines.iter().enumerate() {
            text_eng.draw_line_bgra(
                self.surf.pixels_mut(),
                bw,
                bh,
                smooth_x,
                sm_top + i as i32 * lh12 + asc12,
                dpane.x + dpane.w - px(6.0),
                line,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.details_label,
            );
        }

        if sel_idx.len() == 1 {
            let e = self.entries[sel_idx[0]].clone();
            let sf = e.show_face().clone();
            let cols = self.entry_texts(&e, Some(faces));
            draw_font_tile(
                &mut self.surf,
                faces,
                pal,
                dtile_r,
                &sf.file,
                sf.index,
                e.stacked(),
                e.hidden(),
                scale,
                custom_prev_opt.as_deref(),
            );
            let dname_str = e.name();
            let dkind_str = if e.is_family() {
                if e.family.faces.len() > 1 {
                    "Font family".to_string()
                } else {
                    "Font".to_string()
                }
            } else {
                format!("{} font", fontdb::kind_name(&sf.file))
            };
            let name_col_w = text_eng
                .measure_width(&dname_str, 15.0, scale, FontRole::UiRegular)
                .max(text_eng.measure_width(&dkind_str, 12.0, scale, FontRole::UiRegular))
                .clamp(px(64.0), px(150.0));
            let name_el =
                text_eng.elide_right(&dname_str, name_col_w, 15.0, scale, FontRole::UiRegular);
            text_eng.draw_line_bgra(
                self.surf.pixels_mut(),
                bw,
                bh,
                name_x,
                dpane.y + px(10.0) + asc15,
                name_x + name_col_w,
                &name_el,
                15.0,
                scale,
                FontRole::UiRegular,
                pal.item_text,
            );
            text_eng.draw_line_bgra(
                self.surf.pixels_mut(),
                bw,
                bh,
                name_x,
                dpane.y + px(12.0) + lh15 + asc12,
                name_x + name_col_w,
                &dkind_str,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.details_label,
            );

            let e_faces = e.faces();
            let where_s = if e_faces.iter().all(|f| f.user) {
                "Your fonts"
            } else if !e_faces.iter().any(|f| f.user) {
                "System"
            } else {
                "System and your fonts"
            };
            let fields = [
                ("Font style:", cols[1].as_str()),
                ("Show/hide:", cols[2].as_str()),
                ("Designed for:", cols[3].as_str()),
                ("Category:", cols[4].as_str()),
                ("Designer/foundry:", cols[5].as_str()),
                ("Installed in:", where_s),
            ];
            let meta_x0 = name_x + name_col_w + px(16.0);
            let meta_avail = (smooth_x - px(12.0) - meta_x0).max(0);
            if meta_avail >= px(120.0) {
                let col_w = meta_avail / 2;
                let row_step = lh12 + px(4.0);
                for (i, &(k_lbl, v_txt)) in fields.iter().enumerate() {
                    let c = (i / 3) as i32;
                    let r = (i % 3) as i32;
                    let fx = meta_x0 + c * col_w;
                    let fy = dpane.y + px(10.0) + r * row_step;
                    let max_right = fx + col_w - px(8.0);
                    let kw = text_eng.measure_width(k_lbl, 12.0, scale, FontRole::UiRegular);
                    text_eng.draw_line_bgra(
                        self.surf.pixels_mut(),
                        bw,
                        bh,
                        fx,
                        fy + asc12,
                        max_right,
                        k_lbl,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.details_label,
                    );
                    let vx = fx + kw + px(5.0);
                    if max_right > vx + px(10.0) {
                        let vel = text_eng.elide_right(
                            v_txt,
                            max_right - vx,
                            12.0,
                            scale,
                            FontRole::UiRegular,
                        );
                        text_eng.draw_line_bgra(
                            self.surf.pixels_mut(),
                            bw,
                            bh,
                            vx,
                            fy + asc12,
                            max_right,
                            &vel,
                            12.0,
                            scale,
                            FontRole::UiRegular,
                            pal.item_text,
                        );
                    }
                }
            }
        } else if sel_idx.len() > 1 {
            let sf = self.entries[sel_idx[0]].show_face();
            draw_font_tile(
                &mut self.surf,
                faces,
                pal,
                dtile_r,
                &sf.file,
                sf.index,
                true,
                false,
                scale,
                custom_prev_opt.as_deref(),
            );
            let label = format!("{} items selected", sel_idx.len());
            text_eng.draw_line_bgra(
                self.surf.pixels_mut(),
                bw,
                bh,
                name_x,
                dpane.y + px(10.0) + asc15,
                smooth_x - px(10.0),
                &label,
                15.0,
                scale,
                FontRole::UiRegular,
                pal.item_text,
            );
        } else {
            let label = format!(
                "{} item{}",
                self.entries.len(),
                if self.entries.len() == 1 { "" } else { "s" }
            );
            text_eng.draw_line_bgra(
                self.surf.pixels_mut(),
                bw,
                bh,
                name_x,
                dpane.y + px(10.0) + asc15,
                smooth_x - px(10.0),
                &label,
                15.0,
                scale,
                FontRole::UiRegular,
                pal.item_text,
            );
            if self.level.is_some() {
                text_eng.draw_line_bgra(
                    self.surf.pixels_mut(),
                    bw,
                    bh,
                    name_x,
                    dpane.y + px(12.0) + lh15 + asc12,
                    smooth_x - px(10.0),
                    "Font family",
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.details_label,
                );
            }
        }

        self.layout = FolderLayout {
            back_btn,
            fwd_btn,
            down_btn,
            up_btn,
            addr_rect,
            crumb_rects,
            refresh_btn,
            search_rect,
            link_rects,
            cmd_preview,
            cmd_delete,
            cmd_hide,
            view_btn,
            preview_bar_field,
            header_rect,
            header_cols,
            viewport_rect,
            grid_cols,
            cell_w,
            cell_h,
            cell_stride_x,
            cell_stride_y,
            row_h,
        };

        if present {
            let _ = self
                .surf
                .present(conn, self.win.window, self.win.gc, self.win.depth);
        }
    }

    // -----------------------------------------------------------------------
    // Hit testing & Cursor
    // -----------------------------------------------------------------------

    pub fn entry_at(&self, px: i32, py: i32) -> Option<usize> {
        if !self.layout.viewport_rect.contains(px, py) {
            return None;
        }
        if let Some(sb) = self.last_sb {
            if sb.track.contains(px, py) {
                return None;
            }
        }
        match self.view {
            ViewMode::Icons => {
                let scale = (self.layout.cell_w as f32 / 100.0).max(0.5);
                let pad = (6.0 * scale).round() as i32;
                let rx = px - (self.layout.viewport_rect.x + pad);
                let ry = py - (self.layout.viewport_rect.y + pad - self.scroll_y);
                if rx < 0 || ry < 0 {
                    return None;
                }
                let col = (rx / self.layout.cell_stride_x) as usize;
                let row = (ry / self.layout.cell_stride_y) as usize;
                if col >= self.layout.grid_cols {
                    return None;
                }
                let in_x = rx % self.layout.cell_stride_x;
                let in_y = ry % self.layout.cell_stride_y;
                if in_x > self.layout.cell_w || in_y > self.layout.cell_h {
                    return None;
                }
                let idx = row * self.layout.grid_cols + col;
                if idx < self.entries.len() {
                    Some(idx)
                } else {
                    None
                }
            }
            ViewMode::Details => {
                let ry = py - (self.layout.viewport_rect.y - self.scroll_y);
                if ry < 0 {
                    return None;
                }
                let idx = (ry / self.layout.row_h) as usize;
                if idx < self.entries.len() {
                    Some(idx)
                } else {
                    None
                }
            }
        }
    }

    pub fn cursor_at(&self, px: i32, py: i32) -> CursorKind {
        if self.layout.search_rect.contains(px, py)
            || (self.addr_editing && self.layout.addr_rect.contains(px, py))
            || self
                .layout
                .preview_bar_field
                .is_some_and(|r| r.contains(px, py))
        {
            return CursorKind::Text;
        }
        if self.layout.link_rects.iter().any(|(_, r)| r.contains(px, py))
            || (!self.addr_editing
                && self
                    .layout
                    .crumb_rects
                    .iter()
                    .any(|r| r.contains(px, py)))
        {
            return CursorKind::Pointer;
        }
        CursorKind::Arrow
    }

    pub fn scroll_by(&mut self, delta: i32) {
        let max_s = self.last_sb.map(|g| g.max_scroll).unwrap_or(0);
        self.scroll_y = (self.scroll_y + delta).clamp(0, max_s);
    }

    // -----------------------------------------------------------------------
    // Mouse & Keyboard Input
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn handle_button_press(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        button: u8,
        x: i32,
        y: i32,
        root_x: i32,
        root_y: i32,
        shift: bool,
        ctrl: bool,
        double_click: bool,
        text_eng: &mut TextEngine,
        faces: &mut FaceRenderer,
        icons: &mut IconLoader,
        pal: &Palette,
        scale: f32,
    ) -> (bool, Vec<FolderAction>) {
        let mut actions = Vec::new();

        // Right-click context menu on item
        if button == 3 {
            if let Some(idx) = self.entry_at(x, y) {
                if !self.selected.contains(&idx) {
                    self.select_index(idx);
                }
                self.render(conn, text_eng, faces, pal, scale, true);
                let e_multi = self.entries[idx].is_family()
                    && self.entries[idx].family.faces.len() > 1;
                let mut items = Vec::new();
                if e_multi {
                    items.push(MenuItem::action("open", "Open"));
                }
                items.push(MenuItem::action("preview", "Preview"));
                let hide_lbl = if self.all_selected_hidden() {
                    "Show"
                } else {
                    "Hide"
                };
                items.push(MenuItem::action("hide", hide_lbl));
                items.push(MenuItem::Separator);
                items.push(MenuItem::action("delete", "Delete").with_danger());
                items.push(MenuItem::Separator);
                items.push(MenuItem::action("properties", "Properties"));

                let win_id = self.win.window;
                let win_gc = self.win.gc;
                let win_depth = self.win.depth;
                let surf_ref = &self.surf;
                let mut repaint = || {
                    let _ = surf_ref.present(conn, win_id, win_gc, win_depth);
                };
                if let Some(picked) = show_context_menu_with_expose(
                    conn,
                    screen_num,
                    text_eng,
                    icons,
                    &items,
                    root_x,
                    root_y,
                    scale,
                    None,
                    Some(pal.light),
                    Some(&mut repaint),
                ) {
                    match picked.as_str() {
                        "open" => {
                            let name = self.entries[idx].family.name.clone();
                            self.enter_family(conn, &name);
                        }
                        "preview" => actions.extend(self.action_preview()),
                        "hide" => self.action_toggle_hidden(conn, screen_num, text_eng, faces, pal, scale),
                        "delete" => self.action_delete(conn, screen_num, text_eng, faces, pal, scale),
                        "properties" => self.action_properties(conn, screen_num, text_eng, pal, scale),
                        _ => {}
                    }
                }
                return (true, actions);
            }
            return (false, actions);
        }

        if button != 1 {
            return (false, actions);
        }

        // Scrollbar drag / page click
        if let Some(sb) = self.last_sb {
            if sb.thumb.contains(x, y) {
                self.sb_drag_offset = Some(y - sb.thumb.y);
                return (true, actions);
            }
            if sb.track.contains(x, y) {
                let page = (self.layout.viewport_rect.h - 40).max(60);
                if y < sb.thumb.y {
                    self.scroll_by(-page);
                } else {
                    self.scroll_by(page);
                }
                return (true, actions);
            }
        }

        // Commit/cancel address bar editing if clicking outside
        if self.addr_editing && !self.layout.addr_rect.contains(x, y) {
            self.addr_editing = false;
            self.addr_edit.focused = false;
        }

        // Text fields
        if self.layout.search_rect.contains(x, y) {
            self.custom_preview.focused = false;
            let changed = self.search.handle_click(
                self.layout.search_rect,
                x,
                y,
                text_eng,
                scale,
                double_click,
            );
            if changed {
                self.scroll_y = 0;
                self.rebuild_entries(conn, Some(faces));
            }
            return (true, actions);
        } else {
            self.search.focused = false;
        }

        if let Some(pfr) = self.layout.preview_bar_field {
            if pfr.contains(x, y) {
                let _ = self
                    .custom_preview
                    .handle_click(pfr, x, y, text_eng, scale, double_click);
                return (true, actions);
            } else {
                self.custom_preview.focused = false;
            }
        }

        // Address bar
        if self.layout.addr_rect.contains(x, y) {
            if self.addr_editing {
                self.addr_edit.handle_click(
                    self.layout.addr_rect,
                    x,
                    y,
                    text_eng,
                    scale,
                    double_click,
                );
                return (true, actions);
            }
            for (ci, cr) in self.layout.crumb_rects.iter().enumerate() {
                if cr.contains(x, y) {
                    match ci {
                        0 => self.launch_or_say(
                            conn,
                            screen_num,
                            text_eng,
                            pal,
                            scale,
                            &["nfua-settings", "--page", "control"],
                            "Settings",
                        ),
                        1 => self.launch_or_say(
                            conn,
                            screen_num,
                            text_eng,
                            pal,
                            scale,
                            &["nfua-settings", "--control", "appearance"],
                            "Control Panel",
                        ),
                        2 => {
                            self.navigate_to(conn, None);
                        }
                        _ => {}
                    }
                    return (true, actions);
                }
            }
            self.start_addr_edit();
            return (true, actions);
        }

        // Navbar buttons
        if self.layout.back_btn.contains(x, y) {
            self.go_back(conn);
            return (true, actions);
        }
        if self.layout.fwd_btn.contains(x, y) {
            self.go_forward(conn);
            return (true, actions);
        }
        if self.layout.up_btn.contains(x, y) {
            self.go_up(conn, screen_num, text_eng, pal, scale);
            return (true, actions);
        }
        if self.layout.down_btn.contains(x, y) {
            let recent = self.recent_places();
            if !recent.is_empty() {
                let items: Vec<MenuItem> = recent
                    .iter()
                    .enumerate()
                    .map(|(i, lv)| {
                        MenuItem::action(
                            format!("recent:{i}"),
                            lv.as_deref().unwrap_or("Fonts"),
                        )
                    })
                    .collect();
                let anchor_x = root_x - x + self.layout.down_btn.x;
                let anchor_y = root_y - y + self.layout.down_btn.y + self.layout.down_btn.h;
                let win_id = self.win.window;
                let win_gc = self.win.gc;
                let win_depth = self.win.depth;
                let surf_ref = &self.surf;
                let mut repaint = || {
                    let _ = surf_ref.present(conn, win_id, win_gc, win_depth);
                };
                if let Some(picked) = show_context_menu_with_expose(
                    conn,
                    screen_num,
                    text_eng,
                    icons,
                    &items,
                    anchor_x,
                    anchor_y,
                    scale,
                    None,
                    Some(pal.light),
                    Some(&mut repaint),
                ) {
                    if let Some(idx_s) = picked.strip_prefix("recent:") {
                        if let Ok(i) = idx_s.parse::<usize>() {
                            if let Some(lv) = recent.get(i) {
                                self.navigate_to(conn, lv.clone());
                            }
                        }
                    }
                }
            }
            return (true, actions);
        }
        if self.layout.refresh_btn.contains(x, y) {
            faces.clear_caches();
            self.load(conn, Some(faces));
            return (true, actions);
        }

        // Task pane links
        for &(key, r) in &self.layout.link_rects.clone() {
            if r.contains(x, y) {
                match key {
                    "home" => self.launch_or_say(
                        conn,
                        screen_num,
                        text_eng,
                        pal,
                        scale,
                        &["nfua-settings", "--page", "control"],
                        "Settings",
                    ),
                    "settings" => {
                        self.action_font_settings(conn, screen_num, text_eng, faces, pal, scale);
                    }
                    "smoothing" => {
                        self.action_adjust_smoothing(conn, screen_num, text_eng, faces, pal, scale);
                    }
                    "charmap" => {
                        if let Some(cmd) = self.charmap_cmd.clone() {
                            self.launch_or_say(
                                conn,
                                screen_num,
                                text_eng,
                                pal,
                                scale,
                                &[&cmd],
                                "Character Map",
                            );
                        }
                    }
                    "size" => self.launch_or_say(
                        conn,
                        screen_num,
                        text_eng,
                        pal,
                        scale,
                        &["nfua-settings", "--page", "display"],
                        "Settings",
                    ),
                    "language" => self.launch_or_say(
                        conn,
                        screen_num,
                        text_eng,
                        pal,
                        scale,
                        &["nfua-settings", "--page", "language"],
                        "Settings",
                    ),
                    "personal" => self.launch_or_say(
                        conn,
                        screen_num,
                        text_eng,
                        pal,
                        scale,
                        &["nfua-settings", "--page", "colours"],
                        "Settings",
                    ),
                    _ => {}
                }
                return (true, actions);
            }
        }

        // Command bar buttons
        let has_sel = !self.selected_indices().is_empty();
        if has_sel && self.layout.cmd_preview.contains(x, y) {
            actions.extend(self.action_preview());
            return (true, actions);
        }
        if has_sel && self.layout.cmd_delete.contains(x, y) {
            self.action_delete(conn, screen_num, text_eng, faces, pal, scale);
            return (true, actions);
        }
        if has_sel && self.layout.cmd_hide.contains(x, y) {
            self.action_toggle_hidden(conn, screen_num, text_eng, faces, pal, scale);
            return (true, actions);
        }

        // View menu button
        if self.layout.view_btn.contains(x, y) {
            let items = vec![
                MenuItem::action("view:icons", "Large icons").with_mark(
                    if self.view == ViewMode::Icons {
                        MenuMark::Radio
                    } else {
                        MenuMark::None
                    },
                ),
                MenuItem::action("view:details", "Details").with_mark(
                    if self.view == ViewMode::Details {
                        MenuMark::Radio
                    } else {
                        MenuMark::None
                    },
                ),
                MenuItem::Separator,
                MenuItem::action("preview_text", "Custom preview text")
                    .with_shortcut("Ctrl+T")
                    .with_mark(if self.custom_preview_open {
                        MenuMark::Check
                    } else {
                        MenuMark::None
                    }),
                MenuItem::Separator,
                MenuItem::action("shortcuts", "Keyboard Shortcuts").with_shortcut("F1"),
                MenuItem::action("about", "About Fonts"),
            ];
            let anchor_x = root_x - x + self.layout.view_btn.x - (160.0 * scale).round() as i32;
            let anchor_y = root_y - y + self.layout.view_btn.y + self.layout.view_btn.h;
            let win_id = self.win.window;
            let win_gc = self.win.gc;
            let win_depth = self.win.depth;
            let surf_ref = &self.surf;
            let mut repaint = || {
                let _ = surf_ref.present(conn, win_id, win_gc, win_depth);
            };
            if let Some(picked) = show_context_menu_with_expose(
                conn,
                screen_num,
                text_eng,
                icons,
                &items,
                anchor_x.max(0),
                anchor_y,
                scale,
                None,
                Some(pal.light),
                Some(&mut repaint),
            ) {
                match picked.as_str() {
                    "view:icons" => self.set_view(conn, ViewMode::Icons, true),
                    "view:details" => self.set_view(conn, ViewMode::Details, true),
                    "preview_text" => {
                        self.custom_preview_open = !self.custom_preview_open;
                        if self.custom_preview_open {
                            self.custom_preview.focused = true;
                        } else {
                            self.custom_preview.clear();
                            self.custom_preview.focused = false;
                        }
                    }
                    "shortcuts" => self.show_shortcuts(conn, screen_num, text_eng, pal, scale),
                    "about" => self.show_about(conn, screen_num, text_eng, pal, scale),
                    _ => {}
                }
            }
            return (true, actions);
        }

        // Details column header sort click
        if self.view == ViewMode::Details && self.layout.header_rect.contains(x, y) {
            for (ci, cr) in self.layout.header_cols.iter().enumerate() {
                if cr.contains(x, y) {
                    if self.sort_col == ci {
                        self.sort_asc = !self.sort_asc;
                    } else {
                        self.sort_col = ci;
                        self.sort_asc = true;
                    }
                    let before = self.selected_names();
                    self.rebuild_entries(conn, Some(faces));
                    self.select_names(&before);
                    return (true, actions);
                }
            }
        }

        // Main viewport item click / double-click
        if self.layout.viewport_rect.contains(x, y) {
            if let Some(idx) = self.entry_at(x, y) {
                if double_click {
                    if let Some(act) = self.open_entry(conn, idx) {
                        actions.push(act);
                    }
                    return (true, actions);
                }
                if shift {
                    if let Some(anchor) = self.anchor_sel {
                        let (lo, hi) = if anchor <= idx {
                            (anchor, idx)
                        } else {
                            (idx, anchor)
                        };
                        self.selected.clear();
                        for i in lo..=hi {
                            self.selected.insert(i);
                        }
                    } else {
                        self.select_index(idx);
                    }
                } else if ctrl {
                    if self.selected.contains(&idx) {
                        self.selected.remove(&idx);
                    } else {
                        self.selected.insert(idx);
                        self.anchor_sel = Some(idx);
                    }
                } else {
                    self.select_index(idx);
                }
                return (true, actions);
            } else {
                self.selected.clear();
                self.anchor_sel = None;
                return (true, actions);
            }
        }

        (true, actions)
    }

    pub fn handle_motion(&mut self, x: i32, y: i32) -> bool {
        self.hover_pos = (x, y);
        if let Some(off) = self.sb_drag_offset {
            if let Some(sb) = self.last_sb {
                let avail = (sb.track.h - sb.thumb.h).max(1);
                let rel = (y - off - sb.track.y).clamp(0, avail);
                self.scroll_y =
                    ((rel as f64 / avail as f64) * sb.max_scroll as f64).round() as i32;
                return true;
            }
        }
        true
    }

    pub fn handle_button_release(&mut self) {
        self.sb_drag_offset = None;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn handle_key(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        keysym: u32,
        shift: bool,
        ctrl: bool,
        alt: bool,
        text_eng: &mut TextEngine,
        faces: &mut FaceRenderer,
        clip: &mut ClipboardManager,
        pal: &Palette,
        scale: f32,
    ) -> (bool, Vec<FolderAction>) {
        let mut actions = Vec::new();
        let low = keysym_ascii_lower(keysym);

        // Address bar edit mode
        if self.addr_editing {
            if keysym == XK_ESCAPE {
                self.addr_editing = false;
                self.addr_edit.focused = false;
                return (true, actions);
            }
            if keysym == XK_RETURN {
                if let Some(act) = self.commit_addr_edit(conn, screen_num, text_eng, pal, scale) {
                    actions.push(act);
                }
                return (true, actions);
            }
            self.addr_edit
                .handle_key(keysym, shift, ctrl, conn, self.win.window, clip);
            return (true, actions);
        }

        // Global shortcuts (work even when search/preview has focus)
        if (alt && low == Some('d')) || (ctrl && low == Some('l')) || keysym == XK_F4 {
            self.start_addr_edit();
            return (true, actions);
        }
        if (ctrl && matches!(low, Some('f') | Some('e'))) || keysym == XK_F3 {
            self.search.focused = true;
            self.search.select_all();
            self.custom_preview.focused = false;
            return (true, actions);
        }
        if ctrl && low == Some('t') {
            self.custom_preview_open = !self.custom_preview_open;
            if self.custom_preview_open {
                self.custom_preview.focused = true;
                self.search.focused = false;
            } else {
                self.custom_preview.clear();
                self.custom_preview.focused = false;
            }
            return (true, actions);
        }
        if keysym == XK_F5 || (ctrl && low == Some('r')) {
            faces.clear_caches();
            self.load(conn, Some(faces));
            return (true, actions);
        }
        if keysym == XK_F1 {
            self.show_shortcuts(conn, screen_num, text_eng, pal, scale);
            return (true, actions);
        }
        if alt && keysym == XK_LEFT {
            self.go_back(conn);
            return (true, actions);
        }
        if alt && keysym == XK_RIGHT {
            self.go_forward(conn);
            return (true, actions);
        }
        if alt && keysym == XK_UP {
            self.go_up(conn, screen_num, text_eng, pal, scale);
            return (true, actions);
        }

        // Search input focused
        if self.search.focused {
            if keysym == XK_ESCAPE {
                if !self.search.text.is_empty() {
                    self.search.clear();
                    self.scroll_y = 0;
                    self.rebuild_entries(conn, Some(faces));
                } else {
                    self.search.focused = false;
                }
                return (true, actions);
            }
            if keysym == XK_RETURN {
                self.search.focused = false;
                return (true, actions);
            }
            let changed = self
                .search
                .handle_key(keysym, shift, ctrl, conn, self.win.window, clip);
            if changed {
                self.scroll_y = 0;
                self.rebuild_entries(conn, Some(faces));
            }
            return (true, actions);
        }

        // Custom preview input focused
        if self.custom_preview.focused {
            if keysym == XK_ESCAPE || keysym == XK_RETURN {
                self.custom_preview.focused = false;
                return (true, actions);
            }
            self.custom_preview
                .handle_key(keysym, shift, ctrl, conn, self.win.window, clip);
            return (true, actions);
        }

        // List / Grid navigation & commands
        if ctrl && low == Some('a') {
            self.selected = (0..self.entries.len()).collect();
            return (true, actions);
        }
        match keysym {
            XK_BACKSPACE => {
                self.go_back(conn);
                return (true, actions);
            }
            XK_DELETE => {
                self.action_delete(conn, screen_num, text_eng, faces, pal, scale);
                return (true, actions);
            }
            XK_RETURN => {
                if let Some(first) = self.selected_indices().into_iter().next() {
                    if let Some(act) = self.open_entry(conn, first) {
                        actions.push(act);
                    }
                }
                return (true, actions);
            }
            XK_LEFT | XK_RIGHT | XK_UP | XK_DOWN | XK_HOME | XK_END | XK_PAGE_UP | XK_PAGE_DOWN => {
                if self.entries.is_empty() {
                    return (false, actions);
                }
                let cols = if self.view == ViewMode::Icons {
                    self.layout.grid_cols.max(1)
                } else {
                    1
                };
                let cur = self
                    .anchor_sel
                    .or_else(|| self.selected_indices().into_iter().next())
                    .unwrap_or(0);
                let last = self.entries.len() - 1;
                let next = match keysym {
                    XK_LEFT => cur.saturating_sub(1),
                    XK_RIGHT => (cur + 1).min(last),
                    XK_UP => cur.saturating_sub(cols),
                    XK_DOWN => (cur + cols).min(last),
                    XK_HOME => 0,
                    XK_END => last,
                    XK_PAGE_UP => cur.saturating_sub(cols * 4),
                    XK_PAGE_DOWN => (cur + cols * 4).min(last),
                    _ => cur,
                };
                self.select_index(next);
                self.ensure_index_visible(next);
                return (true, actions);
            }
            _ => {}
        }

        (false, actions)
    }

    fn ensure_index_visible(&mut self, idx: usize) {
        let vp_h = self.layout.viewport_rect.h;
        if vp_h <= 0 {
            return;
        }
        let (item_top, item_bot) = match self.view {
            ViewMode::Icons => {
                let row = (idx / self.layout.grid_cols.max(1)) as i32;
                let top = row * self.layout.cell_stride_y;
                (top, top + self.layout.cell_stride_y)
            }
            ViewMode::Details => {
                let top = idx as i32 * self.layout.row_h;
                (top, top + self.layout.row_h)
            }
        };
        if item_top < self.scroll_y {
            self.scroll_y = item_top;
        } else if item_bot > self.scroll_y + vp_h {
            self.scroll_y = item_bot - vp_h;
        }
        let max_s = self.last_sb.map(|g| g.max_scroll).unwrap_or(0);
        self.scroll_y = self.scroll_y.clamp(0, max_s);
    }

    // -----------------------------------------------------------------------
    // Commands (Open, Preview, Delete, Hide/Show, Properties, Install Drop)
    // -----------------------------------------------------------------------

    fn open_entry(&mut self, conn: &RustConnection, idx: usize) -> Option<FolderAction> {
        let e = self.entries.get(idx)?.clone();
        if e.is_family() && e.family.faces.len() > 1 {
            self.enter_family(conn, &e.family.name);
            None
        } else {
            let sf = e.show_face();
            Some(FolderAction::OpenViewer(PathBuf::from(&sf.file), sf.index))
        }
    }

    fn action_preview(&self) -> Vec<FolderAction> {
        let sel = self.selected_indices();
        let mut faces: Vec<(PathBuf, i32)> = Vec::new();
        for &i in &sel {
            let e = &self.entries[i];
            if e.is_family() && sel.len() == 1 {
                for f in &e.family.faces {
                    faces.push((PathBuf::from(&f.file), f.index));
                }
            } else {
                let sf = e.show_face();
                faces.push((PathBuf::from(&sf.file), sf.index));
            }
        }
        faces
            .into_iter()
            .take(12)
            .map(|(p, idx)| FolderAction::OpenViewer(p, idx))
            .collect()
    }

    fn action_properties(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        text_eng: &mut TextEngine,
        pal: &Palette,
        scale: f32,
    ) {
        let sel = self.selected_indices();
        let Some(&first_i) = sel.first() else {
            return;
        };
        let e = self.entries[first_i].clone();
        let sf = e.show_face();
        let info = fontdb::font_info(&sf.file, sf.index);
        let sys_paths: Vec<String> = e
            .faces()
            .into_iter()
            .filter(|f| !f.user)
            .map(|f| f.file.clone())
            .collect();
        let pk = fontdb::owners(&sys_paths);
        let mut lines = Vec::new();
        for x in e.faces() {
            let where_s = if x.user {
                "your font".to_string()
            } else if let Some(Some(pkg)) = pk.get(&x.file) {
                format!("package {pkg}")
            } else {
                "system".to_string()
            };
            lines.push(format!("{}: {} ({})", x.style, x.file, where_s));
        }
        let ver = if !info.version.is_empty() {
            info.version
        } else {
            sf.version_text()
        };
        let heading = format!("{}\n{}", e.name(), ver);
        self.show_info_dialog(
            conn,
            screen_num,
            text_eng,
            pal,
            scale,
            &format!("{} Properties", e.name()),
            &heading,
            &lines.join("\n"),
        );
    }

    fn action_delete(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        text_eng: &mut TextEngine,
        faces_r: &mut FaceRenderer,
        pal: &Palette,
        scale: f32,
    ) {
        let sel = self.selected_indices();
        if sel.is_empty() {
            return;
        }
        let entries: Vec<Entry> = sel.iter().map(|&i| self.entries[i].clone()).collect();
        let all_f: Vec<Face> = entries
            .iter()
            .flat_map(|e| e.faces().into_iter().cloned())
            .collect();
        let user_f: Vec<&Face> = all_f.iter().filter(|f| f.user).collect();
        let sys_f: Vec<&Face> = all_f.iter().filter(|f| !f.user).collect();

        if user_f.is_empty() {
            let sys_paths: Vec<String> = sys_f.iter().map(|f| f.file.clone()).collect();
            let pk = fontdb::owners(&sys_paths);
            let first = sys_f[0];
            let first_pkg = pk.get(&first.file).and_then(|v| v.as_deref());
            let mut reason = fontdb::delete_reason(&first.file, first_pkg);
            let mut more: Vec<String> = pk
                .values()
                .filter_map(|v| v.clone())
                .filter(|p| Some(p.as_str()) != first_pkg)
                .collect();
            more.sort();
            more.dedup();
            if !more.is_empty() {
                reason.push_str(&format!(
                    " Other packages in this selection: {}.",
                    more.join(", ")
                ));
            }
            let head = if entries.len() == 1 {
                format!("{} cannot be deleted.", entries[0].name())
            } else {
                "These fonts cannot be deleted.".to_string()
            };
            self.show_info_dialog(
                conn,
                screen_num,
                text_eng,
                pal,
                scale,
                "Delete Font",
                &head,
                &reason,
            );
            return;
        }

        let mut files: Vec<String> = Vec::new();
        for f in &user_f {
            if !files.contains(&f.file) {
                files.push(f.file.clone());
            }
        }
        let q = if entries.len() == 1 {
            format!(
                "Are you sure you want to move \u{201c}{}\u{201d} to the Recycle Bin?",
                entries[0].name()
            )
        } else {
            format!(
                "Are you sure you want to move these {} items to the Recycle Bin?",
                entries.len()
            )
        };
        let mut details = Vec::new();
        if !sys_f.is_empty() {
            details.push(format!(
                "Only your own copies are deleted ({} file{}). The system copies stay: they are read-only here.",
                files.len(),
                if files.len() == 1 { "" } else { "s" }
            ));
        }
        let user_keys: HashSet<(String, i32)> = user_f.iter().map(|f| f.key()).collect();
        let file_reals: HashSet<PathBuf> = files
            .iter()
            .map(|p| fontdb::resolve_realpath(Path::new(p)))
            .collect();
        let shared: Vec<String> = self
            .faces
            .iter()
            .filter(|f| {
                file_reals.contains(&fontdb::resolve_realpath(Path::new(&f.file)))
                    && !user_keys.contains(&f.key())
            })
            .map(Face::name)
            .collect();
        if !shared.is_empty() {
            let shown = shared.iter().take(8).cloned().collect::<Vec<_>>().join(", ");
            let extra = if shared.len() > 8 {
                format!(" (+{} more)", shared.len() - 8)
            } else {
                String::new()
            };
            details.push(format!(
                "Deleting this font collection file will also remove other faces inside it: {shown}{extra}."
            ));
        }

        let win_id = self.win.window;
        let win_gc = self.win.gc;
        let win_depth = self.win.depth;
        let surf_ref = &self.surf;
        let mut repaint = || {
            let _ = surf_ref.present(conn, win_id, win_gc, win_depth);
        };
        let ok = dialogs::show_confirm_dialog(
            conn,
            screen_num,
            win_id,
            text_eng,
            scale,
            pal.light,
            &ConfirmOpts {
                title: "Delete Font",
                heading: &q,
                body: &details.join("\n\n"),
                confirm_label: "Yes",
                cancel_label: "No",
                danger: true,
            },
            &mut repaint,
        );
        if !ok {
            return;
        }
        match fontdb::delete(&files) {
            Ok(_) => {
                // Replace any older notice ("Shown again: ...") that no longer applies.
                self.notice = delete_notice(&entries.iter().map(Entry::name).collect::<Vec<_>>());
                self.load(conn, Some(faces_r));
            }
            Err(e) => {
                self.show_info_dialog(
                    conn,
                    screen_num,
                    text_eng,
                    pal,
                    scale,
                    "Delete Font",
                    "The font could not be deleted.",
                    &e.0,
                );
            }
        }
    }

    fn action_toggle_hidden(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        text_eng: &mut TextEngine,
        faces_r: &mut FaceRenderer,
        pal: &Palette,
        scale: f32,
    ) {
        let sel = self.selected_indices();
        if sel.is_empty() {
            return;
        }
        let entries: Vec<Entry> = sel.iter().map(|&i| self.entries[i].clone()).collect();
        let names: Vec<String> = entries.iter().map(Entry::name).collect();
        let names_text = if entries.len() == 1 {
            format!("\u{201c}{}\u{201d}", entries[0].name())
        } else {
            format!("these {} fonts", entries.len())
        };
        let mut files: Vec<String> = Vec::new();
        for e in &entries {
            for f in e.faces() {
                if !files.contains(&f.file) {
                    files.push(f.file.clone());
                }
            }
        }

        if entries.iter().all(Entry::hidden) {
            if let Err(e) = fontdb::show(&files) {
                self.show_info_dialog(
                    conn,
                    screen_num,
                    text_eng,
                    pal,
                    scale,
                    "Show Font",
                    "Could not update hidden fonts.",
                    &e.0,
                );
                return;
            }
            self.notice = format!(
                "Shown again: programs started from now on can use {names_text}."
            );
        } else {
            let shell_fams = appconf::shell_families();
            let ui_hit = entries.iter().find(|e| {
                shell_fams
                    .iter()
                    .any(|sf| sf.eq_ignore_ascii_case(&e.family.name))
            });
            if let Some(hit) = ui_hit {
                let win_id = self.win.window;
                let win_gc = self.win.gc;
                let win_depth = self.win.depth;
                let surf_ref = &self.surf;
                let mut repaint = || {
                    let _ = surf_ref.present(conn, win_id, win_gc, win_depth);
                };
                let body = format!(
                    "{} is used by the shell's own windows. Hidden, programs started from now on show another font in its place. Hide it anyway?",
                    hit.name()
                );
                let ok = dialogs::show_confirm_dialog(
                    conn,
                    screen_num,
                    win_id,
                    text_eng,
                    scale,
                    pal.light,
                    &ConfirmOpts {
                        title: "Hide Font",
                        heading: "Hide UI font?",
                        body: &body,
                        confirm_label: "Yes",
                        cancel_label: "No",
                        danger: true,
                    },
                    &mut repaint,
                );
                if !ok {
                    return;
                }
            }
            if let Err(e) = fontdb::hide(&files) {
                self.show_info_dialog(
                    conn,
                    screen_num,
                    text_eng,
                    pal,
                    scale,
                    "Hide Font",
                    "Could not update hidden fonts.",
                    &e.0,
                );
                return;
            }
            self.notice = format!(
                "Hidden: programs started from now on do not offer {names_text}. It stays listed here, faded; select it and press Show to bring it back."
            );
        }
        self.load(conn, Some(faces_r));
        self.select_names(&names);
    }

    pub fn install_dropped_paths(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        paths: &[PathBuf],
        text_eng: &mut TextEngine,
        faces_r: &mut FaceRenderer,
        pal: &Palette,
        scale: f32,
    ) -> bool {
        let filtered: Vec<PathBuf> = paths
            .iter()
            .filter(|p| p.is_dir() || fontdb::is_font_ext(p))
            .cloned()
            .collect();
        if filtered.is_empty() {
            return false;
        }
        self.drops += 1;
        let mut plans = fontdb::plan_install(&filtered, Some(&self.faces));
        if plans.is_empty() {
            self.show_info_dialog(
                conn,
                screen_num,
                text_eng,
                pal,
                scale,
                "Install Font",
                "No font files were found there.",
                "Fonts are .ttf, .otf, .ttc, .woff2 or .woff files.",
            );
            return false;
        }
        let sys_paths: Vec<String> = plans
            .iter()
            .flat_map(|pl| pl.existing.iter().filter(|f| !f.user).map(|f| f.file.clone()))
            .collect();
        let packages = fontdb::owners(&sys_paths);

        let win_id = self.win.window;
        let win_gc = self.win.gc;
        let win_depth = self.win.depth;
        let surf_ref = &self.surf;
        let mut repaint = || {
            let _ = surf_ref.present(conn, win_id, win_gc, win_depth);
        };

        for pl in &mut plans {
            if !pl.valid() || matches!(pl.conflict, None | Some(Conflict::SelfFile)) {
                continue;
            }
            match pl.conflict {
                Some(Conflict::User) => {
                    let body = format!(
                        "The font \u{201c}{}\u{201d} is already installed. Do you want to replace it?\n\nYour copy in your own font folder is moved to the Recycle Bin.",
                        pl.name
                    );
                    let ok = dialogs::show_confirm_dialog(
                        conn,
                        screen_num,
                        win_id,
                        text_eng,
                        scale,
                        pal.light,
                        &ConfirmOpts {
                            title: "Font Already Installed",
                            heading: "Replace existing font?",
                            body: &body,
                            confirm_label: "Yes",
                            cancel_label: "No",
                            danger: false,
                        },
                        &mut repaint,
                    );
                    pl.decision = Some(if ok {
                        Decision::Replace
                    } else {
                        Decision::Skip
                    });
                }
                Some(Conflict::System) => {
                    let mut pnames: Vec<String> = pl
                        .existing
                        .iter()
                        .filter_map(|f| packages.get(&f.file).and_then(|v| v.clone()))
                        .collect();
                    pnames.sort();
                    pnames.dedup();
                    let where_s = if pnames.is_empty() {
                        "a system font".to_string()
                    } else {
                        format!(
                            "a system font from the package \u{201c}{}\u{201d}",
                            pnames.join(", ")
                        )
                    };
                    let body = format!(
                        "The font \u{201c}{}\u{201d} is already installed as {where_s}. Do you want to install your own copy as well?\n\nSystem fonts are not replaced; programs may use either copy.",
                        pl.name
                    );
                    let ok = dialogs::show_confirm_dialog(
                        conn,
                        screen_num,
                        win_id,
                        text_eng,
                        scale,
                        pal.light,
                        &ConfirmOpts {
                            title: "Font Already Installed",
                            heading: "Install user copy?",
                            body: &body,
                            confirm_label: "Yes",
                            cancel_label: "No",
                            danger: false,
                        },
                        &mut repaint,
                    );
                    pl.decision = Some(if ok {
                        Decision::Install
                    } else {
                        Decision::Skip
                    });
                }
                _ => {}
            }
        }

        if let Err(e) = fontdb::install(&mut plans, true) {
            self.show_info_dialog(
                conn,
                screen_num,
                text_eng,
                pal,
                scale,
                "Install Font",
                "The font could not be installed.",
                &e.0,
            );
            return false;
        }

        let done: Vec<&fontdb::InstallPlan> = plans
            .iter()
            .filter(|pl| matches!(pl.result.as_deref(), Some("installed" | "replaced")))
            .collect();
        let bad: Vec<&fontdb::InstallPlan> = plans
            .iter()
            .filter(|pl| matches!(pl.result.as_deref(), Some("invalid" | "error")))
            .collect();

        faces_r.clear_caches();
        self.load(conn, Some(faces_r));
        if !done.is_empty() {
            let fams: Vec<String> = done
                .iter()
                .filter_map(|pl| pl.family.clone())
                .collect();
            if self
                .level
                .as_ref()
                .is_some_and(|lv| !fams.contains(lv))
            {
                self.level = None;
                self.search.clear();
                self.rebuild_entries(conn, Some(faces_r));
            }
            self.select_names(&fams);
            let mut label_parts: Vec<String> =
                done.iter().take(4).map(|pl| pl.name.clone()).collect();
            if done.len() > 4 {
                label_parts.push(format!("and {} more", done.len() - 4));
            }
            self.notice = format!(
                "Installed: {}. Programs started from now on can use {}.",
                label_parts.join(", "),
                if done.len() == 1 { "it" } else { "them" }
            );
        }
        if let Some(first_bad) = bad.first() {
            let msg = first_bad
                .error
                .as_deref()
                .unwrap_or("The font could not be installed.");
            let extra = bad
                .iter()
                .skip(1)
                .take(5)
                .map(|pl| {
                    pl.error
                        .clone()
                        .unwrap_or_else(|| pl.src.to_string_lossy().into_owned())
                })
                .collect::<Vec<_>>()
                .join("\n");
            self.show_info_dialog(
                conn,
                screen_num,
                text_eng,
                pal,
                scale,
                "Install Font",
                msg,
                &extra,
            );
        }
        !done.is_empty()
    }

    fn action_font_settings(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        text_eng: &mut TextEngine,
        faces_r: &mut FaceRenderer,
        pal: &Palette,
        scale: f32,
    ) {
        let n = fontdb::hidden_files().len();
        let sm = nfua_common_rs::theme::font_smoothing().as_str();
        let heading = format!(
            "Hidden fonts: {n} file{}. Restore default font settings shows every hidden font again.",
            if n == 1 { "" } else { "s" }
        );
        let body = format!(
            "Font smoothing: {sm}.\nYour fonts are installed to {}; hidden fonts are listed in {}.",
            fontdb::user_font_dir().display(),
            fontdb::hidden_file().display()
        );
        let win_id = self.win.window;
        let win_gc = self.win.gc;
        let win_depth = self.win.depth;
        let surf_ref = &self.surf;
        let mut repaint = || {
            let _ = surf_ref.present(conn, win_id, win_gc, win_depth);
        };
        let ok = dialogs::show_confirm_dialog(
            conn,
            screen_num,
            win_id,
            text_eng,
            scale,
            pal.light,
            &ConfirmOpts {
                title: "Font settings",
                heading: &heading,
                body: &body,
                confirm_label: if n > 0 {
                    "Restore defaults"
                } else {
                    "OK"
                },
                cancel_label: "Close",
                danger: false,
            },
            &mut repaint,
        );
        if ok && n > 0 {
            let _ = fontdb::show_all();
            self.notice = "Every hidden font is shown again.".into();
            self.load(conn, Some(faces_r));
        }
    }

    fn action_adjust_smoothing(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        text_eng: &mut TextEngine,
        faces_r: &mut FaceRenderer,
        pal: &Palette,
        scale: f32,
    ) {
        let title = "Adjust text smoothing";
        let status = appconf::run_external_cmd(&["nfua-fonts", "--status"]);
        if status.is_none() {
            let sm = nfua_common_rs::theme::font_smoothing().as_str();
            let body = format!(
                "Text smoothing can't be changed here: the font-smoothing command (nfua-fonts) is not installed on this PC. Font smoothing is {sm} now."
            );
            let win_id = self.win.window;
            let win_gc = self.win.gc;
            let win_depth = self.win.depth;
            let surf_ref = &self.surf;
            let mut repaint = || {
                let _ = surf_ref.present(conn, win_id, win_gc, win_depth);
            };
            let open_s = dialogs::show_confirm_dialog(
                conn,
                screen_num,
                win_id,
                text_eng,
                scale,
                pal.light,
                &ConfirmOpts {
                    title,
                    heading: "Font smoothing command not installed",
                    body: &body,
                    confirm_label: "Open Settings",
                    cancel_label: "Close",
                    danger: false,
                },
                &mut repaint,
            );
            if open_s {
                self.launch_or_say(
                    conn,
                    screen_num,
                    text_eng,
                    pal,
                    scale,
                    &["nfua-settings", "--page", "fonts"],
                    "Settings",
                );
            }
            return;
        }

        let mut on = nfua_common_rs::theme::font_smoothing().is_smooth();
        if let Some((0, ref stdout, _)) = status {
            if let Ok(v) = serde_json::from_str::<Value>(stdout) {
                if let Some(s) = v
                    .get("setting")
                    .and_then(|x| x.get("smoothing"))
                    .and_then(Value::as_str)
                {
                    on = s == "on";
                }
            }
        }
        let target_word = if on { "off" } else { "on" };
        let body = format!(
            "Smooth edges of screen fonts makes text look softer (grey-scale smoothing). Off draws hard pixels.\n\nFont smoothing is {} now. Switch it {}?",
            if on { "on" } else { "off" },
            target_word
        );
        let win_id = self.win.window;
        let win_gc = self.win.gc;
        let win_depth = self.win.depth;
        let surf_ref = &self.surf;
        let mut repaint = || {
            let _ = surf_ref.present(conn, win_id, win_gc, win_depth);
        };
        let confirm_lbl = if on { "Turn Off" } else { "Turn On" };
        let ok = dialogs::show_confirm_dialog(
            conn,
            screen_num,
            win_id,
            text_eng,
            scale,
            pal.light,
            &ConfirmOpts {
                title,
                heading: "Smooth edges of screen fonts",
                body: &body,
                confirm_label: confirm_lbl,
                cancel_label: "Cancel",
                danger: false,
            },
            &mut repaint,
        );
        if !ok {
            return;
        }
        match appconf::run_external_cmd(&["nfua-fonts", "--smoothing", target_word]) {
            Some((0, stdout, _)) => {
                text_eng.reload_smoothing();
                faces_r.set_mode(text_eng.mode());
                faces_r.clear_caches();
                let msg = format!(
                    "Font smoothing is now {target_word}. Undo: switch it back here, or run nfua-fonts --undo."
                );
                self.show_info_dialog(
                    conn,
                    screen_num,
                    text_eng,
                    pal,
                    scale,
                    title,
                    &msg,
                    stdout.trim(),
                );
            }
            res => {
                let why = res
                    .map(|(_, o, e)| if !e.trim().is_empty() { e } else { o })
                    .unwrap_or_else(|| "The command nfua-fonts did not run.".to_string());
                self.show_info_dialog(
                    conn,
                    screen_num,
                    text_eng,
                    pal,
                    scale,
                    title,
                    &format!("Font smoothing could not be switched {target_word}; nothing was changed."),
                    why.trim(),
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn launch_or_say(
        &self,
        conn: &RustConnection,
        screen_num: usize,
        text_eng: &mut TextEngine,
        pal: &Palette,
        scale: f32,
        argv: &[&str],
        what: &str,
    ) {
        if appconf::launch_external(argv) {
            return;
        }
        self.show_info_dialog(
            conn,
            screen_num,
            text_eng,
            pal,
            scale,
            what,
            &format!(
                "{what} could not be started: the command {} is not installed on this PC.",
                argv.first().copied().unwrap_or("")
            ),
            "",
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn show_info_dialog(
        &self,
        conn: &RustConnection,
        screen_num: usize,
        text_eng: &mut TextEngine,
        pal: &Palette,
        scale: f32,
        title: &str,
        heading: &str,
        body: &str,
    ) {
        let win_id = self.win.window;
        let win_gc = self.win.gc;
        let win_depth = self.win.depth;
        let surf_ref = &self.surf;
        let mut repaint = || {
            let _ = surf_ref.present(conn, win_id, win_gc, win_depth);
        };
        dialogs::show_confirm_dialog(
            conn,
            screen_num,
            win_id,
            text_eng,
            scale,
            pal.light,
            &ConfirmOpts {
                title,
                heading,
                body,
                confirm_label: "OK",
                cancel_label: "Close",
                danger: false,
            },
            &mut repaint,
        );
    }

    fn show_about(
        &self,
        conn: &RustConnection,
        screen_num: usize,
        text_eng: &mut TextEngine,
        pal: &Palette,
        scale: f32,
    ) {
        let win_id = self.win.window;
        let win_gc = self.win.gc;
        let win_depth = self.win.depth;
        let surf_ref = &self.surf;
        let mut repaint = || {
            let _ = surf_ref.present(conn, win_id, win_gc, win_depth);
        };
        dialogs::show_about_dialog(
            conn,
            screen_num,
            win_id,
            text_eng,
            scale,
            pal.light,
            &AboutInfo {
                app_name: "NFUA Fonts & Font Viewer",
                version: "1.0.0",
                summary: "Preview, install, delete, and show or hide fonts on your computer.",
                bullets: &[
                    "Large icons and sortable Details views at 200% HiDPI",
                    "Drag-and-drop font installation to ~/.local/share/fonts",
                    "Hide/Show via fontconfig conf.d without touching fonts.conf",
                    "Built-in Font Viewer waterfall (12-72 pt) with custom preview text",
                ],
                shortcuts: &[
                    ("Ctrl+F / F3", "Search Fonts"),
                    ("Ctrl+T", "Toggle custom preview text"),
                    ("Alt+D / Ctrl+L", "Edit address bar"),
                    ("Backspace / Alt+Left", "Back"),
                    ("Alt+Up", "Up to Fonts / Control Panel"),
                    ("F5 / Ctrl+R", "Refresh font list"),
                    ("Delete", "Move selected user fonts to Recycle Bin"),
                ],
                footer: "NFUA OS",
            },
            &mut repaint,
        );
    }

    fn show_shortcuts(
        &self,
        conn: &RustConnection,
        screen_num: usize,
        text_eng: &mut TextEngine,
        pal: &Palette,
        scale: f32,
    ) {
        let win_id = self.win.window;
        let win_gc = self.win.gc;
        let win_depth = self.win.depth;
        let surf_ref = &self.surf;
        let mut repaint = || {
            let _ = surf_ref.present(conn, win_id, win_gc, win_depth);
        };
        dialogs::show_shortcuts_dialog(
            conn,
            screen_num,
            win_id,
            text_eng,
            scale,
            pal.light,
            "Keyboard Shortcuts",
            &[
                (
                    "Navigation",
                    &[
                        ("Enter / Double-click", "Open family or preview font"),
                        ("Backspace / Alt+Left", "Go back"),
                        ("Alt+Right", "Go forward"),
                        ("Alt+Up", "Go up"),
                        ("Alt+D / Ctrl+L / F4", "Edit address bar"),
                    ],
                ),
                (
                    "Search & Actions",
                    &[
                        ("Ctrl+F / Ctrl+E / F3", "Focus search box"),
                        ("Ctrl+T", "Custom preview text bar"),
                        ("F5 / Ctrl+R", "Refresh fonts"),
                        ("Delete", "Delete selected user fonts"),
                        ("Ctrl+A", "Select all items"),
                    ],
                ),
            ],
            &mut repaint,
        );
    }

    pub fn status_json(&self) -> Value {
        let has_sel = !self.selected_indices().is_empty();
        let hide_txt = if self.all_selected_hidden() {
            "Show"
        } else {
            "Hide"
        };
        let mut links = vec![
            "home",
            "language",
            "personal",
            "settings",
            "size",
            "smoothing",
        ];
        if self.charmap_cmd.is_some() {
            links.push("charmap");
        }
        links.sort();
        json!({
            "visible": !self.closed,
            "view": self.view.as_str(),
            "level": self.level,
            "search": self.search.text,
            "items": self.entries.len(),
            "families": self.fams.len(),
            "selected": self.selected_names(),
            "refreshes": self.refreshes,
            "drops": self.drops,
            "installing": false,
            "notice": self.notice,
            "commands": {
                "preview": ["Preview", has_sel],
                "delete": ["Delete", has_sel],
                "hide": [hide_txt, has_sel],
            },
            "links": links,
        })
    }

    pub fn save_geometry(&self, conn: &RustConnection, store: &window_geom::WindowGeomStore, scale: f32) {
        if let Some((ox, oy, ow, oh)) =
            window_geom::query_outer_geometry(conn, self.win.root, self.win.window)
        {
            let maxd = window_geom::is_maximized(conn, self.win.window);
            let _ = store.save(
                "main",
                window_geom::SavedGeom::new(ox, oy, ow, oh, maxd, scale),
            );
        }
    }

    pub fn destroy(&mut self, conn: &RustConnection) {
        self.surf.release(conn);
        let _ = conn.free_gc(self.win.gc);
        let _ = conn.destroy_window(self.win.window);
        let _ = conn.flush();
    }
}

pub fn wrap_text(
    text_eng: &mut TextEngine,
    text: &str,
    logical_px: f32,
    scale: f32,
    max_w: i32,
    max_lines: usize,
) -> Vec<String> {
    if max_lines == 0 || max_w <= 0 {
        return Vec::new();
    }
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    for w in words {
        let cand = if cur.is_empty() {
            w.to_string()
        } else {
            format!("{cur} {w}")
        };
        if cur.is_empty() || text_eng.measure_width(&cand, logical_px, scale, FontRole::UiRegular) <= max_w
        {
            cur = cand;
        } else {
            lines.push(cur);
            cur = w.to_string();
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    if lines.len() > max_lines {
        let tail = lines[max_lines - 1..].join(" ");
        lines.truncate(max_lines - 1);
        lines.push(tail);
    }
    lines
        .into_iter()
        .map(|l| text_eng.elide_right(&l, max_w, logical_px, scale, FontRole::UiRegular))
        .collect()
}

/// Notice shown after fonts were moved to the Recycle Bin.
pub fn delete_notice(names: &[String]) -> String {
    match names {
        [one] => format!("Deleted: \u{201c}{one}\u{201d} is in the Recycle Bin; restore it from there to use it again."),
        many => format!(
            "Deleted: {} fonts are in the Recycle Bin; restore them from there to use them again.",
            many.len()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_delete_notice_replaces_stale_text() {
        let one = delete_notice(&["QaTest Sans".to_string()]);
        assert!(one.starts_with("Deleted:") && one.contains("\u{201c}QaTest Sans\u{201d}"));
        assert!(!one.contains("Shown again"));
        let two = delete_notice(&["A".to_string(), "B".to_string()]);
        assert!(two.contains("2 fonts"));
    }

    #[test]
    fn test_details_columns_fit_default_window() {
        assert_eq!(COLS.len(), COL_MIN.len());
        // Default window: 900 logical wide minus the 210 task pane and a 17 px scrollbar.
        let avail = 900.0 - 210.0 - 17.0;
        let w = fit_col_widths(avail);
        assert_eq!(w.len(), COLS.len());
        let sum: f32 = w.iter().sum();
        assert!(sum <= avail, "columns {sum} overflow {avail}: the last ones were unreachable");
        for (got, min) in w.iter().zip(COL_MIN) {
            assert!(*got >= *min - 1.0, "column shrank below its minimum: {got} < {min}");
        }
        // Wide window keeps the defaults untouched.
        let wide = fit_col_widths(2000.0);
        assert_eq!(wide, COLS.iter().map(|c| c.1).collect::<Vec<_>>());
        // Narrower than every minimum: clamp at the minimums instead of going negative.
        assert_eq!(fit_col_widths(100.0), COL_MIN.to_vec());
    }
}
