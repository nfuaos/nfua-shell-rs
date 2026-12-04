//! Pixel-perfect 1:1 NFUA File Explorer MIT-SHM renderer and hit-testing layout.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme;

use crate::archive_fs;
use crate::fs_ops::{self, DirEntryItem, DriveInfo, SortBy, ViewMode};
use crate::icons::ExplorerIcons;
use crate::status_info;
use crate::theme_pal::{ExplorerPalette, FramesSettings, Rgb};

pub fn sp(logical: i32, scale: f32) -> i32 {
    ((logical as f32) * scale).round() as i32
}

#[derive(Debug, Clone)]
pub struct HitRect {
    pub id: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl HitRect {
    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    ThisPc,
    QuickAccess,
    Recent,
    Network,
    Trash,
    Dir(PathBuf),
    Search {
        scope: Option<PathBuf>,
        query: String,
    },
    Archive {
        archive_path: PathBuf,
        inner_dir: String,
    },
}

impl Location {
    pub fn as_dir(&self) -> Option<&PathBuf> {
        match self {
            Self::Dir(p) => Some(p),
            _ => None,
        }
    }

    pub fn as_archive(&self) -> Option<(&PathBuf, &str)> {
        match self {
            Self::Archive { archive_path, inner_dir } => Some((archive_path, inner_dir.as_str())),
            _ => None,
        }
    }

    /// The location of `entry`, a folder listed in `self`.
    pub fn folder_of_entry(&self, entry: &DirEntryItem) -> Self {
        match (self, &entry.archive_member) {
            (Self::Archive { archive_path, .. }, Some(member)) => Self::Archive {
                archive_path: archive_path.clone(),
                inner_dir: member.clone(),
            },
            _ => Self::Dir(entry.path.clone()),
        }
    }

    /// Text for the address bar; typing it again leads back here.
    pub fn address_text(&self) -> String {
        match self {
            Self::Dir(p) => p.display().to_string(),
            Self::Archive { archive_path, inner_dir } => {
                archive_fs::display_address(archive_path, inner_dir).display().to_string()
            }
            _ => self.title(),
        }
    }

    /// Folders open in place in the Details view.
    pub fn has_tree(&self) -> bool {
        matches!(self, Self::Dir(_) | Self::Archive { .. })
    }

    pub fn is_search(&self) -> bool {
        matches!(self, Self::Search { .. })
    }

    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::ThisPc => "pc",
            Self::QuickAccess => "qa",
            Self::Recent => "recent",
            Self::Network => "net",
            Self::Trash => "trash",
            Self::Dir(_) => "dir",
            Self::Search { .. } => "search",
            Self::Archive { .. } => "zip",
        }
    }

    pub fn title(&self) -> String {
        match self {
            Self::ThisPc => "My PC".into(),
            Self::QuickAccess => "Quick access".into(),
            Self::Recent => "Recent files".into(),
            Self::Network => "Network".into(),
            Self::Trash => "Recycle Bin".into(),
            Self::Dir(p) => {
                if p == Path::new("/") {
                    "Local Disk (C:)".into()
                } else {
                    p.file_name()
                        .and_then(|s| s.to_str())
                        .map(str::to_string)
                        .unwrap_or_else(|| p.display().to_string())
                }
            }
            Self::Search { scope, query } => {
                let where_lbl = scope
                    .as_ref()
                    .and_then(|p| p.file_name().and_then(|s| s.to_str()))
                    .unwrap_or("My PC");
                if query.trim().is_empty() {
                    format!("Search Results in {where_lbl}")
                } else {
                    format!("Search Results in {where_lbl}: {}", query.trim())
                }
            }
            Self::Archive { archive_path, inner_dir } => {
                if !inner_dir.is_empty() {
                    inner_dir
                        .rsplit('/')
                        .next()
                        .unwrap_or(inner_dir)
                        .to_string()
                } else {
                    archive_path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .map(str::to_string)
                        .unwrap_or_else(|| archive_path.display().to_string())
                }
            }
        }
    }

    pub fn title_with_drives(&self, local: &[DriveInfo], net: &[DriveInfo]) -> String {
        if let Self::Dir(p) = self {
            if let Some(d) = fs_ops::drive_at(p, local, net) {
                return d.name.clone();
            }
        }
        self.title()
    }

    pub fn icon_name(&self) -> String {
        match self {
            Self::ThisPc => "this_pc".into(),
            Self::QuickAccess => "quick_access".into(),
            Self::Recent => "qa_recent".into(),
            Self::Network => "network".into(),
            Self::Trash => {
                if fs_ops::trash_is_nonempty() {
                    "trash_full".into()
                } else {
                    "trash_empty".into()
                }
            }
            Self::Dir(p) => fs_ops::icon_name_for(p, "", true),
            Self::Search { .. } => "this_pc".into(),
            Self::Archive { inner_dir, .. } => {
                if inner_dir.is_empty() {
                    "zip_folder".into()
                } else {
                    "folder".into()
                }
            }
        }
    }

    pub fn icon_with_drives(&self, local: &[DriveInfo], net: &[DriveInfo]) -> String {
        if let Self::Dir(p) = self {
            if let Some(d) = fs_ops::drive_at(p, local, net) {
                return d.icon_name().to_string();
            }
        }
        self.icon_name()
    }
}

#[derive(Debug, Clone)]
pub struct ExplorerTab {
    pub loc: Location,
    pub pre_search_loc: Option<Location>,
    pub view: ViewMode,
    pub sort: SortBy,
    pub sort_desc: bool,
    pub entries: Vec<DirEntryItem>,
    pub entry_depths: Vec<u8>,
    pub expanded_dirs: HashSet<PathBuf>,
    pub filtered: Vec<usize>,
    pub filter: String,
    pub quick_filter: String,
    pub quick_filter_open: bool,
    pub deep_search_active: bool,
    pub selected: HashSet<usize>,
    pub anchor: Option<usize>,
    pub scroll: i32,
    pub back: Vec<Location>,
    pub fwd: Vec<Location>,
    pub last_load_ms: f64,
    /// The archive shown here is still being read; reload when its index is ready.
    pub archive_loading: bool,
    /// Why the archive shown here has nothing to show.
    pub load_error: Option<String>,
}

impl ExplorerTab {
    pub fn new(
        loc: Location,
        show_hidden: bool,
        view: ViewMode,
        sort: SortBy,
        sort_desc: bool,
        folders_first: bool,
    ) -> Self {
        let mut t = Self {
            loc: loc.clone(),
            pre_search_loc: None,
            view: if loc == Location::ThisPc { ViewMode::ThisPc } else { view },
            sort,
            sort_desc,
            entries: Vec::new(),
            entry_depths: Vec::new(),
            expanded_dirs: HashSet::new(),
            filtered: Vec::new(),
            filter: String::new(),
            quick_filter: String::new(),
            quick_filter_open: false,
            deep_search_active: loc.is_search(),
            selected: HashSet::new(),
            anchor: None,
            scroll: 0,
            back: Vec::new(),
            fwd: Vec::new(),
            last_load_ms: 0.0,
            archive_loading: false,
            load_error: None,
        };
        t.reload(show_hidden, folders_first);
        t
    }

    pub fn entry_depth(&self, idx: usize) -> u8 {
        self.entry_depths.get(idx).copied().unwrap_or(0)
    }

    pub fn is_expanded(&self, path: &Path) -> bool {
        self.expanded_dirs.contains(path)
    }

    pub fn parent_idx_of(&self, idx: usize) -> Option<usize> {
        let d = self.entry_depth(idx);
        if d == 0 {
            return None;
        }
        (0..idx).rev().find(|&i| self.entry_depth(i) < d)
    }

    pub fn expand_dir(&mut self, idx: usize, show_hidden: bool, folders_first: bool) -> bool {
        let Some(entry) = self.entries.get(idx) else {
            return false;
        };
        if !entry.is_dir || entry.is_symlink {
            return false;
        }
        let depth = self.entry_depth(idx);
        if depth >= 4 {
            return false;
        }
        let dir_path = entry.path.clone();
        if self.expanded_dirs.contains(&dir_path) {
            return false;
        }
        let children = match self.loc.folder_of_entry(entry) {
            Location::Archive { archive_path, inner_dir } => {
                let found =
                    archive_fs::list_for_window(&archive_path, &inner_dir, None, self.sort, self.sort_desc, folders_first);
                match found {
                    Some(Ok(items)) => items,
                    _ => return false,
                }
            }
            _ => fs_ops::list_directory(&dir_path, show_hidden, self.sort, self.sort_desc, folders_first).0,
        };
        self.expanded_dirs.insert(dir_path);
        if self.entry_depths.len() < self.entries.len() {
            self.entry_depths.resize(self.entries.len(), 0);
        }
        let sel_paths: HashSet<PathBuf> = self.selected_paths().into_iter().collect();
        let anchor_path = self.anchor.and_then(|i| self.entries.get(i)).map(|e| e.path.clone());
        let insert_at = idx + 1;
        let child_depth = depth + 1;
        let n_children = children.len();
        self.entries.splice(insert_at..insert_at, children);
        self.entry_depths
            .splice(insert_at..insert_at, std::iter::repeat_n(child_depth, n_children));
        self.apply_filter();
        self.restore_selection_by_paths(&sel_paths, anchor_path.as_deref());
        true
    }

    pub fn collapse_dir(&mut self, idx: usize) -> bool {
        let Some(entry) = self.entries.get(idx) else {
            return false;
        };
        let dir_path = entry.path.clone();
        if !self.expanded_dirs.remove(&dir_path) {
            return false;
        }
        if self.entry_depths.len() < self.entries.len() {
            self.entry_depths.resize(self.entries.len(), 0);
        }
        let base_depth = self.entry_depth(idx);
        let mut end = idx + 1;
        while end < self.entries.len() && self.entry_depth(end) > base_depth {
            if self.entries[end].is_dir {
                self.expanded_dirs.remove(&self.entries[end].path);
            }
            end += 1;
        }
        let sel_paths: HashSet<PathBuf> = self.selected_paths().into_iter().collect();
        let anchor_path = self.anchor.and_then(|i| self.entries.get(i)).map(|e| e.path.clone());
        if end > idx + 1 {
            self.entries.drain(idx + 1..end);
            self.entry_depths.drain(idx + 1..end);
        }
        self.apply_filter();
        self.restore_selection_by_paths(&sel_paths, anchor_path.as_deref());
        true
    }

    pub fn toggle_expand_dir(&mut self, idx: usize, show_hidden: bool, folders_first: bool) -> bool {
        let Some(entry) = self.entries.get(idx) else {
            return false;
        };
        if !entry.is_dir {
            return false;
        }
        if self.expanded_dirs.contains(&entry.path) {
            self.collapse_dir(idx)
        } else {
            self.expand_dir(idx, show_hidden, folders_first)
        }
    }

    fn reapply_expanded_dirs(&mut self, show_hidden: bool, folders_first: bool) {
        self.entry_depths = vec![0; self.entries.len()];
        if self.expanded_dirs.is_empty() || !self.loc.has_tree() {
            return;
        }
        let wanted = self.expanded_dirs.clone();
        self.expanded_dirs.clear();
        let mut i = 0;
        while i < self.entries.len() {
            let p = self.entries[i].path.clone();
            if self.entries[i].is_dir && wanted.contains(&p) {
                let _ = self.expand_dir(i, show_hidden, folders_first);
            }
            i += 1;
        }
    }

    pub fn reload(&mut self, show_hidden: bool, folders_first: bool) {
        self.reload_with_mapped(show_hidden, folders_first, &[]);
    }

    pub fn reload_with_mapped(
        &mut self,
        show_hidden: bool,
        folders_first: bool,
        mapped: &[crate::netmap::MappedEntry],
    ) {
        let sel_paths: HashSet<PathBuf> = self.selected_paths().into_iter().collect();
        let anchor_path: Option<PathBuf> = self
            .anchor
            .and_then(|i| self.entries.get(i))
            .map(|e| e.path.clone());

        // Enter in the search box looks through all folders of an archive.
        let archive_query = (self.deep_search_active && !self.filter.trim().is_empty())
            .then(|| self.filter.trim().to_string());
        self.deep_search_active = self.loc.is_search();
        self.archive_loading = false;
        self.load_error = None;
        match &self.loc {
            Location::ThisPc | Location::QuickAccess => {
                self.entries.clear();
                self.filtered.clear();
                self.last_load_ms = 0.0;
            }
            Location::Recent => {
                let t0 = std::time::Instant::now();
                self.entries = fs_ops::list_recent_files();
                self.last_load_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
                self.apply_filter();
            }
            Location::Network => {
                let t0 = std::time::Instant::now();
                self.entries = fs_ops::list_network_entries(mapped);
                fs_ops::sort_entries(&mut self.entries, self.sort, self.sort_desc, folders_first);
                self.last_load_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
                self.apply_filter();
            }
            Location::Search { .. } => {
                // Keep search results intact; drop deleted files and refresh existing metadata in place.
                let refreshed: Vec<DirEntryItem> = self
                    .entries
                    .iter()
                    .filter_map(|e| fs_ops::entry_from_path(&e.path))
                    .collect();
                self.entries = refreshed;
                fs_ops::sort_entries(&mut self.entries, self.sort, self.sort_desc, folders_first);
                self.apply_filter();
            }
            Location::Trash => {
                self.entries = fs_ops::list_trash();
                self.last_load_ms = 0.5;
                self.apply_filter();
            }
            Location::Dir(p) => {
                let (entries, ms) =
                    fs_ops::list_directory(p, show_hidden, self.sort, self.sort_desc, folders_first);
                self.entries = entries;
                self.entry_depths = vec![0; self.entries.len()];
                self.last_load_ms = ms;
                self.reapply_expanded_dirs(show_hidden, folders_first);
                self.apply_filter();
            }
            Location::Archive { archive_path, inner_dir } => {
                let t0 = std::time::Instant::now();
                self.deep_search_active = archive_query.is_some();
                self.entries = match archive_fs::list_for_window(
                    archive_path,
                    inner_dir,
                    archive_query.as_deref(),
                    self.sort,
                    self.sort_desc,
                    folders_first,
                ) {
                    Some(Ok(items)) => items,
                    Some(Err(e)) => {
                        self.load_error = Some(e);
                        Vec::new()
                    }
                    None => {
                        self.archive_loading = true;
                        Vec::new()
                    }
                };
                self.entry_depths = vec![0; self.entries.len()];
                if !self.deep_search_active {
                    self.reapply_expanded_dirs(show_hidden, folders_first);
                }
                self.last_load_ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
                self.apply_filter();
            }
        }

        if !sel_paths.is_empty() || anchor_path.is_some() {
            self.restore_selection_by_paths(&sel_paths, anchor_path.as_deref());
        }
    }

    /// Show the archive once its index has arrived. `true` asks for a repaint.
    pub fn poll_archive(&mut self, show_hidden: bool, folders_first: bool) -> bool {
        let ready = match &self.loc {
            Location::Archive { archive_path, .. } if self.archive_loading => archive_fs::is_index_ready(archive_path),
            _ => false,
        };
        if ready {
            self.reload(show_hidden, folders_first);
        }
        ready
    }

    /// What an empty content area says.
    pub fn empty_message(&self, search_loading: bool) -> &str {
        if let Some(e) = &self.load_error {
            e
        } else if self.archive_loading {
            "Opening the archive..."
        } else if search_loading && self.loc.is_search() {
            "Searching..."
        } else if self.loc.is_search() || !self.filter.is_empty() || !self.quick_filter.is_empty() {
            "No items match your search."
        } else if self.loc == Location::Recent {
            "No recent files yet."
        } else if self.loc == Location::Network {
            "No network locations found."
        } else {
            "This folder is empty."
        }
    }

    pub fn restore_selection_by_paths(
        &mut self,
        sel_paths: &HashSet<PathBuf>,
        anchor_path: Option<&Path>,
    ) {
        self.selected.clear();
        for &idx in &self.filtered {
            if let Some(e) = self.entries.get(idx) {
                if sel_paths.contains(&e.path) {
                    self.selected.insert(idx);
                }
            }
        }
        self.anchor = anchor_path.and_then(|ap| {
            self.filtered
                .iter()
                .copied()
                .find(|&idx| self.entries.get(idx).is_some_and(|e| e.path == ap))
        });
    }

    pub fn sort_preserving_selection(&mut self, folders_first: bool) {
        let sel_paths: HashSet<PathBuf> = self.selected_paths().into_iter().collect();
        let anchor_path: Option<PathBuf> = self
            .anchor
            .and_then(|i| self.entries.get(i))
            .map(|e| e.path.clone());
        if !self.expanded_dirs.is_empty() && self.entry_depths.len() == self.entries.len() {
            let mut top_only = Vec::new();
            for (e, d) in self.entries.drain(..).zip(self.entry_depths.drain(..)) {
                if d == 0 {
                    top_only.push(e);
                }
            }
            self.entries = top_only;
            fs_ops::sort_entries(&mut self.entries, self.sort, self.sort_desc, folders_first);
            self.reapply_expanded_dirs(false, folders_first);
        } else {
            fs_ops::sort_entries(&mut self.entries, self.sort, self.sort_desc, folders_first);
            self.entry_depths = vec![0; self.entries.len()];
        }
        self.apply_filter();
        self.restore_selection_by_paths(&sel_paths, anchor_path.as_deref());
    }

    pub fn navigate(
        &mut self,
        next: Location,
        show_hidden: bool,
        default_view: ViewMode,
        folders_first: bool,
        record: bool,
    ) {
        self.navigate_with_mapped(next, show_hidden, default_view, folders_first, record, &[]);
    }

    pub fn navigate_with_mapped(
        &mut self,
        next: Location,
        show_hidden: bool,
        default_view: ViewMode,
        folders_first: bool,
        record: bool,
        mapped: &[crate::netmap::MappedEntry],
    ) {
        if record && self.loc != next {
            self.back.push(self.loc.clone());
            if self.back.len() > 64 {
                self.back.remove(0);
            }
            self.fwd.clear();
        }
        if self.loc != next {
            self.expanded_dirs.clear();
        }
        self.loc = next.clone();
        if !next.is_search() {
            self.pre_search_loc = None;
            self.filter.clear();
        }
        self.deep_search_active = next.is_search();
        if next == Location::ThisPc {
            self.view = ViewMode::ThisPc;
        } else if self.view == ViewMode::ThisPc {
            self.view = if default_view == ViewMode::ThisPc {
                ViewMode::Details
            } else {
                default_view
            };
        }
        self.quick_filter.clear();
        self.quick_filter_open = false;
        self.scroll = 0;
        self.selected.clear();
        self.anchor = None;
        self.reload_with_mapped(show_hidden, folders_first, mapped);
    }

    pub fn apply_filter(&mut self) {
        let q_search = if self.loc.is_search() {
            String::new()
        } else {
            self.filter.trim().to_lowercase()
        };
        let q_local = self.quick_filter.trim().to_lowercase();
        if q_search.is_empty() && q_local.is_empty() {
            self.filtered = (0..self.entries.len()).collect();
        } else {
            self.filtered = self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| {
                    (q_search.is_empty() || e.name_lower.contains(&q_search))
                        && (q_local.is_empty() || e.name_lower.contains(&q_local))
                })
                .map(|(i, _)| i)
                .collect();
        }
        self.selected.retain(|&idx| self.filtered.contains(&idx));
    }

    pub fn selected_paths(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for &idx in &self.filtered {
            if self.selected.contains(&idx) {
                if let Some(e) = self.entries.get(idx) {
                    out.push(e.path.clone());
                }
            }
        }
        out
    }

    /// Select the rows of these archive members (after a change to the archive), if listed.
    pub fn select_archive_members(&mut self, members: &[String]) {
        let hits: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.archive_member.as_ref().is_some_and(|m| members.contains(m)))
            .map(|(i, _)| i)
            .collect();
        if hits.is_empty() {
            return;
        }
        self.selected = hits.iter().copied().collect();
        self.anchor = hits.first().copied();
    }

    pub fn selected_entries(&self) -> Vec<&DirEntryItem> {
        let mut out = Vec::new();
        for &idx in &self.filtered {
            if self.selected.contains(&idx) {
                if let Some(e) = self.entries.get(idx) {
                    out.push(e);
                }
            }
        }
        out
    }
}

/// Full inline file/folder rename editor state (char-indexed for safe UTF-8 / Cyrillic editing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineRename {
    pub idx: usize,
    pub text: String,
    /// Caret position in Unicode scalar values (`0..=self.char_len()`).
    pub cursor: usize,
    /// Selection anchor in Unicode scalar values; active selection is `min..max`.
    pub sel_anchor: usize,
}

impl InlineRename {
    /// Start inline rename on `idx`: selects stem-only for files with an extension,
    /// and the entire name for folders (or dot-files without a second dot).
    pub fn start(idx: usize, name: &str, is_dir: bool) -> Self {
        let total = name.chars().count();
        let sel_end = if is_dir {
            total
        } else {
            match name.rfind('.') {
                Some(dot_b) if dot_b > 0 => name[..dot_b].chars().count(),
                _ => total,
            }
        };
        Self {
            idx,
            text: name.to_string(),
            cursor: sel_end,
            sel_anchor: 0,
        }
    }

    pub fn char_len(&self) -> usize {
        self.text.chars().count()
    }

    pub fn char_to_byte(&self, ci: usize) -> usize {
        self.text
            .char_indices()
            .nth(ci)
            .map(|(b, _)| b)
            .unwrap_or(self.text.len())
    }

    pub fn sel_range(&self) -> (usize, usize) {
        let len = self.char_len();
        let a = self.sel_anchor.min(len);
        let b = self.cursor.min(len);
        if a <= b { (a, b) } else { (b, a) }
    }

    pub fn has_selection(&self) -> bool {
        let (a, b) = self.sel_range();
        a < b
    }

    pub fn selected_text(&self) -> &str {
        let (a, b) = self.sel_range();
        if a >= b {
            return "";
        }
        let ba = self.char_to_byte(a);
        let bb = self.char_to_byte(b);
        &self.text[ba..bb]
    }

    pub fn delete_selection(&mut self) -> bool {
        let (a, b) = self.sel_range();
        if a >= b {
            return false;
        }
        let ba = self.char_to_byte(a);
        let bb = self.char_to_byte(b);
        self.text.replace_range(ba..bb, "");
        self.cursor = a;
        self.sel_anchor = a;
        true
    }

    pub fn insert_char(&mut self, ch: char) -> bool {
        if ch == '/' || ch == '\0' || ch == '\r' || ch == '\n' {
            return false;
        }
        self.delete_selection();
        let b = self.char_to_byte(self.cursor);
        self.text.insert(b, ch);
        self.cursor += 1;
        self.sel_anchor = self.cursor;
        true
    }

    pub fn insert_str(&mut self, s: &str) -> bool {
        let cleaned: String = s
            .chars()
            .filter(|&c| c != '/' && c != '\0' && c != '\r' && c != '\n')
            .collect();
        if cleaned.is_empty() {
            return false;
        }
        self.delete_selection();
        let b = self.char_to_byte(self.cursor);
        let added = cleaned.chars().count();
        self.text.insert_str(b, &cleaned);
        self.cursor += added;
        self.sel_anchor = self.cursor;
        true
    }

    pub fn backspace(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        if self.cursor == 0 {
            return false;
        }
        let b0 = self.char_to_byte(self.cursor - 1);
        let b1 = self.char_to_byte(self.cursor);
        self.text.replace_range(b0..b1, "");
        self.cursor -= 1;
        self.sel_anchor = self.cursor;
        true
    }

    pub fn backspace_word(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        if self.cursor == 0 {
            return false;
        }
        let chars: Vec<char> = self.text.chars().collect();
        let mut p = self.cursor.min(chars.len());
        while p > 0 && !chars[p - 1].is_alphanumeric() {
            p -= 1;
        }
        while p > 0 && chars[p - 1].is_alphanumeric() {
            p -= 1;
        }
        let b0 = self.char_to_byte(p);
        let b1 = self.char_to_byte(self.cursor);
        self.text.replace_range(b0..b1, "");
        self.cursor = p;
        self.sel_anchor = p;
        true
    }

    pub fn delete_forward(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        let len = self.char_len();
        if self.cursor >= len {
            return false;
        }
        let b0 = self.char_to_byte(self.cursor);
        let b1 = self.char_to_byte(self.cursor + 1);
        self.text.replace_range(b0..b1, "");
        self.sel_anchor = self.cursor;
        true
    }

    pub fn move_left(&mut self, extend: bool) {
        if !extend && self.has_selection() {
            let (a, _) = self.sel_range();
            self.cursor = a;
            self.sel_anchor = a;
            return;
        }
        self.cursor = self.cursor.saturating_sub(1);
        if !extend {
            self.sel_anchor = self.cursor;
        }
    }

    pub fn move_right(&mut self, extend: bool) {
        let len = self.char_len();
        if !extend && self.has_selection() {
            let (_, b) = self.sel_range();
            self.cursor = b;
            self.sel_anchor = b;
            return;
        }
        self.cursor = (self.cursor + 1).min(len);
        if !extend {
            self.sel_anchor = self.cursor;
        }
    }

    pub fn move_home(&mut self, extend: bool) {
        self.cursor = 0;
        if !extend {
            self.sel_anchor = 0;
        }
    }

    pub fn move_end(&mut self, extend: bool) {
        let len = self.char_len();
        self.cursor = len;
        if !extend {
            self.sel_anchor = len;
        }
    }

    pub fn select_all(&mut self) {
        self.sel_anchor = 0;
        self.cursor = self.char_len();
    }

    pub fn set_cursor_at(&mut self, ci: usize, extend: bool) {
        let clamped = ci.min(self.char_len());
        self.cursor = clamped;
        if !extend {
            self.sel_anchor = clamped;
        }
    }
}

/// Wrap an icon-grid label onto up to 2 centered lines.
/// Prefers breaking after spaces / hyphens / underscores when reasonable,
/// falls back to character wrapping (so long filenames like `Snip_20261107_231430_2.png`
/// wrap cleanly onto 2 lines instead of truncating on line 1), and elides with `"..."`
/// ONLY at the end of line 2 when line 2 still exceeds `max_w`.
pub fn wrap_icon_label<F>(label: &str, max_w: i32, mut measure: F) -> Vec<String>
where
    F: FnMut(&str) -> i32,
{
    if label.is_empty() || max_w <= 0 {
        return vec![String::new()];
    }
    if measure(label) <= max_w {
        return vec![label.to_string()];
    }

    // Find maximum character prefix that fits on line 1
    let mut fit_byte = 0usize;
    let mut first_end = 0usize;
    for (idx, (b, ch)) in label.char_indices().enumerate() {
        let end = b + ch.len_utf8();
        if idx == 0 {
            first_end = end;
        }
        if measure(&label[..end]) <= max_w {
            fit_byte = end;
        } else {
            break;
        }
    }
    if fit_byte == 0 {
        fit_byte = first_end.max(1);
    }

    // Prefer a clean break (space, hyphen, underscore) in the latter 65% of line 1
    let line1_cand = &label[..fit_byte];
    let mut break_byte = fit_byte;
    let min_keep = fit_byte / 3;
    if let Some(pos) = line1_cand.rfind([' ', '-', '_']) {
        let ch = line1_cand[pos..].chars().next().unwrap_or(' ');
        let keep_end = if ch == ' ' { pos } else { pos + ch.len_utf8() };
        if keep_end >= min_keep && keep_end < fit_byte {
            break_byte = keep_end;
        }
    }

    let line1 = label[..break_byte].trim_end().to_string();
    let rest_raw = &label[break_byte..];
    let rest = rest_raw.trim_start();
    if rest.is_empty() {
        return vec![line1];
    }

    if measure(rest) <= max_w {
        return vec![line1, rest.to_string()];
    }

    // Elide ONLY the end of line 2 with "..."
    let ell = "...";
    let mut best = ell.to_string();
    for (b, ch) in rest.char_indices() {
        let end = b + ch.len_utf8();
        let cand = format!("{}{ell}", &rest[..end]);
        if measure(&cand) <= max_w {
            best = cand;
        } else {
            break;
        }
    }
    vec![line1, best]
}

/// Reusable single-line text editor state (used by Address Bar edit mode, allowing `/` paths).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineEditState {
    pub text: String,
    pub cursor: usize,
    pub sel_anchor: usize,
}

impl LineEditState {
    pub fn from_selected(text: String) -> Self {
        let len = text.chars().count();
        Self {
            text,
            cursor: len,
            sel_anchor: 0,
        }
    }

    pub fn from_end(text: String) -> Self {
        let len = text.chars().count();
        Self {
            text,
            cursor: len,
            sel_anchor: len,
        }
    }

    pub fn set_text_end(&mut self, text: String) {
        let len = text.chars().count();
        self.text = text;
        self.cursor = len;
        self.sel_anchor = len;
    }

    pub fn char_len(&self) -> usize {
        self.text.chars().count()
    }

    pub fn char_to_byte(&self, ci: usize) -> usize {
        self.text
            .char_indices()
            .nth(ci)
            .map(|(b, _)| b)
            .unwrap_or(self.text.len())
    }

    pub fn sel_range(&self) -> (usize, usize) {
        let len = self.char_len();
        let a = self.sel_anchor.min(len);
        let b = self.cursor.min(len);
        if a <= b { (a, b) } else { (b, a) }
    }

    pub fn has_selection(&self) -> bool {
        let (a, b) = self.sel_range();
        a < b
    }

    pub fn selected_text(&self) -> &str {
        let (a, b) = self.sel_range();
        if a >= b {
            return "";
        }
        &self.text[self.char_to_byte(a)..self.char_to_byte(b)]
    }

    pub fn delete_selection(&mut self) -> bool {
        let (a, b) = self.sel_range();
        if a >= b {
            return false;
        }
        let ba = self.char_to_byte(a);
        let bb = self.char_to_byte(b);
        self.text.replace_range(ba..bb, "");
        self.cursor = a;
        self.sel_anchor = a;
        true
    }

    pub fn insert_char(&mut self, ch: char) -> bool {
        if ch == '\0' || ch == '\r' || ch == '\n' {
            return false;
        }
        self.delete_selection();
        let b = self.char_to_byte(self.cursor);
        self.text.insert(b, ch);
        self.cursor += 1;
        self.sel_anchor = self.cursor;
        true
    }

    pub fn insert_str(&mut self, s: &str) -> bool {
        let cleaned: String = s
            .chars()
            .filter(|&c| c != '\0' && c != '\r' && c != '\n')
            .collect();
        if cleaned.is_empty() {
            return false;
        }
        self.delete_selection();
        let b = self.char_to_byte(self.cursor);
        let added = cleaned.chars().count();
        self.text.insert_str(b, &cleaned);
        self.cursor += added;
        self.sel_anchor = self.cursor;
        true
    }

    pub fn backspace(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        if self.cursor == 0 {
            return false;
        }
        let b0 = self.char_to_byte(self.cursor - 1);
        let b1 = self.char_to_byte(self.cursor);
        self.text.replace_range(b0..b1, "");
        self.cursor -= 1;
        self.sel_anchor = self.cursor;
        true
    }

    pub fn backspace_word(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        if self.cursor == 0 {
            return false;
        }
        let chars: Vec<char> = self.text.chars().collect();
        let mut p = self.cursor.min(chars.len());
        while p > 0 && !chars[p - 1].is_alphanumeric() {
            p -= 1;
        }
        while p > 0 && chars[p - 1].is_alphanumeric() {
            p -= 1;
        }
        let b0 = self.char_to_byte(p);
        let b1 = self.char_to_byte(self.cursor);
        self.text.replace_range(b0..b1, "");
        self.cursor = p;
        self.sel_anchor = p;
        true
    }

    pub fn delete_forward(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        let len = self.char_len();
        if self.cursor >= len {
            return false;
        }
        let b0 = self.char_to_byte(self.cursor);
        let b1 = self.char_to_byte(self.cursor + 1);
        self.text.replace_range(b0..b1, "");
        self.sel_anchor = self.cursor;
        true
    }

    pub fn move_left(&mut self, extend: bool) {
        if !extend && self.has_selection() {
            let (a, _) = self.sel_range();
            self.cursor = a;
            self.sel_anchor = a;
            return;
        }
        self.cursor = self.cursor.saturating_sub(1);
        if !extend {
            self.sel_anchor = self.cursor;
        }
    }

    pub fn move_right(&mut self, extend: bool) {
        let len = self.char_len();
        if !extend && self.has_selection() {
            let (_, b) = self.sel_range();
            self.cursor = b;
            self.sel_anchor = b;
            return;
        }
        self.cursor = (self.cursor + 1).min(len);
        if !extend {
            self.sel_anchor = self.cursor;
        }
    }

    pub fn move_home(&mut self, extend: bool) {
        self.cursor = 0;
        if !extend {
            self.sel_anchor = 0;
        }
    }

    pub fn move_end(&mut self, extend: bool) {
        let len = self.char_len();
        self.cursor = len;
        if !extend {
            self.sel_anchor = len;
        }
    }

    pub fn select_all(&mut self) {
        self.sel_anchor = 0;
        self.cursor = self.char_len();
    }
}

pub struct RenderState<'a> {
    pub tabs: &'a [ExplorerTab],
    pub active_tab: usize,
    pub pins: &'a [PathBuf],
    pub local_drives: &'a [DriveInfo],
    pub net_drives: &'a [DriveInfo],
    pub collapsed_groups: &'a HashSet<String>,
    pub nav_visible: bool,
    pub nav_width_log: i32,
    pub nav_scroll: i32,
    pub col_widths_log: [i32; 4],
    pub native_frame: bool,
    pub maximized: bool,
    pub active_window: bool,
    pub frames: &'a FramesSettings,
    pub hover_id: Option<&'a str>,
    pub open_menu_tab: Option<&'a str>,
    pub selected_drive_key: Option<&'a str>,
    pub cut_paths: &'a HashSet<PathBuf>,
    pub show_ext: bool,
    pub folder_previews: bool,
    pub qa_expanded: bool,
    pub pc_expanded: bool,
    pub addr_editing: bool,
    pub addr_edit: &'a LineEditState,
    pub search_focused: bool,
    pub search_select_all: bool,
    pub search_loading: bool,
    pub quick_filter_open: bool,
    pub quick_filter: &'a str,
    pub type_ahead_badge: Option<&'a str>,
    pub inline_rename: Option<&'a InlineRename>,
    pub dragging_zoom: bool,
    pub dragging_nav_scroll: bool,
    pub dragging_content_scroll: bool,
    pub rubber_band: Option<(i32, i32, i32, i32)>,
    pub status_notice: Option<&'a str>,
    pub show_col_tags: bool,
    pub show_col_rating: bool,
    pub details_pane: Option<&'a crate::panels_ui::DetailsPaneState>,
    pub secondary_tab: Option<&'a ExplorerTab>,
    pub active_pane: usize,
    pub ntfs_banner: Option<&'a crate::panels_ui::NtfsBannerInfo>,
}

#[derive(Default)]
pub struct LayoutOutput {
    pub hits: Vec<HitRect>,
    pub menubar_rects: Vec<(String, i32, i32, i32, i32)>,
    pub content_rect: (i32, i32, i32, i32),
    pub pane2_content_rect: Option<(i32, i32, i32, i32)>,
    pub details_pane_rect: Option<(i32, i32, i32, i32)>,
    pub nav_rect: (i32, i32, i32, i32),
    pub nav_sb_rect: (i32, i32, i32, i32),
    pub nav_sb: Option<VScrollbar>,
    pub nav_max_scroll: i32,
    pub content_sb_rect: (i32, i32, i32, i32),
    pub content_sb: Option<VScrollbar>,
    pub pane2_sb: Option<VScrollbar>,
    pub splitter_rect: (i32, i32, i32, i32),
    pub addr_rect: (i32, i32, i32, i32),
    pub search_rect: (i32, i32, i32, i32),
    pub slider_rect: (i32, i32, i32, i32),
    pub rename_rect: Option<(i32, i32, i32, i32)>,
    pub item_rects: Vec<(usize, i32, i32, i32, i32)>,
    pub pane2_item_rects: Vec<(usize, i32, i32, i32, i32)>,
    pub max_scroll: i32,
    pub pane2_max_scroll: i32,
    pub visible_cols: i32,
    pub visible_rows: i32,
    pub pane2_visible_cols: i32,
    pub pane2_visible_rows: i32,
    pub title_h_px: i32,
}

const FONT_LOGICAL_PX: f32 = 12.0; // 9pt @ 96 DPI -> 24px @ 200% HiDPI

#[allow(clippy::too_many_arguments)]
fn draw_vcentered(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    s: &str,
    x: i32,
    box_y: i32,
    box_h: i32,
    clip_max_x: i32,
    scale: f32,
    col: Rgb,
) -> i32 {
    let (asc, desc, _) = text.line_metrics(FONT_LOGICAL_PX, scale, FontRole::UiRegular);
    let baseline = box_y + (box_h + asc - desc) / 2;
    surf.draw_text(text, x, baseline, clip_max_x, s, FONT_LOGICAL_PX, scale, FontRole::UiRegular, col)
}

/// Compute horizontal pixel scroll offset inside an inline rename box so the caret stays visible.
fn rename_scroll_x(text: &mut TextEngine, rename: &InlineRename, inner_w: i32, scale: f32) -> i32 {
    let cur_b = rename.char_to_byte(rename.cursor);
    let cur_px = text.measure_width(&rename.text[..cur_b], FONT_LOGICAL_PX, scale, FontRole::UiRegular);
    let pad = sp(4, scale);
    if cur_px > inner_w - pad {
        (cur_px - (inner_w - pad)).max(0)
    } else {
        0
    }
}

/// Map a mouse X coordinate inside `rename_rect` back to the nearest char index in `rename.text`.
pub fn rename_cursor_from_click(
    text: &mut TextEngine,
    rename: &InlineRename,
    rename_rect: (i32, i32, i32, i32),
    mx: i32,
    scale: f32,
) -> usize {
    let pad_x = sp(4, scale);
    let inner_w = (rename_rect.2 - pad_x * 2).max(16);
    let scroll_x = rename_scroll_x(text, rename, inner_w, scale);
    let rel_x = (mx - (rename_rect.0 + pad_x) + scroll_x).max(0);
    let mut best_ci = 0usize;
    let mut best_dist = rel_x;
    let mut prev_w = 0i32;
    for (ci, (b, ch)) in rename.text.char_indices().enumerate() {
        let end = b + ch.len_utf8();
        let w = text.measure_width(&rename.text[..end], FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        let d_cur = (rel_x - w).abs();
        if d_cur <= best_dist {
            best_dist = d_cur;
            best_ci = ci + 1;
        }
        if prev_w > rel_x {
            break;
        }
        prev_w = w;
    }
    best_ci
}

/// Compute the grid icon-view inline rename box `(x, y, w, h)`:
/// - Fits cleanly inside the tile (`cx + 2px`, width `bw - 4px`) when the text fits.
/// - Expands gracefully centered around the tile ONLY when the measured text + padding
///   exceeds `bw - 4px`, clamped strictly to the usable content pane width.
#[allow(clippy::too_many_arguments)]
pub fn grid_inline_rename_rect(
    cx: i32,
    bw: i32,
    lbl_y: i32,
    rx: i32,
    ry: i32,
    usable_w: i32,
    rh: i32,
    measured_text_w: i32,
    scale: f32,
) -> (i32, i32, i32, i32) {
    let margin = sp(2, scale);
    let base_w = (bw - margin * 2).max(sp(40, scale));
    let needed_w = measured_text_w + sp(14, scale);
    let max_w = (usable_w - margin * 2).max(base_w);
    let want_w = if needed_w <= base_w {
        base_w
    } else {
        needed_w.min(max_w)
    };
    let bx = if want_w == base_w {
        (cx + margin).clamp(rx + margin, (rx + usable_w - want_w - margin).max(rx + margin))
    } else {
        (cx + (bw - want_w) / 2).clamp(rx + margin, (rx + usable_w - want_w - margin).max(rx + margin))
    };
    let bh = sp(22, scale);
    // Align vertically right over the first label line (line_h = 16 -> center at lbl_y + 8)
    let by = (lbl_y - sp(3, scale)).clamp(ry + margin, (ry + rh - bh - margin).max(ry + margin));
    (bx, by, want_w, bh)
}

/// Draw a crisp visible inline rename text box with accent border, selection highlight,
/// horizontal scrolling, and vertical caret, and record `out.rename_rect`.
#[allow(clippy::too_many_arguments)]
fn draw_inline_rename_box(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &ExplorerPalette,
    scale: f32,
    rename: &InlineRename,
    rect: (i32, i32, i32, i32),
    out: &mut LayoutOutput,
) {
    let (bx, by, bw, bh) = rect;
    let thick1 = sp(1, scale).max(1);
    let pad_x = sp(4, scale);
    let inner_x = bx + pad_x;
    let inner_w = (bw - pad_x * 2).max(sp(16, scale));
    let clip_right = inner_x + inner_w;

    surf.fill_rect(bx, by, bw, bh, pal.edit_bg);
    surf.stroke_rect(bx, by, bw, bh, thick1, pal.accent);

    let scroll_x = rename_scroll_x(text, rename, inner_w, scale);
    let (sel_a, sel_b) = rename.sel_range();
    let (asc, desc, _) = text.line_metrics(FONT_LOGICAL_PX, scale, FontRole::UiRegular);
    let baseline = by + (bh + asc - desc) / 2;

    // Selection highlight rectangle (clipped strictly inside the edit box)
    if sel_a < sel_b {
        let ba = rename.char_to_byte(sel_a);
        let bb = rename.char_to_byte(sel_b);
        let x0 = inner_x + text.measure_width(&rename.text[..ba], FONT_LOGICAL_PX, scale, FontRole::UiRegular) - scroll_x;
        let x1 = inner_x + text.measure_width(&rename.text[..bb], FONT_LOGICAL_PX, scale, FontRole::UiRegular) - scroll_x;
        let cx0 = x0.max(inner_x);
        let cx1 = x1.min(clip_right);
        if cx1 > cx0 {
            surf.fill_rect(cx0, by + thick1 + sp(1, scale), cx1 - cx0, (bh - thick1 * 2 - sp(2, scale)).max(2), pal.accent);
        }
    }

    // Draw characters segment-by-segment respecting scroll_x & selection color
    let mut cur_x = inner_x - scroll_x;
    for (ci, ch) in rename.text.chars().enumerate() {
        let mut buf = [0u8; 4];
        let s = ch.encode_utf8(&mut buf);
        let cw = text.measure_width(s, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        if cur_x + cw > inner_x && cur_x < clip_right {
            let col = if ci >= sel_a && ci < sel_b {
                pal.on_accent
            } else {
                pal.edit_text
            };
            surf.draw_text(text, cur_x, baseline, clip_right, s, FONT_LOGICAL_PX, scale, FontRole::UiRegular, col);
        }
        cur_x += cw;
        if cur_x >= clip_right {
            break;
        }
    }

    // Crisp vertical caret at `rename.cursor`
    let cur_b = rename.char_to_byte(rename.cursor);
    let caret_x = (inner_x + text.measure_width(&rename.text[..cur_b], FONT_LOGICAL_PX, scale, FontRole::UiRegular) - scroll_x)
        .clamp(inner_x, clip_right - thick1);
    let caret_col = if sel_a < sel_b && rename.cursor > sel_a && rename.cursor <= sel_b {
        pal.on_accent
    } else {
        pal.edit_text
    };
    surf.fill_rect(caret_x, by + sp(3, scale), thick1, (bh - sp(6, scale)).max(4), caret_col);

    out.rename_rect = Some(rect);
}

fn draw_line_simple(surf: &mut ShmSurface, x0: i32, y0: i32, x1: i32, y1: i32, thick: i32, c: Rgb) {
    let dx = (x1 - x0).abs();
    let dy = (y1 - y0).abs();
    let steps = dx.max(dy).max(1);
    let half = thick / 2;
    let t = thick.max(1);
    for i in 0..=steps {
        let x = x0 + (x1 - x0) * i / steps;
        let y = y0 + (y1 - y0) * i / steps;
        surf.fill_rect(x - half, y - half, t, t, c);
    }
}

fn draw_chevron(surf: &mut ShmSurface, cx: i32, cy: i32, dir: char, sz: i32, thick: i32, c: Rgb) {
    let h = (sz / 2).max(1);
    match dir {
        'r' => {
            draw_line_simple(surf, cx - h, cy - sz, cx + h, cy, thick, c);
            draw_line_simple(surf, cx + h, cy, cx - h, cy + sz, thick, c);
        }
        'l' => {
            draw_line_simple(surf, cx + h, cy - sz, cx - h, cy, thick, c);
            draw_line_simple(surf, cx - h, cy, cx + h, cy + sz, thick, c);
        }
        'd' => {
            draw_line_simple(surf, cx - sz, cy - h, cx, cy + h, thick, c);
            draw_line_simple(surf, cx, cy + h, cx + sz, cy - h, thick, c);
        }
        'u' => {
            draw_line_simple(surf, cx - sz, cy + h, cx, cy - h, thick, c);
            draw_line_simple(surf, cx, cy - h, cx + sz, cy + h, thick, c);
        }
        _ => {}
    }
}

/// Exact 3x3 H-grid Help button from `widgets.py` (`HELP_GRID` + `HELP_CELLS`, strict 90° sharp squares).
fn draw_help_h(surf: &mut ShmSurface, x: i32, y: i32, px: i32, c: Rgb) {
    const HELP_CELLS: &[(i32, i32)] = &[
        (0, 0),
        (2, 0),
        (0, 1),
        (1, 1),
        (2, 1),
        (0, 2),
        (2, 2),
    ];
    let (sq, gap) = match px {
        16 => (4, 1),
        20 => (5, 2),
        24 => (6, 2),
        32 => (8, 2),
        40 => (10, 3),
        48 => (12, 4),
        64 => (16, 5),
        _ => ((px / 4).max(1), ((px as f32 * 0.075).round() as i32).max(1)),
    };
    let total = 3 * sq + 2 * gap;
    let off = (px - total) / 2;
    for &(col, row) in HELP_CELLS {
        surf.fill_rect(
            x + off + col * (sq + gap),
            y + off + row * (sq + gap),
            sq,
            sq,
            c,
        );
    }
}

fn display_entry_name(e: &DirEntryItem, show_ext: bool) -> String {
    if e.is_dir || show_ext {
        return e.name.clone();
    }
    if let Some(dot) = e.name.rfind('.') {
        if dot > 0 {
            return e.name[..dot].to_string();
        }
    }
    e.name.clone()
}

pub fn build_breadcrumbs(
    loc: &Location,
    local_drives: &[DriveInfo],
    net_drives: &[DriveInfo],
) -> Vec<(String, Location)> {
    match loc {
        Location::ThisPc => vec![("My PC".into(), Location::ThisPc)],
        Location::QuickAccess => vec![("Quick access".into(), Location::QuickAccess)],
        Location::Recent => vec![("Recent files".into(), Location::Recent)],
        Location::Network => vec![("Network".into(), Location::Network)],
        Location::Trash => vec![("Recycle Bin".into(), Location::Trash)],
        Location::Dir(path) => {
            let norm = fs_ops::normalize_path(path);
            let mut crumbs = vec![("My PC".into(), Location::ThisPc)];
            if let Some(drv) = fs_ops::drive_for(&norm, local_drives, net_drives) {
                let mp = drv
                    .mount_point
                    .as_deref()
                    .map(fs_ops::normalize_path)
                    .unwrap_or_else(|| PathBuf::from("/"));
                crumbs.push((drv.name.clone(), Location::Dir(mp.clone())));
                if let Ok(rel) = norm.strip_prefix(&mp) {
                    let mut cur = mp;
                    for comp in rel.components() {
                        let s = comp.as_os_str().to_string_lossy().into_owned();
                        if s.is_empty() {
                            continue;
                        }
                        cur = cur.join(&s);
                        crumbs.push((s, Location::Dir(cur.clone())));
                    }
                }
            } else {
                let mut cur = PathBuf::from("/");
                crumbs.push(("/".into(), Location::Dir(cur.clone())));
                for comp in norm.components().skip(1) {
                    let s = comp.as_os_str().to_string_lossy().into_owned();
                    cur = cur.join(&s);
                    crumbs.push((s, Location::Dir(cur.clone())));
                }
            }
            crumbs
        }
        Location::Search { scope, query } => {
            let mut crumbs = if let Some(dir) = scope {
                build_breadcrumbs(&Location::Dir(dir.clone()), local_drives, net_drives)
            } else {
                vec![("My PC".into(), Location::ThisPc)]
            };
            let lbl = if query.trim().is_empty() {
                "Search Results".to_string()
            } else {
                format!("Search: {}", query.trim())
            };
            crumbs.push((lbl, loc.clone()));
            crumbs
        }
        Location::Archive { archive_path, inner_dir } => {
            let mut crumbs = build_breadcrumbs(&archive_parent(archive_path), local_drives, net_drives);
            let arc_name = archive_path
                .file_name()
                .and_then(|s| s.to_str())
                .map(str::to_string)
                .unwrap_or_else(|| archive_path.display().to_string());
            crumbs.push((
                arc_name,
                Location::Archive {
                    archive_path: archive_path.clone(),
                    inner_dir: String::new(),
                },
            ));
            let norm_inner = archive_fs::normalize_inner_dir(inner_dir);
            if !norm_inner.is_empty() {
                let mut acc = String::new();
                for seg in norm_inner.split('/') {
                    if !acc.is_empty() {
                        acc.push('/');
                    }
                    acc.push_str(seg);
                    crumbs.push((
                        seg.to_string(),
                        Location::Archive {
                            archive_path: archive_path.clone(),
                            inner_dir: acc.clone(),
                        },
                    ));
                }
            }
            crumbs
        }
    }
}

/// The folder that holds an archive: on the disk, or inside another archive.
pub fn archive_parent(archive_path: &Path) -> Location {
    match archive_fs::nested_origin(archive_path) {
        Some((outer, member)) => Location::Archive {
            archive_path: outer,
            inner_dir: archive_fs::split_member(&member).0.to_string(),
        },
        None => Location::Dir(archive_path.parent().unwrap_or(Path::new("/")).to_path_buf()),
    }
}

/// Size column of the Details view: empty for folders, whose size is not known.
pub(crate) fn size_cell_text(e: &DirEntryItem) -> String {
    if e.is_dir {
        String::new()
    } else {
        fs_ops::fmt_kb(e.size)
    }
}

pub fn render_explorer(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut ExplorerIcons,
    pal: &ExplorerPalette,
    scale: f32,
    st: &RenderState<'_>,
) -> LayoutOutput {
    let mut out = LayoutOutput::default();
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    if w <= 8 || h <= 8 {
        return out;
    }

    let tab = &st.tabs[st.active_tab.min(st.tabs.len().saturating_sub(1))];
    let full = st.native_frame || st.maximized;
    let m = if full { 0 } else { sp(1, scale).max(1) };

    if m > 0 {
        surf.fill_rect(0, 0, w, h, pal.window_frame);
    }

    let ix = m;
    let iw = w - m * 2;
    let mut y = m;

    let px16 = sp(16, scale) as u32;
    let thick1 = sp(1, scale).max(1);

    // ------------------------------------------------------------------
    // 1. Custom Frameless Title Bar (27px logical) when !native_frame
    // ------------------------------------------------------------------
    let title_h = if st.native_frame { 0 } else { sp(27, scale) };
    out.title_h_px = title_h;
    if title_h > 0 {
        let title_bg = if st.active_window {
            if st.frames.title_follow_accent {
                pal.accent
            } else if let Some(c) = st.frames.title_active {
                c
            } else {
                pal.title
            }
        } else {
            pal.title
        };
        let fg_active = if st.active_window
            && (st.frames.title_follow_accent || st.frames.title_active.is_some())
        {
            if crate::theme_pal::is_light_rgb(title_bg) {
                (0, 0, 0)
            } else {
                (255, 255, 255)
            }
        } else {
            pal.text
        };
        let fg = if st.active_window { fg_active } else { pal.title_inactive };
        surf.fill_rect(ix, y, iw, title_h, title_bg);

        let loc_icon = tab.loc.icon_with_drives(st.local_drives, st.net_drives);
        if let Some(pix) = icons.load(&loc_icon, px16) {
            surf.blit_icon(ix + sp(4, scale), y + sp(6, scale), &pix);
        }
        surf.fill_rect(ix + sp(25, scale), y + sp(7, scale), thick1, sp(14, scale), pal.qat_line);

        // QAT: Properties button
        let q_props = (ix + sp(33, scale), y + sp(3, scale), sp(22, scale), sp(21, scale));
        if st.hover_id == Some("qat:props") {
            surf.fill_rect(q_props.0, q_props.1, q_props.2, q_props.3, pal.tab_hover);
        }
        surf.fill_rect(ix + sp(38, scale), y + sp(7, scale), sp(11, scale), sp(13, scale), pal.qat_sheet);
        let tt = sp(2, scale).max(1);
        draw_line_simple(surf, ix + sp(40, scale), y + sp(13, scale), ix + sp(43, scale), y + sp(16, scale), tt, pal.qat_tick);
        draw_line_simple(surf, ix + sp(43, scale), y + sp(16, scale), ix + sp(48, scale), y + sp(10, scale), tt, pal.qat_tick);
        out.hits.push(HitRect { id: "qat:props".into(), x: q_props.0, y: q_props.1, w: q_props.2, h: q_props.3 });

        // QAT: New folder button
        let can_new = tab.loc.as_dir().is_some();
        let q_new = (ix + sp(55, scale), y + sp(3, scale), sp(22, scale), sp(21, scale));
        if can_new && st.hover_id == Some("qat:newfolder") {
            surf.fill_rect(q_new.0, q_new.1, q_new.2, q_new.3, pal.tab_hover);
        }
        if let Some(pix) = icons.load("folder", px16) {
            surf.blit_icon(ix + sp(58, scale), y + sp(6, scale), &pix);
        }
        out.hits.push(HitRect { id: "qat:newfolder".into(), x: q_new.0, y: q_new.1, w: q_new.2, h: q_new.3 });

        // QAT small dropdown glyph
        surf.fill_rect(ix + sp(81, scale), y + sp(11, scale), sp(6, scale), thick1, fg);
        draw_chevron(surf, ix + sp(84, scale), y + sp(15, scale), 'd', sp(3, scale), thick1, fg);
        surf.fill_rect(ix + sp(98, scale), y + sp(7, scale), thick1, sp(14, scale), pal.qat_line);

        // Title text
        let title_x = ix + sp(106, scale);
        let btn_w = sp(46, scale);
        let title_max = (ix + iw - btn_w * 3 - sp(8, scale) - title_x).max(0);
        let title_str = text.elide_right(
            &tab.loc.title_with_drives(st.local_drives, st.net_drives),
            title_max,
            FONT_LOGICAL_PX,
            scale,
            FontRole::UiRegular,
        );
        draw_vcentered(surf, text, &title_str, title_x, y, title_h, title_x + title_max, scale, fg);

        // Caption buttons: Min, Max, Close
        for (idx, bname) in ["min", "max", "close"].iter().enumerate() {
            let bx = ix + iw - btn_w * (3 - idx as i32);
            let id = format!("btn:{bname}");
            let hov = st.hover_id == Some(id.as_str());
            if hov {
                let hcol = if *bname == "close" { pal.close_hover } else { pal.tab_hover };
                surf.fill_rect(bx, y, btn_w, title_h, hcol);
            }
            let cx = bx + btn_w / 2;
            let cy = y + title_h / 2;
            let gcol = if *bname == "close" && hov { theme::contrast_ink(pal.close_hover) } else { fg };
            match *bname {
                "min" => {
                    surf.fill_rect(cx - sp(5, scale), cy, sp(10, scale), thick1, gcol);
                }
                "max" => {
                    surf.stroke_rect(cx - sp(5, scale), cy - sp(5, scale), sp(10, scale), sp(10, scale), thick1, gcol);
                }
                _ => {
                    draw_line_simple(surf, cx - sp(5, scale), cy - sp(5, scale), cx + sp(5, scale), cy + sp(5, scale), thick1, gcol);
                    draw_line_simple(surf, cx + sp(5, scale), cy - sp(5, scale), cx - sp(5, scale), cy + sp(5, scale), thick1, gcol);
                }
            }
            out.hits.push(HitRect { id, x: bx, y, w: btn_w, h: title_h });
        }
        y += title_h;
    }

    // ------------------------------------------------------------------
    // 2. Menubar / Ribbon Tab Row (24px logical)
    // ------------------------------------------------------------------
    let tab_h = sp(24, scale);
    surf.fill_rect(ix, y, iw, tab_h, pal.tabrow);
    surf.fill_rect(ix, y + tab_h - thick1, iw, thick1, pal.tabrow_line);

    let menu_tabs: &[&str] = if tab.loc == Location::ThisPc {
        &["File", "Computer", "View"]
    } else {
        &["File", "Home", "Share", "View"]
    };
    let mut mx = ix;
    for &tname in menu_tabs {
        let lbl_w = text.measure_width(tname, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        let tw = if tname == "File" {
            sp(55, scale)
        } else {
            lbl_w + sp(23, scale)
        };
        let id = format!("tab:{tname}");
        let hov = st.hover_id == Some(id.as_str()) || st.open_menu_tab == Some(tname);
        if tname == "File" {
            surf.fill_rect(mx, y, tw, tab_h, if hov { pal.file_hover } else { pal.file });
        } else if hov {
            surf.fill_rect(mx, y, tw, tab_h, pal.tab_hover);
        }
        let tcol = if tname == "File" { theme::contrast_ink(pal.file) } else { pal.text };
        draw_vcentered(surf, text, tname, mx + (tw - lbl_w) / 2, y, tab_h, mx + tw, scale, tcol);
        out.hits.push(HitRect { id, x: mx, y, w: tw, h: tab_h });
        out.menubar_rects.push((tname.to_string(), mx, y, tw, tab_h));
        mx += tw;
    }

    // Right-aligned Help button (? — strict 90° 3x3 H-grid in accent color)
    let help_w = sp(24, scale);
    let help_x = ix + iw - help_w;
    let help_col = theme::ensure_visible_on_bg(
        if st.hover_id == Some("tab:?") { pal.help_hover } else { pal.accent },
        pal.tabrow,
        3.0,
    );
    let h_sz = sp(16, scale);
    draw_help_h(surf, help_x + (help_w - h_sz) / 2, y + (tab_h - h_sz) / 2, h_sz, help_col);
    out.hits.push(HitRect { id: "tab:?".into(), x: help_x, y, w: help_w, h: tab_h });
    y += tab_h;

    // ------------------------------------------------------------------
    // 3. Chrome / Address / Search Row (37px logical)
    // ------------------------------------------------------------------
    let chrome_h = sp(37, scale);
    surf.fill_rect(ix, y, iw, chrome_h, pal.chrome);
    surf.fill_rect(ix, y + chrome_h - thick1, iw, thick1, pal.chrome_line);

    let mut bx = ix + sp(5, scale);
    let can_back = !tab.back.is_empty();
    let can_fwd = !tab.fwd.is_empty();
    let can_up = match &tab.loc {
        Location::ThisPc => false,
        Location::Dir(p) => p != Path::new("/"),
        _ => true,
    };
    let nav_btns = [
        ("nav:back", sp(29, scale), can_back),
        ("nav:fwd", sp(29, scale), can_fwd),
        ("nav:recent", sp(16, scale), can_back || can_fwd),
        ("nav:up", sp(25, scale), can_up),
    ];
    let arrow_thick = (scale * 1.25).round() as i32;
    for (id, bw, enabled) in nav_btns {
        let col = if !enabled {
            pal.disabled
        } else if st.hover_id == Some(id) {
            pal.arrow_hover
        } else {
            pal.text
        };
        let cx = bx + bw / 2;
        let cy = y + chrome_h / 2;
        match id {
            "nav:back" => {
                draw_line_simple(surf, cx - sp(6, scale), cy, cx + sp(6, scale), cy, arrow_thick, col);
                draw_line_simple(surf, cx - sp(1, scale), cy - sp(5, scale), cx - sp(6, scale), cy, arrow_thick, col);
                draw_line_simple(surf, cx - sp(6, scale), cy, cx - sp(1, scale), cy + sp(5, scale), arrow_thick, col);
            }
            "nav:fwd" => {
                draw_line_simple(surf, cx - sp(6, scale), cy, cx + sp(6, scale), cy, arrow_thick, col);
                draw_line_simple(surf, cx + sp(1, scale), cy - sp(5, scale), cx + sp(6, scale), cy, arrow_thick, col);
                draw_line_simple(surf, cx + sp(6, scale), cy, cx + sp(1, scale), cy + sp(5, scale), arrow_thick, col);
            }
            "nav:up" => {
                draw_line_simple(surf, cx, cy - sp(6, scale), cx, cy + sp(6, scale), arrow_thick, col);
                draw_line_simple(surf, cx - sp(5, scale), cy - sp(1, scale), cx, cy - sp(6, scale), arrow_thick, col);
                draw_line_simple(surf, cx, cy - sp(6, scale), cx + sp(5, scale), cy - sp(1, scale), arrow_thick, col);
            }
            _ => {
                draw_chevron(surf, cx, cy, 'd', sp(3, scale), thick1, col);
            }
        }
        out.hits.push(HitRect { id: id.into(), x: bx, y, w: bw, h: chrome_h });
        bx += bw;
    }

    let box_h = sp(22, scale);
    let box_y = y + (chrome_h - box_h) / 2;
    let avail_w = (ix + iw - sp(12, scale) - bx - sp(1, scale)).max(sp(200, scale));
    let search_w = ((avail_w - sp(12, scale)) / 5).clamp(sp(120, scale), sp(330, scale));
    let addr_x = bx + sp(1, scale);
    let addr_w = (avail_w - sp(12, scale) - search_w).max(sp(120, scale));
    let search_x = addr_x + addr_w + sp(12, scale);

    out.addr_rect = (addr_x, box_y, addr_w, box_h);
    out.search_rect = (search_x, box_y, search_w, box_h);

    // Draw Address Bar
    surf.fill_rect(addr_x, box_y, addr_w, box_h, pal.nav);
    surf.stroke_rect(addr_x, box_y, addr_w, box_h, thick1, if st.addr_editing { pal.field_focus } else { pal.border });
    let ref_w = sp(22, scale);
    let drop_w = sp(18, scale);
    let ref_x = addr_x + addr_w - ref_w;
    let drop_x = ref_x - drop_w - thick1;
    surf.fill_rect(ref_x - thick1, box_y, thick1, box_h, pal.border);

    if let Some(pix) = icons.load(&tab.loc.icon_with_drives(st.local_drives, st.net_drives), px16) {
        surf.blit_icon(addr_x + sp(4, scale), box_y + sp(3, scale), &pix);
    }

    if st.addr_editing {
        let tx = addr_x + sp(26, scale);
        let max_tw = (drop_x - tx - sp(4, scale)).max(sp(16, scale));
        let clip_right = tx + max_tw;
        let cur_b = st.addr_edit.char_to_byte(st.addr_edit.cursor);
        let cur_px = text.measure_width(
            &st.addr_edit.text[..cur_b],
            FONT_LOGICAL_PX,
            scale,
            FontRole::UiRegular,
        );
        let scroll_x = if cur_px > max_tw - sp(4, scale) {
            (cur_px - (max_tw - sp(4, scale))).max(0)
        } else {
            0
        };
        let (sel_a, sel_b) = st.addr_edit.sel_range();
        let (asc, desc, _) = text.line_metrics(FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        let baseline = box_y + (box_h + asc - desc) / 2;
        if sel_a < sel_b {
            let ba = st.addr_edit.char_to_byte(sel_a);
            let bb = st.addr_edit.char_to_byte(sel_b);
            let x0 = tx + text.measure_width(&st.addr_edit.text[..ba], FONT_LOGICAL_PX, scale, FontRole::UiRegular) - scroll_x;
            let x1 = tx + text.measure_width(&st.addr_edit.text[..bb], FONT_LOGICAL_PX, scale, FontRole::UiRegular) - scroll_x;
            let cx0 = x0.max(tx);
            let cx1 = x1.min(clip_right);
            if cx1 > cx0 {
                surf.fill_rect(cx0, box_y + sp(2, scale), cx1 - cx0, (box_h - sp(4, scale)).max(2), pal.accent);
            }
        }
        let mut cur_x = tx - scroll_x;
        for (ci, ch) in st.addr_edit.text.chars().enumerate() {
            let mut buf = [0u8; 4];
            let s = ch.encode_utf8(&mut buf);
            let cw = text.measure_width(s, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
            if cur_x + cw > tx && cur_x < clip_right {
                let col = if ci >= sel_a && ci < sel_b {
                    pal.on_accent
                } else {
                    pal.text
                };
                surf.draw_text(text, cur_x, baseline, clip_right, s, FONT_LOGICAL_PX, scale, FontRole::UiRegular, col);
            }
            cur_x += cw;
            if cur_x >= clip_right {
                break;
            }
        }
        let caret_x = (tx + cur_px - scroll_x).clamp(tx, clip_right - thick1);
        let caret_col = if sel_a < sel_b && st.addr_edit.cursor > sel_a && st.addr_edit.cursor <= sel_b {
            pal.on_accent
        } else {
            pal.text
        };
        surf.fill_rect(caret_x, box_y + sp(3, scale), thick1, (box_h - sp(6, scale)).max(4), caret_col);
    } else {
        let crumbs = build_breadcrumbs(&tab.loc, st.local_drives, st.net_drives);
        let mut cx = addr_x + sp(24, scale);
        let limit_x = drop_x - sp(4, scale);
        let chev_w = sp(15, scale);
        draw_chevron(surf, cx + chev_w / 2, box_y + box_h / 2, 'r', sp(3, scale), thick1, pal.text);
        cx += chev_w;
        for (i, (label, _)) in crumbs.iter().enumerate() {
            let lw = text.measure_width(label, FONT_LOGICAL_PX, scale, FontRole::UiRegular) + sp(8, scale);
            if cx + lw + chev_w > limit_x && i + 1 < crumbs.len() {
                continue;
            }
            let cid = format!("crumb:{i}");
            if st.hover_id == Some(cid.as_str()) {
                surf.fill_rect(cx, box_y + thick1, lw, box_h - thick1 * 2, pal.crumb_hover);
            }
            let drawn = text.elide_right(label, (limit_x - cx - sp(4, scale)).max(0), FONT_LOGICAL_PX, scale, FontRole::UiRegular);
            draw_vcentered(surf, text, &drawn, cx + sp(4, scale), box_y, box_h, limit_x, scale, pal.text);
            out.hits.push(HitRect { id: cid, x: cx, y: box_y, w: lw, h: box_h });
            cx += lw;
            if cx + chev_w <= limit_x {
                let ch_id = format!("crumb_chev:{i}");
                if st.hover_id == Some(ch_id.as_str()) {
                    surf.fill_rect(cx, box_y + thick1, chev_w, box_h - thick1 * 2, pal.crumb_near);
                }
                draw_chevron(surf, cx + chev_w / 2, box_y + box_h / 2, 'r', sp(3, scale), thick1, pal.text);
                out.hits.push(HitRect { id: ch_id, x: cx, y: box_y, w: chev_w, h: box_h });
                cx += chev_w;
            }
        }
        if cx < drop_x {
            out.hits.push(HitRect { id: "addr:edit".into(), x: cx, y: box_y, w: drop_x - cx, h: box_h });
        }
    }

    if st.hover_id == Some("addr:drop") {
        surf.fill_rect(drop_x, box_y + thick1, drop_w, box_h - thick1 * 2, pal.crumb_near);
    }
    draw_chevron(surf, drop_x + drop_w / 2, box_y + box_h / 2, 'd', sp(3, scale), thick1, pal.text);
    out.hits.push(HitRect { id: "addr:drop".into(), x: drop_x, y: box_y, w: drop_w, h: box_h });

    if st.hover_id == Some("addr:refresh") {
        surf.fill_rect(ref_x, box_y + thick1, ref_w - thick1, box_h - thick1 * 2, pal.crumb_near);
    }
    draw_refresh_glyph(surf, ref_x + ref_w / 2, box_y + box_h / 2, sp(5, scale), thick1, pal.text);
    out.hits.push(HitRect { id: "addr:refresh".into(), x: ref_x, y: box_y, w: ref_w, h: box_h });

    // Draw Search Box
    surf.fill_rect(search_x, box_y, search_w, box_h, pal.nav);
    surf.stroke_rect(search_x, box_y, search_w, box_h, thick1, if st.search_focused { pal.field_focus } else { pal.border });
    // Push "search:box" BEFORE "search:go" and "search:clear" so reverse hit-testing hits buttons first!
    out.hits.push(HitRect { id: "search:box".into(), x: search_x, y: box_y, w: search_w, h: box_h });
    if tab.filter.is_empty() {
        let search_txt_max = (search_w - sp(28, scale)).max(0);
        let ph = format!("Search {}", tab.loc.title_with_drives(st.local_drives, st.net_drives));
        let ph_e = text.elide_right(&ph, search_txt_max, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        draw_vcentered(surf, text, &ph_e, search_x + sp(7, scale), box_y, box_h, search_x + search_w - sp(22, scale), scale, pal.disabled);
        if st.search_focused {
            surf.fill_rect(search_x + sp(7, scale), box_y + sp(3, scale), thick1, box_h - sp(6, scale), pal.text);
        }
        let gx = search_x + search_w - sp(13, scale);
        let gy = box_y + box_h / 2;
        draw_search_glyph(surf, gx, gy, sp(4, scale), thick1, pal.search_glyph);
    } else {
        let btn_w = sp(20, scale);
        let clear_x = search_x + search_w - btn_w;
        let go_x = clear_x - btn_w;
        let search_txt_max = (go_x - (search_x + sp(10, scale))).max(0);
        let q_e = text.elide_right(&tab.filter, search_txt_max, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        let tx = search_x + sp(7, scale);
        if st.search_focused && st.search_select_all {
            let tw = text.measure_width(&q_e, FONT_LOGICAL_PX, scale, FontRole::UiRegular).min(search_txt_max);
            surf.fill_rect(tx - thick1, box_y + sp(2, scale), tw + thick1 * 2, box_h - sp(4, scale), pal.accent);
            draw_vcentered(surf, text, &q_e, tx, box_y, box_h, go_x - sp(2, scale), scale, pal.on_accent);
        } else {
            let qw = draw_vcentered(surf, text, &q_e, tx, box_y, box_h, go_x - sp(2, scale), scale, pal.text);
            if st.search_focused {
                surf.fill_rect(tx + qw + thick1, box_y + sp(3, scale), thick1, box_h - sp(6, scale), pal.text);
            }
        }
        if st.hover_id == Some("search:go") {
            surf.fill_rect(go_x, box_y + thick1, btn_w, box_h - thick1 * 2, pal.crumb_near);
        }
        draw_search_glyph(surf, go_x + btn_w / 2, box_y + box_h / 2, sp(4, scale), thick1, pal.text);
        out.hits.push(HitRect {
            id: "search:go".into(),
            x: go_x,
            y: box_y,
            w: btn_w,
            h: box_h,
        });

        if st.hover_id == Some("search:clear") {
            surf.fill_rect(clear_x, box_y + thick1, btn_w - thick1, box_h - thick1 * 2, pal.crumb_near);
        }
        let cx = clear_x + btn_w / 2;
        let cy = box_y + box_h / 2;
        let cs = sp(4, scale);
        draw_line_simple(surf, cx - cs, cy - cs, cx + cs, cy + cs, thick1, pal.text);
        draw_line_simple(surf, cx + cs, cy - cs, cx - cs, cy + cs, thick1, pal.text);
        out.hits.push(HitRect {
            id: "search:clear".into(),
            x: clear_x,
            y: box_y,
            w: btn_w,
            h: box_h,
        });
    }
    y += chrome_h;

    // ------------------------------------------------------------------
    // 4. Main Body (Navigation Pane + Splitter + Content Pane)
    // ------------------------------------------------------------------
    let status_h = sp(22, scale);
    let body_y = y;
    let body_h = (h - m - status_h - body_y).max(sp(80, scale));
    let nav_w = if st.nav_visible {
        sp(st.nav_width_log.clamp(120, 420), scale)
    } else {
        0
    };
    let split_w = if st.nav_visible { sp(3, scale) } else { 0 };
    let content_x = ix + nav_w + split_w;
    let content_w = (iw - nav_w - split_w).max(sp(120, scale));

    out.nav_rect = (ix, body_y, nav_w, body_h);
    out.splitter_rect = (ix + nav_w, body_y, split_w, body_h);

    // ---- 4A. Left Navigation Pane (scrollable to very last item + crisp thin scrollbar)
    if st.nav_visible {
        surf.fill_rect(ix, body_y, nav_w, body_h, pal.nav);
        surf.fill_rect(ix + nav_w, body_y, split_w, body_h, pal.splitter);
        let row_h = sp(24, scale);
        let top_pad = sp(2, scale);
        let bot_pad = sp(4, scale);
        let sep_gap = sp(12, scale);

        struct NavRow {
            id: String,
            label: String,
            icon_name: String,
            depth: i32,
            is_current: bool,
            pinned: bool,
            y_off: i32,
        }

        let mut rows: Vec<NavRow> = Vec::with_capacity(32);
        let mut cy_off = top_pad;
        let mut push_row = |id: String, label: String, icon_name: String, depth: i32, is_current: bool, pinned: bool, gap_before: i32| {
            cy_off += gap_before;
            rows.push(NavRow {
                id,
                label,
                icon_name,
                depth,
                is_current,
                pinned,
                y_off: cy_off,
            });
            cy_off += row_h;
        };

        push_row("navitem:qa".into(), "Quick access".into(), "quick_access".into(), 0, tab.loc == Location::QuickAccess, false, 0);
        if st.qa_expanded {
            for (i, p) in st.pins.iter().enumerate() {
                if !p.is_dir() {
                    continue;
                }
                let lbl = p.file_name().and_then(|s| s.to_str()).unwrap_or("Folder").to_string();
                let ic = fs_ops::qa_icon_name(p).to_string();
                let is_cur = tab.loc == Location::Dir(p.clone());
                push_row(format!("navpin:{i}"), lbl, ic, 1, is_cur, true, 0);
            }
        }
        push_row("navitem:recent".into(), "Recent files".into(), "qa_recent".into(), 0, tab.loc == Location::Recent, false, 0);
        push_row("navitem:pc".into(), "My PC".into(), "this_pc".into(), 0, tab.loc == Location::ThisPc, false, sep_gap);
        if st.pc_expanded {
            for (i, d) in st.local_drives.iter().chain(st.net_drives.iter()).enumerate() {
                let is_cur = d.mount_point.as_ref().map(|mp| tab.loc == Location::Dir(mp.clone())).unwrap_or(false);
                push_row(format!("navdrv:{i}"), d.name.clone(), d.icon_name().into(), 1, is_cur, false, 0);
            }
        }
        push_row("navitem:net".into(), "Network".into(), "network".into(), 0, tab.loc == Location::Network, false, 0);
        let tr_icon = if fs_ops::trash_is_nonempty() { "trash_full" } else { "trash_empty" };
        push_row("navitem:trash".into(), "Recycle Bin".into(), tr_icon.into(), 0, tab.loc == Location::Trash, false, 0);

        let total_nav_h = cy_off + bot_pad;
        out.nav_max_scroll = (total_nav_h - body_h).max(0);
        let nav_scroll = st.nav_scroll.clamp(0, out.nav_max_scroll);
        let need_nav_sb = out.nav_max_scroll > 0;
        let nav_sb_w = if need_nav_sb { sp(8, scale) } else { 0 };
        let inner_nav_w = (nav_w - nav_sb_w).max(sp(40, scale));

        for r in &rows {
            let ry = body_y + r.y_off - nav_scroll;
            if ry < body_y || ry + row_h > body_y + body_h {
                continue;
            }
            let hov = st.hover_id == Some(r.id.as_str());
            if r.is_current {
                surf.fill_rect(ix, ry, inner_nav_w, row_h, if hov { pal.nav_current_hover } else { pal.nav_current });
            } else if hov {
                surf.fill_rect(ix, ry, inner_nav_w, row_h, pal.nav_hover);
            }
            let icon_x = ix + sp(26 + if r.depth >= 1 { 6 } else { 0 } + 10 * (r.depth - 1).max(0), scale);
            if let Some(pix) = icons.load(&r.icon_name, px16) {
                surf.blit_icon(icon_x, ry + (row_h - px16 as i32) / 2, &pix);
            }
            let mut right_x = ix + inner_nav_w - sp(4, scale);
            if r.pinned {
                let pin_id = format!("unpin:{}", r.id);
                let pin_box = (ix + inner_nav_w - sp(25, scale), ry + sp(2, scale), sp(20, scale), row_h - sp(4, scale));
                if st.hover_id == Some(pin_id.as_str()) {
                    surf.fill_rect(pin_box.0, pin_box.1, pin_box.2, pin_box.3, pal.unpin);
                    let cx = pin_box.0 + pin_box.2 / 2;
                    let cy = pin_box.1 + pin_box.3 / 2;
                    let cs = sp(3, scale);
                    draw_line_simple(surf, cx - cs, cy - cs, cx + cs, cy + cs, thick1, theme::contrast_ink(pal.unpin));
                    draw_line_simple(surf, cx + cs, cy - cs, cx - cs, cy + cs, thick1, theme::contrast_ink(pal.unpin));
                } else if let Some(pix) = icons.load("pin", sp(12, scale) as u32) {
                    surf.blit_icon(ix + inner_nav_w - sp(21, scale), ry + (row_h - sp(12, scale)) / 2, &pix);
                }
                out.hits.push(HitRect { id: pin_id, x: pin_box.0, y: pin_box.1, w: pin_box.2, h: pin_box.3 });
                right_x = ix + inner_nav_w - sp(28, scale);
            }
            let tx = icon_x + sp(17 + if r.depth > 0 { 1 } else { 0 }, scale);
            let lbl = text.elide_right(&r.label, (right_x - tx).max(0), FONT_LOGICAL_PX, scale, FontRole::UiRegular);
            draw_vcentered(surf, text, &lbl, tx, ry, row_h, right_x, scale, pal.text);
            out.hits.push(HitRect { id: r.id.clone(), x: ix, y: ry, w: (right_x - ix).max(0), h: row_h });
        }

        if need_nav_sb {
            let sbx = ix + nav_w - nav_sb_w;
            if let Some(sb) = VScrollbar::compute(
                sbx,
                body_y,
                nav_sb_w,
                body_h,
                body_h,
                total_nav_h,
                nav_scroll,
                sp(24, scale),
                (14.0 * scale).round() as i32,
            ) {
                surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
                let hcol = if st.hover_id == Some("nav:scroll") || st.dragging_nav_scroll {
                    pal.scroll_handle_hover
                } else {
                    pal.scroll_handle
                };
                surf.fill_rect(
                    sb.track_x + thick1,
                    sb.thumb_y,
                    (sb.track_w - thick1 * 2).max(2),
                    sb.thumb_h,
                    hcol,
                );
                out.nav_sb = Some(sb);
                out.nav_sb_rect = (sb.hit_x, sb.track_y, sb.hit_w, sb.track_h);
                out.hits.push(HitRect {
                    id: "nav:scroll".into(),
                    x: sb.hit_x,
                    y: sb.track_y,
                    w: sb.hit_w,
                    h: sb.track_h,
                });
            }
        }
    }

    // ---- 4B. Folder Tab Strip (shown when 2+ tabs open, 30px logical)
    let mut pane_y = body_y;
    let mut pane_h = body_h;
    if st.tabs.len() > 1 {
        let strip_h = sp(30, scale);
        surf.fill_rect(content_x, pane_y, content_w, strip_h, pal.nav);
        let mut tx = content_x;
        let max_tab_w = sp(200, scale);
        let min_tab_w = sp(110, scale);
        let per_w = ((content_w - sp(34, scale)) / st.tabs.len() as i32).clamp(min_tab_w, max_tab_w);
        for (i, t) in st.tabs.iter().enumerate() {
            let active = i == st.active_tab;
            let tid = format!("ftab:{i}");
            let hov = st.hover_id == Some(tid.as_str());
            let bg = if active {
                pal.bg
            } else if hov {
                pal.ftab_hover
            } else {
                pal.ftab
            };
            surf.fill_rect(tx, pane_y, per_w - thick1, strip_h, bg);
            if active {
                surf.fill_rect(tx, pane_y, per_w - thick1, sp(2, scale), pal.accent);
            }
            if let Some(pix) = icons.load(&t.loc.icon_with_drives(st.local_drives, st.net_drives), px16) {
                surf.blit_icon(tx + sp(8, scale), pane_y + (strip_h - px16 as i32) / 2, &pix);
            }
            let close_w = sp(20, scale);
            let close_x = tx + per_w - close_w - sp(4, scale);
            let close_id = format!("ftab_close:{i}");
            if st.hover_id == Some(close_id.as_str()) {
                surf.fill_rect(close_x, pane_y + sp(5, scale), close_w, strip_h - sp(10, scale), pal.hover);
            }
            let ccx = close_x + close_w / 2;
            let ccy = pane_y + strip_h / 2;
            let cs = sp(3, scale);
            draw_line_simple(surf, ccx - cs, ccy - cs, ccx + cs, ccy + cs, thick1, pal.ftab_close);
            draw_line_simple(surf, ccx + cs, ccy - cs, ccx - cs, ccy + cs, thick1, pal.ftab_close);
            out.hits.push(HitRect { id: close_id, x: close_x, y: pane_y, w: close_w, h: strip_h });

            let lbl_x = tx + sp(28, scale);
            let lbl = text.elide_right(
                &t.loc.title_with_drives(st.local_drives, st.net_drives),
                (close_x - lbl_x - sp(4, scale)).max(0),
                FONT_LOGICAL_PX,
                scale,
                FontRole::UiRegular,
            );
            draw_vcentered(surf, text, &lbl, lbl_x, pane_y, strip_h, close_x, scale, if active { pal.text } else { pal.ftab_text });
            out.hits.push(HitRect { id: tid, x: tx, y: pane_y, w: close_x - tx, h: strip_h });
            tx += per_w;
        }
        let plus_w = sp(28, scale);
        let plus_x = tx.min(content_x + content_w - plus_w);
        if st.hover_id == Some("ftab:new") {
            surf.fill_rect(plus_x, pane_y + sp(2, scale), plus_w, strip_h - sp(4, scale), pal.ftab_hover);
        }
        let pcx = plus_x + plus_w / 2;
        let pcy = pane_y + strip_h / 2;
        let ps = sp(5, scale);
        surf.fill_rect(pcx - ps, pcy, ps * 2 + thick1, thick1, pal.ftab_plus);
        surf.fill_rect(pcx, pcy - ps, thick1, ps * 2 + thick1, pal.ftab_plus);
        out.hits.push(HitRect { id: "ftab:new".into(), x: plus_x, y: pane_y, w: plus_w, h: strip_h });

        pane_y += strip_h;
        pane_h = (pane_h - strip_h).max(sp(40, scale));
    }

    // ---- 4B-2. Local Quick-Filter Bar (Ctrl+I, 28px logical)
    if st.quick_filter_open {
        let qf_h = sp(28, scale);
        surf.fill_rect(content_x, pane_y, content_w, qf_h, pal.chrome);
        surf.fill_rect(content_x, pane_y + qf_h - thick1, content_w, thick1, pal.chrome_line);
        let lbl_x = content_x + sp(10, scale);
        let lbl_w = draw_vcentered(surf, text, "Filter:", lbl_x, pane_y, qf_h, content_x + content_w, scale, pal.dim);
        let fx = lbl_x + lbl_w + sp(8, scale);
        let close_w = sp(24, scale);
        let fw = (content_w - (fx - content_x) - close_w - sp(12, scale)).max(sp(80, scale));
        let fy = pane_y + sp(3, scale);
        let fh = qf_h - sp(6, scale);
        surf.fill_rect(fx, fy, fw, fh, pal.nav);
        surf.stroke_rect(fx, fy, fw, fh, thick1, pal.field_focus);
        let qdisp = if st.quick_filter.is_empty() {
            "Type to filter current folder (Esc to close)"
        } else {
            st.quick_filter
        };
        let qcol = if st.quick_filter.is_empty() { pal.disabled } else { pal.text };
        let qel = text.elide_right(qdisp, (fw - sp(10, scale)).max(0), FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        let qw = draw_vcentered(surf, text, &qel, fx + sp(6, scale), fy, fh, fx + fw - sp(4, scale), scale, qcol);
        let caret_x = if st.quick_filter.is_empty() { fx + sp(6, scale) } else { fx + sp(6, scale) + qw + thick1 };
        surf.fill_rect(caret_x.min(fx + fw - sp(4, scale)), fy + sp(3, scale), thick1, (fh - sp(6, scale)).max(4), pal.text);
        let cx_btn = fx + fw + sp(4, scale);
        if st.hover_id == Some("qfilter:close") {
            surf.fill_rect(cx_btn, fy, close_w, fh, pal.hover);
        }
        let ccx = cx_btn + close_w / 2;
        let ccy = fy + fh / 2;
        let cs = sp(4, scale);
        draw_line_simple(surf, ccx - cs, ccy - cs, ccx + cs, ccy + cs, thick1, pal.text);
        draw_line_simple(surf, ccx + cs, ccy - cs, ccx - cs, ccy + cs, thick1, pal.text);
        out.hits.push(HitRect { id: "qfilter:close".into(), x: cx_btn, y: fy, w: close_w, h: fh });
        pane_y += qf_h;
        pane_h = (pane_h - qf_h).max(sp(40, scale));
    }

    // ---- 4B-3. Optional Details / Preview Pane on right side (Alt+P)
    let mut main_content_w = content_w;
    if let Some(dp) = st.details_pane.filter(|d| d.visible) {
        let dp_w = sp(dp.width_log, scale)
            .min((content_w * 2) / 5)
            .max(sp(180, scale));
        if content_w - dp_w >= sp(220, scale) {
            main_content_w = content_w - dp_w;
            let dp_rect = (content_x + main_content_w, pane_y, dp_w, pane_h);
            out.details_pane_rect = Some(dp_rect);
            crate::panels_ui::render_details_pane(
                surf,
                text,
                icons,
                pal,
                scale,
                dp,
                st.hover_id,
                dp_rect,
                &mut out.hits,
            );
        }
    }

    // ---- 4B-4. Optional NTFS Fast Startup Warning Banner
    if let Some(nb) = st.ntfs_banner {
        let ban_h = sp(30, scale);
        let ban_bg = if pal.light { (255, 244, 206) } else { (66, 52, 18) };
        let ban_border = if pal.light { (216, 173, 56) } else { (160, 122, 34) };
        let ban_fg = if pal.light { (60, 44, 0) } else { (252, 232, 178) };
        surf.fill_rect(content_x, pane_y, main_content_w, ban_h, ban_bg);
        surf.fill_rect(content_x, pane_y + ban_h - thick1, main_content_w, thick1, ban_border);

        let close_w = sp(24, scale);
        let dm_w = sp(154, scale);
        let close_x = content_x + main_content_w - close_w - sp(4, scale);
        let dm_x = close_x - dm_w - sp(6, scale);
        let dm_y = pane_y + sp(4, scale);
        let dm_h = ban_h - sp(8, scale);

        let msg_w = (dm_x - content_x - sp(16, scale)).max(sp(60, scale));
        let msg_el = text.elide_right(&nb.message, msg_w, 11.5, scale, FontRole::UiRegular);
        draw_vcentered(surf, text, &msg_el, content_x + sp(10, scale), pane_y, ban_h, dm_x - sp(6, scale), scale, ban_fg);

        surf.fill_rect(dm_x, dm_y, dm_w, dm_h, if st.hover_id == Some("ntfs:diskmgmt") { pal.button_hover } else { pal.button });
        surf.stroke_rect(dm_x, dm_y, dm_w, dm_h, thick1, ban_border);
        let dtw = text.measure_width("Open Disk Management", 11.0, scale, FontRole::UiRegular);
        draw_vcentered(surf, text, "Open Disk Management", dm_x + (dm_w - dtw) / 2, dm_y, dm_h, dm_x + dm_w - 2, scale, pal.text);
        out.hits.push(HitRect { id: "ntfs:diskmgmt".into(), x: dm_x, y: dm_y, w: dm_w, h: dm_h });

        if st.hover_id == Some("ntfs:dismiss") {
            surf.fill_rect(close_x, dm_y, close_w, dm_h, pal.hover);
        }
        let ccx = close_x + close_w / 2;
        let ccy = pane_y + ban_h / 2;
        let cs = sp(4, scale);
        draw_line_simple(surf, ccx - cs, ccy - cs, ccx + cs, ccy + cs, thick1, ban_fg);
        draw_line_simple(surf, ccx + cs, ccy - cs, ccx - cs, ccy + cs, thick1, ban_fg);
        out.hits.push(HitRect { id: "ntfs:dismiss".into(), x: close_x, y: dm_y, w: close_w, h: dm_h });

        pane_y += ban_h;
        pane_h = (pane_h - ban_h).max(sp(40, scale));
    }

    // ---- 4C. Content Pane (Single or Dual-Pane Split View)
    if let Some(tab2) = st.secondary_tab {
        let div_w = sp(3, scale).max(2);
        let ind_h = sp(2, scale).max(2);
        let p1_w = ((main_content_w - div_w) / 2).max(sp(120, scale));
        let p2_x = content_x + p1_w + div_w;
        let p2_w = (main_content_w - p1_w - div_w).max(sp(120, scale));

        // Top active-pane accent indicators
        surf.fill_rect(
            content_x,
            pane_y,
            p1_w,
            ind_h,
            if st.active_pane == 0 { pal.accent } else { pal.rule },
        );
        surf.fill_rect(
            p2_x,
            pane_y,
            p2_w,
            ind_h,
            if st.active_pane == 1 { pal.accent } else { pal.rule },
        );
        surf.fill_rect(content_x + p1_w, pane_y, div_w, pane_h, pal.splitter);

        let p1_y = pane_y + ind_h;
        let p1_h = (pane_h - ind_h).max(sp(40, scale));
        out.content_rect = (content_x, p1_y, p1_w, p1_h);

        // Render Primary Pane (Pane 0)
        if tab.loc == Location::ThisPc || tab.view == ViewMode::ThisPc {
            render_this_pc(surf, text, icons, pal, scale, st, (content_x, p1_y, p1_w, p1_h), &mut out);
        } else if tab.loc == Location::QuickAccess {
            render_quick_access_page(surf, text, icons, pal, scale, st, (content_x, p1_y, p1_w, p1_h), &mut out);
        } else if tab.view == ViewMode::Details {
            render_details_view(surf, text, icons, pal, scale, st, tab, (content_x, p1_y, p1_w, p1_h), &mut out);
        } else if tab.view == ViewMode::Tiles {
            render_tiles_view(surf, text, icons, pal, scale, st, tab, (content_x, p1_y, p1_w, p1_h), &mut out);
        } else {
            render_icon_view(surf, text, icons, pal, scale, st, tab, (content_x, p1_y, p1_w, p1_h), &mut out);
        }

        // Secondary Pane compact path header bar
        let hdr_h = sp(24, scale);
        let p2_hdr_y = pane_y + ind_h;
        surf.fill_rect(p2_x, p2_hdr_y, p2_w, hdr_h, pal.chrome);
        surf.fill_rect(p2_x, p2_hdr_y + hdr_h - thick1, p2_w, thick1, pal.chrome_line);
        let p2_title = tab2.loc.title_with_drives(st.local_drives, st.net_drives);
        let p2_path_str = tab2
            .loc
            .as_dir()
            .map(|p| p.display().to_string())
            .unwrap_or(p2_title);
        let p2_el = text.elide_right(&p2_path_str, p2_w - sp(16, scale), 11.5, scale, FontRole::UiRegular);
        draw_vcentered(
            surf,
            text,
            &p2_el,
            p2_x + sp(8, scale),
            p2_hdr_y,
            hdr_h,
            p2_x + p2_w - sp(6, scale),
            scale,
            if st.active_pane == 1 { pal.text } else { pal.dim },
        );
        out.hits.push(HitRect {
            id: "pane2:header".into(),
            x: p2_x,
            y: p2_hdr_y,
            w: p2_w,
            h: hdr_h,
        });

        let p2_body_y = p2_hdr_y + hdr_h;
        let p2_body_h = (pane_h - ind_h - hdr_h).max(sp(40, scale));
        let p2_rect = (p2_x, p2_body_y, p2_w, p2_body_h);
        out.pane2_content_rect = Some(p2_rect);

        let mut out2 = LayoutOutput::default();
        if tab2.loc == Location::ThisPc || tab2.view == ViewMode::ThisPc {
            render_this_pc(surf, text, icons, pal, scale, st, p2_rect, &mut out2);
        } else if tab2.loc == Location::QuickAccess {
            render_quick_access_page(surf, text, icons, pal, scale, st, p2_rect, &mut out2);
        } else if tab2.view == ViewMode::Details {
            render_details_view(surf, text, icons, pal, scale, st, tab2, p2_rect, &mut out2);
        } else if tab2.view == ViewMode::Tiles {
            render_tiles_view(surf, text, icons, pal, scale, st, tab2, p2_rect, &mut out2);
        } else {
            render_icon_view(surf, text, icons, pal, scale, st, tab2, p2_rect, &mut out2);
        }
        for mut h in out2.hits {
            h.id = format!("pane2:{}", h.id);
            out.hits.push(h);
        }
        out.pane2_item_rects = out2.item_rects;
        out.pane2_max_scroll = out2.max_scroll;
        out.pane2_sb = out2.content_sb;
        out.pane2_visible_cols = out2.visible_cols;
        out.pane2_visible_rows = out2.visible_rows;
    } else {
        out.content_rect = (content_x, pane_y, main_content_w, pane_h);
        if tab.loc == Location::ThisPc || tab.view == ViewMode::ThisPc {
            render_this_pc(surf, text, icons, pal, scale, st, (content_x, pane_y, main_content_w, pane_h), &mut out);
        } else if tab.loc == Location::QuickAccess {
            render_quick_access_page(surf, text, icons, pal, scale, st, (content_x, pane_y, main_content_w, pane_h), &mut out);
        } else if tab.view == ViewMode::Details {
            render_details_view(surf, text, icons, pal, scale, st, tab, (content_x, pane_y, main_content_w, pane_h), &mut out);
        } else if tab.view == ViewMode::Tiles {
            render_tiles_view(surf, text, icons, pal, scale, st, tab, (content_x, pane_y, main_content_w, pane_h), &mut out);
        } else {
            render_icon_view(surf, text, icons, pal, scale, st, tab, (content_x, pane_y, main_content_w, pane_h), &mut out);
        }
    }

    // Type-ahead floating prefix badge (bottom-right of content pane)
    if let Some(ta) = st.type_ahead_badge {
        if !ta.is_empty() {
            let label = format!("Jump: {ta}");
            let tw = text.measure_width(&label, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
            let bw = tw + sp(16, scale);
            let bh = sp(24, scale);
            let bx = (content_x + content_w - bw - sp(16, scale)).max(content_x + sp(8, scale));
            let by = (pane_y + pane_h - bh - sp(10, scale)).max(pane_y + sp(4, scale));
            surf.fill_rect(bx, by, bw, bh, pal.nav);
            surf.stroke_rect(bx, by, bw, bh, thick1, pal.accent);
            draw_vcentered(surf, text, &label, bx + sp(8, scale), by, bh, bx + bw - sp(4, scale), scale, pal.text);
        }
    }

    // Rubber-band selection rectangle overlay
    if let Some((rx, ry, rw, rh)) = st.rubber_band {
        if rw > 2 && rh > 2 {
            let x0 = rx.max(content_x);
            let y0 = ry.max(pane_y);
            let x1 = (rx + rw).min(content_x + content_w);
            let y1 = (ry + rh).min(pane_y + pane_h);
            if x1 > x0 && y1 > y0 {
                surf.blend_rect(x0, y0, x1 - x0, y1 - y0, pal.accent, 55);
                surf.stroke_rect(x0, y0, x1 - x0, y1 - y0, thick1, pal.accent);
            }
        }
    }

    // ------------------------------------------------------------------
    // 5. Status Bar (22px logical)
    // ------------------------------------------------------------------
    let sy = h - m - status_h;
    surf.fill_rect(ix, sy, iw, status_h, pal.status);

    let status_tab = if st.active_pane == 1 {
        st.secondary_tab.unwrap_or(tab)
    } else {
        tab
    };
    let total_count = if status_tab.loc == Location::ThisPc {
        st.local_drives.len() + st.net_drives.len()
    } else if status_tab.loc == Location::QuickAccess {
        st.pins.iter().filter(|p| p.is_dir()).count()
    } else {
        status_tab.filtered.len()
    };
    let folder_file_bytes = if matches!(status_tab.loc, Location::ThisPc | Location::QuickAccess) {
        None
    } else {
        let mut has_file = false;
        let mut sum: u64 = 0;
        for &idx in &status_tab.filtered {
            if let Some(e) = status_tab.entries.get(idx) {
                if !e.is_dir {
                    has_file = true;
                    sum = sum.saturating_add(e.size);
                }
            }
        }
        has_file.then_some(sum)
    };
    let sel_entries = if status_tab.loc == Location::ThisPc { Vec::new() } else { status_tab.selected_entries() };
    let free = match &status_tab.loc {
        Location::Dir(p) if sel_entries.is_empty() => icons.status.free_space(p),
        _ => None,
    };
    let dims = match sel_entries[..] {
        [e] => icons.status.dimensions(e),
        _ => None,
    };
    let mut segs = status_info::segments(total_count, folder_file_bytes, &sel_entries, free, dims);
    if st.status_notice.is_some() {
        // A message needs the room more than the details do.
        segs.truncate(if sel_entries.is_empty() { 1 } else { 2 });
    }

    let mut sx = ix + sp(14, scale);
    let status_max_x = ix + iw - sp(180, scale);
    for (n, seg) in segs.iter().enumerate() {
        // A part that does not fit is left out instead of cut in the middle.
        let seg_w = text.measure_width(seg, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        if n > 0 && sx + seg_w > status_max_x {
            break;
        }
        let tw = draw_vcentered(surf, text, seg, sx, sy, status_h, status_max_x, scale, pal.dim);
        sx += tw + sp(10, scale);
        surf.fill_rect(sx, sy + sp(5, scale), thick1, sp(13, scale), pal.status_line);
        sx += sp(11, scale);
    }

    if let Some(notice) = st.status_notice {
        draw_vcentered(surf, text, notice, sx, sy, status_h, status_max_x, scale, pal.link);
    }

    if tab.loc != Location::ThisPc {
        let btn_w = sp(21, scale);
        let large_x = ix + iw - sp(23, scale);
        let details_x = ix + iw - sp(44, scale);
        let slider_w = sp(110, scale);
        let slider_x = ix + iw - sp(52, scale) - slider_w;
        out.slider_rect = (slider_x, sy, slider_w, status_h);

        let groove_y = sy + status_h / 2;
        surf.fill_rect(slider_x + sp(4, scale), groove_y, slider_w - sp(8, scale), thick1, pal.slider_groove);
        let step_frac = match tab.view {
            ViewMode::Details => 0.0,
            ViewMode::List => 0.2,
            ViewMode::SmallIcons => 0.4,
            ViewMode::MediumIcons => 0.6,
            ViewMode::LargeIcons => 0.8,
            ViewMode::ExtraLargeIcons => 1.0,
            ViewMode::Tiles => 0.5,
            ViewMode::ThisPc => 0.0,
        };
        let handle_w = sp(8, scale);
        let handle_h = sp(14, scale);
        let hx = slider_x + sp(4, scale) + ((slider_w - sp(8, scale) - handle_w) as f32 * step_frac).round() as i32;
        let hcol = if st.hover_id == Some("status:slider") || st.dragging_zoom {
            pal.slider_handle_hover
        } else {
            pal.slider_handle
        };
        surf.fill_rect(hx, sy + (status_h - handle_h) / 2, handle_w, handle_h, hcol);
        out.hits.push(HitRect { id: "status:slider".into(), x: slider_x, y: sy, w: slider_w, h: status_h });

        let det_on = tab.view == ViewMode::Details;
        if det_on {
            surf.fill_rect(details_x, sy + thick1, btn_w, status_h - thick1 * 2, pal.toggle_on);
            surf.stroke_rect(details_x, sy + thick1, btn_w, status_h - thick1 * 2, thick1, pal.toggle_on_edge);
        } else if st.hover_id == Some("status:details") {
            surf.fill_rect(details_x, sy + thick1, btn_w, status_h - thick1 * 2, pal.toggle_hover);
        }
        let dcx = details_x + btn_w / 2;
        let dcy = sy + status_h / 2;
        for dy in [-4, -1, 2, 5] {
            surf.fill_rect(dcx - sp(5, scale), dcy + sp(dy, scale), sp(2, scale), thick1, pal.text);
            surf.fill_rect(dcx - sp(2, scale), dcy + sp(dy, scale), sp(7, scale), thick1, pal.text);
        }
        out.hits.push(HitRect { id: "status:details".into(), x: details_x, y: sy, w: btn_w, h: status_h });

        let lg_on = tab.view == ViewMode::LargeIcons;
        if lg_on {
            surf.fill_rect(large_x, sy + thick1, btn_w, status_h - thick1 * 2, pal.toggle_on);
            surf.stroke_rect(large_x, sy + thick1, btn_w, status_h - thick1 * 2, thick1, pal.toggle_on_edge);
        } else if st.hover_id == Some("status:large") {
            surf.fill_rect(large_x, sy + thick1, btn_w, status_h - thick1 * 2, pal.toggle_hover);
        }
        let lcx = large_x + btn_w / 2;
        let lcy = sy + status_h / 2;
        let sq = sp(4, scale);
        surf.stroke_rect(lcx - sp(5, scale), lcy - sp(5, scale), sq, sq, thick1, pal.text);
        surf.stroke_rect(lcx + sp(1, scale), lcy - sp(5, scale), sq, sq, thick1, pal.text);
        surf.stroke_rect(lcx - sp(5, scale), lcy + sp(1, scale), sq, sq, thick1, pal.text);
        surf.stroke_rect(lcx + sp(1, scale), lcy + sp(1, scale), sq, sq, thick1, pal.text);
        out.hits.push(HitRect { id: "status:large".into(), x: large_x, y: sy, w: btn_w, h: status_h });
    }

    out
}

#[allow(clippy::too_many_arguments)]
fn render_this_pc(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut ExplorerIcons,
    pal: &ExplorerPalette,
    scale: f32,
    st: &RenderState<'_>,
    rect: (i32, i32, i32, i32),
    out: &mut LayoutOutput,
) {
    let (rx, ry, rw, rh) = rect;
    surf.fill_rect(rx, ry, rw, rh, pal.pc_bg);

    let thick1 = sp(1, scale).max(1);
    let head_h = sp(28, scale);
    let tile_w = sp(249, scale);
    let tile_h = sp(53, scale);
    let pitch_x = sp(252, scale);
    let pitch_y = sp(58, scale);
    let left_pad = sp(18, scale);
    let cols = ((rw - left_pad - sp(8, scale)) / pitch_x).max(1);
    out.visible_cols = cols;
    out.visible_rows = ((rh - head_h) / pitch_y).max(1);
    let px48 = sp(48, scale) as u32;

    let groups: [(&str, &[DriveInfo]); 2] = [
        ("Devices and drives", st.local_drives),
        ("Network locations", st.net_drives),
    ];

    let mut cy = ry;
    for (gname, drives) in groups {
        if drives.is_empty() {
            continue;
        }
        let collapsed = st.collapsed_groups.contains(gname);
        let gid = format!("pcgroup:{gname}");
        let h_cy = cy + sp(15, scale);
        draw_chevron(surf, rx + sp(14, scale), h_cy, if collapsed { 'r' } else { 'd' }, sp(3, scale), thick1, pal.group_chevron);
        let htxt = format!("{gname} ({})", drives.len());
        let hcol = if st.hover_id == Some(gid.as_str()) { pal.group_hover } else { pal.text };
        let htw = draw_vcentered(surf, text, &htxt, rx + sp(25, scale), cy + sp(3, scale), sp(24, scale), rx + rw - sp(8, scale), scale, hcol);
        let line_x = rx + sp(25, scale) + htw + sp(8, scale);
        let line_w = (rx + rw - line_x - sp(6, scale)).max(0);
        if line_w > 0 {
            surf.fill_rect(line_x, h_cy, line_w, thick1, pal.group_line);
        }
        out.hits.push(HitRect { id: gid, x: rx, y: cy, w: rw, h: head_h });
        cy += head_h;

        if collapsed {
            continue;
        }

        for (i, d) in drives.iter().enumerate() {
            let col = i as i32 % cols;
            let row = i as i32 / cols;
            let tx = rx + left_pad + col * pitch_x;
            let ty = cy + row * pitch_y;
            if ty + tile_h > ry + rh {
                continue;
            }
            let did = format!("pctile:{}", d.key);
            let is_sel = st.selected_drive_key == Some(d.key.as_str());
            let is_hov = st.hover_id == Some(did.as_str());
            if is_sel {
                surf.fill_rect(tx, ty, tile_w, tile_h, pal.selfocus);
            } else if is_hov {
                surf.fill_rect(tx, ty, tile_w, tile_h, pal.hover);
            }

            if let Some(pix) = icons.load(d.icon_name(), px48) {
                surf.blit_icon(tx + sp(3, scale), ty + sp(3, scale), &pix);
            }
            let label_x = tx + sp(56, scale);
            let max_lw = sp(190, scale);
            let dname = text.elide_right(&d.name, max_lw, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
            draw_vcentered(surf, text, &dname, label_x, ty + sp(1, scale), sp(18, scale), label_x + max_lw, scale, pal.text);

            if let (Some(tot), Some(free)) = (d.total_bytes, d.free_bytes) {
                if tot > 0 {
                    let bar_x = tx + sp(55, scale);
                    let bar_y = ty + sp(19, scale);
                    let bar_w = sp(190, scale);
                    let bar_h = sp(15, scale);
                    surf.fill_rect(bar_x, bar_y, bar_w, bar_h, pal.progress_border);
                    surf.fill_rect(bar_x + thick1, bar_y + thick1, bar_w - thick1 * 2, bar_h - thick1 * 2, pal.progress_track);
                    let inner_w = bar_w - thick1 * 2;
                    let fill_w = ((inner_w as f32) * d.used_frac()).round() as i32;
                    if fill_w > 0 {
                        let fcol = if d.is_almost_full() { pal.bar_full } else { pal.bar };
                        surf.fill_rect(bar_x + thick1, bar_y + thick1, fill_w, bar_h - thick1 * 2, fcol);
                    }
                    let sub = format!("{} free of {}", fs_ops::fmt_size(free), fs_ops::fmt_size(tot));
                    draw_vcentered(surf, text, &sub, label_x, ty + sp(35, scale), sp(17, scale), label_x + max_lw, scale, pal.dim);
                }
            } else if d.locked {
                let (s1, s2) = fs_ops::encrypted_subtitle_lines(d);
                let s1e = text.elide_right(&s1, max_lw, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
                let s2e = text.elide_right(&s2, max_lw, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
                draw_vcentered(surf, text, &s1e, label_x, ty + sp(18, scale), sp(17, scale), label_x + max_lw, scale, pal.dim);
                draw_vcentered(surf, text, &s2e, label_x, ty + sp(35, scale), sp(17, scale), label_x + max_lw, scale, pal.note);
            } else if d.kind == "disconnected" {
                draw_vcentered(surf, text, "Disconnected", label_x, ty + sp(18, scale), sp(17, scale), label_x + max_lw, scale, pal.dim);
            }

            out.hits.push(HitRect { id: did, x: tx, y: ty, w: tile_w, h: tile_h });
        }
        let rows = (drives.len() as i32 + cols - 1) / cols;
        cy += rows * pitch_y - (pitch_y - tile_h) + sp(6, scale);
    }
}

#[allow(clippy::too_many_arguments)]
fn render_quick_access_page(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut ExplorerIcons,
    pal: &ExplorerPalette,
    scale: f32,
    st: &RenderState<'_>,
    rect: (i32, i32, i32, i32),
    out: &mut LayoutOutput,
) {
    let (rx, ry, rw, rh) = rect;
    surf.fill_rect(rx, ry, rw, rh, pal.bg);
    let thick1 = sp(1, scale).max(1);

    let hw = draw_vcentered(surf, text, "Frequent folders", rx + sp(20, scale), ry + sp(6, scale), sp(24, scale), rx + rw, scale, pal.text);
    surf.fill_rect(rx + sp(28, scale) + hw, ry + sp(18, scale), (rw - sp(44, scale) - hw).max(0), thick1, pal.group_line);

    let tile_w = sp(220, scale);
    let tile_h = sp(54, scale);
    let cols = ((rw - sp(24, scale)) / (tile_w + sp(8, scale))).max(1);
    let px48 = sp(48, scale) as u32;
    for (i, p) in st.pins.iter().enumerate() {
        if !p.is_dir() {
            continue;
        }
        let col = i as i32 % cols;
        let row = i as i32 / cols;
        let tx = rx + sp(20, scale) + col * (tile_w + sp(8, scale));
        let ty = ry + sp(38, scale) + row * (tile_h + sp(8, scale));
        let id = format!("qatile:{i}");
        if st.hover_id == Some(id.as_str()) {
            surf.fill_rect(tx, ty, tile_w, tile_h, pal.hover);
        }
        if let Some(pix) = icons.load(fs_ops::qa_icon_name(p), px48) {
            surf.blit_icon(tx + sp(4, scale), ty + sp(3, scale), &pix);
        }
        let nm = p.file_name().and_then(|s| s.to_str()).unwrap_or("Folder");
        draw_vcentered(surf, text, nm, tx + sp(58, scale), ty + sp(6, scale), sp(20, scale), tx + tile_w - sp(6, scale), scale, pal.text);
        let par = p.parent().map(|x| x.display().to_string()).unwrap_or_default();
        let par_e = text.elide_right(&par, tile_w - sp(64, scale), FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        draw_vcentered(surf, text, &par_e, tx + sp(58, scale), ty + sp(26, scale), sp(18, scale), tx + tile_w - sp(6, scale), scale, pal.dim);
        out.hits.push(HitRect { id, x: tx, y: ty, w: tile_w, h: tile_h });
    }
}

#[allow(clippy::too_many_arguments)]
fn render_details_view(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut ExplorerIcons,
    pal: &ExplorerPalette,
    scale: f32,
    st: &RenderState<'_>,
    tab: &ExplorerTab,
    rect: (i32, i32, i32, i32),
    out: &mut LayoutOutput,
) {
    let (rx, ry, rw, rh) = rect;
    surf.fill_rect(rx, ry, rw, rh, pal.bg);

    let thick1 = sp(1, scale).max(1);
    let head_h = sp(25, scale);
    let row_h = sp(22, scale);
    let px16 = sp(16, scale) as u32;

    let total_rows = tab.filtered.len() as i32;
    let list_h = (rh - head_h).max(row_h);
    let visible_rows = (list_h / row_h).max(1);
    out.visible_cols = 1;
    out.visible_rows = visible_rows;
    let need_sb = total_rows > visible_rows;
    let sb_w = if need_sb { sp(17, scale) } else { 0 };
    let usable_w = (rw - sb_w).max(sp(120, scale));
    out.max_scroll = (total_rows - visible_rows).max(0);

    let show_in_folder = matches!(tab.loc, Location::Search { .. } | Location::Recent);
    let mut c0 = sp(st.col_widths_log[0], scale);
    let c1 = sp(st.col_widths_log[1], scale);
    let c2 = sp(st.col_widths_log[2], scale);
    let c3 = sp(st.col_widths_log[3], scale);
    let c_tags = if st.show_col_tags { sp(130, scale) } else { 0 };
    let c_rating = if st.show_col_rating { sp(92, scale) } else { 0 };
    let extra_w = c_tags + c_rating + if show_in_folder { sp(180, scale) } else { 0 };
    if extra_w > 0 {
        let overflow = (c0 + c1 + c2 + c3 + extra_w) - usable_w;
        if overflow > 0 {
            c0 = (c0 - overflow).max(sp(150, scale));
        }
    }
    let c4 = if show_in_folder {
        (usable_w - (c0 + c1 + c2 + c3 + c_tags + c_rating)).max(sp(140, scale))
    } else {
        0
    };

    let mut cols: Vec<(usize, &str, i32, bool)> = vec![
        (0, "Name", c0, true),
        (1, "Date modified", c1, true),
        (2, "Type", c2, true),
        (3, "Size", c3, true),
    ];
    if st.show_col_tags {
        cols.push((5, "Tags", c_tags, true));
    }
    if st.show_col_rating {
        cols.push((6, "Rating", c_rating, true));
    }
    if show_in_folder {
        cols.push((4, "In folder", c4, false));
    }

    let mut hx = rx;
    // Empty header background hit so right-clicking anywhere on the header opens column chooser
    out.hits.push(HitRect { id: "col_header_bg".into(), x: rx, y: ry, w: usable_w, h: head_h });
    for (ci, title, cw, sortable) in &cols {
        let ci = *ci;
        let cw = *cw;
        let clamped_w = cw.min((rx + usable_w - hx).max(0));
        if clamped_w <= 0 {
            break;
        }
        let hid = format!("col:{ci}");
        if st.hover_id == Some(hid.as_str()) {
            surf.fill_rect(hx, ry, clamped_w, head_h, pal.head_hover);
        }
        draw_vcentered(surf, text, title, hx + sp(6, scale), ry, head_h, hx + clamped_w - sp(16, scale), scale, pal.head_text);
        if *sortable && tab.sort as usize == ci {
            let sx = hx + clamped_w - sp(12, scale);
            let sy = ry + head_h / 2;
            let tri = sp(3, scale);
            if tab.sort_desc {
                for row in 0..=tri {
                    surf.fill_rect(sx - row, sy - tri / 2 + row, row * 2 + 1, 1, pal.head_text);
                }
            } else {
                for row in 0..=tri {
                    surf.fill_rect(sx - (tri - row), sy - tri / 2 + row, (tri - row) * 2 + 1, 1, pal.head_text);
                }
            }
        }
        surf.fill_rect(hx + clamped_w - thick1, ry + sp(2, scale), thick1, head_h - sp(4, scale), pal.head_line);
        out.hits.push(HitRect { id: hid, x: hx, y: ry, w: clamped_w, h: head_h });
        if ci < 4 {
            // Draggable column divider hit zone centered on right edge of resizable columns 0..=3
            let div_w = sp(7, scale).max(6);
            out.hits.push(HitRect {
                id: format!("col_div:{ci}"),
                x: hx + clamped_w - div_w / 2,
                y: ry,
                w: div_w,
                h: head_h,
            });
        }
        hx += clamped_w;
    }

    if tab.filtered.is_empty() {
        let msg = tab.empty_message(st.search_loading);
        let mw = text.measure_width(msg, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        draw_vcentered(surf, text, msg, rx + (usable_w - mw) / 2, ry + head_h + sp(20, scale), sp(24, scale), rx + usable_w, scale, pal.empty_text);
        return;
    }

    let start_row = tab.scroll.clamp(0, out.max_scroll) as usize;
    let mut row_y = ry + head_h;
    for &idx in tab.filtered.iter().skip(start_row) {
        if row_y + row_h > ry + rh {
            break;
        }
        let e = &tab.entries[idx];
        let depth = tab.entry_depth(idx) as i32;
        let indent_px = depth * sp(16, scale);
        let rid = format!("row:{idx}");
        let exp_id = format!("exp:{idx}");
        let is_sel = tab.selected.contains(&idx);
        let is_hov = st.hover_id == Some(rid.as_str()) || st.hover_id == Some(exp_id.as_str());
        let is_cut = st.cut_paths.contains(&e.path);

        if is_sel {
            surf.fill_rect(rx, row_y, usable_w, row_h, if st.active_window { pal.selfocus } else { pal.sel });
        } else if is_hov {
            surf.fill_rect(rx, row_y, usable_w, row_h, pal.hover);
        }

        let chev_cx = rx + sp(8, scale) + indent_px;
        let is_expanded = e.is_dir && tab.is_expanded(&e.path);
        if e.is_dir && tab.loc.has_tree() {
            let dir_ch = if is_expanded { 'd' } else { 'r' };
            let ccol = if st.hover_id == Some(exp_id.as_str()) {
                let row_bg = if !is_sel {
                    pal.hover
                } else if st.active_window {
                    pal.selfocus
                } else {
                    pal.sel
                };
                theme::ensure_visible_on_bg(pal.accent, row_bg, 3.0)
            } else {
                pal.chevron_closed
            };
            draw_chevron(surf, chev_cx, row_y + row_h / 2, dir_ch, sp(3, scale), thick1, ccol);
        } else if e.is_dir {
            draw_chevron(surf, chev_cx, row_y + row_h / 2, 'r', sp(3, scale), thick1, pal.chevron_closed);
        }

        let ic_x = rx + sp(22, scale) + indent_px;
        if let Some(pix) = icons.load(&e.icon_name, px16) {
            if ic_x + px16 as i32 <= rx + c0 {
                surf.blit_icon(ic_x, row_y + (row_h - px16 as i32) / 2, &pix);
            }
        }

        let name_x = rx + sp(44, scale) + indent_px;
        let name_max_w = (c0 - sp(50, scale) - indent_px).max(sp(30, scale));
        let txt_col = if is_cut { pal.disabled } else { pal.text };
        let dim_col = if is_cut { pal.disabled } else { pal.dim };

        if let Some(ren) = st.inline_rename.filter(|r| r.idx == idx) {
            let bw = name_max_w.max(sp(140, scale)).min((rx + usable_w - name_x).max(sp(60, scale)));
            draw_inline_rename_box(
                surf,
                text,
                pal,
                scale,
                ren,
                (name_x - sp(2, scale), row_y + thick1, bw, row_h - thick1 * 2),
                out,
            );
        } else {
            let disp_name = display_entry_name(e, st.show_ext);
            let n_e = text.elide_right(&disp_name, name_max_w, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
            draw_vcentered(surf, text, &n_e, name_x, row_y, row_h, rx + c0 - sp(4, scale), scale, txt_col);
        }

        let x1 = rx + c0;
        if x1 < rx + usable_w {
            let dt = fs_ops::fmt_mtime(e.mtime);
            let dt_e = text.elide_right(&dt, (c1 - sp(10, scale)).max(0), FONT_LOGICAL_PX, scale, FontRole::UiRegular);
            draw_vcentered(surf, text, &dt_e, x1 + sp(6, scale), row_y, row_h, x1 + c1 - sp(4, scale), scale, dim_col);
        }

        let x2 = x1 + c1;
        if x2 < rx + usable_w {
            let ty_e = text.elide_right(&e.kind_label, (c2 - sp(10, scale)).max(0), FONT_LOGICAL_PX, scale, FontRole::UiRegular);
            draw_vcentered(surf, text, &ty_e, x2 + sp(6, scale), row_y, row_h, x2 + c2 - sp(4, scale), scale, dim_col);
        }

        let x3 = x2 + c2;
        if x3 < rx + usable_w {
            let sz_s = size_cell_text(e);
            let sw_px = text.measure_width(&sz_s, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
            let sz_x = (x3 + c3 - sp(8, scale) - sw_px).max(x3 + sp(4, scale));
            draw_vcentered(surf, text, &sz_s, sz_x, row_y, row_h, x3 + c3 - sp(4, scale), scale, dim_col);
        }

        let mut next_x = x3 + c3;
        if st.show_col_tags && next_x < rx + usable_w {
            let tags_s = fs_ops::get_tags(&e.path).join(", ");
            if !tags_s.is_empty() {
                let te = text.elide_right(&tags_s, (c_tags - sp(10, scale)).max(0), FONT_LOGICAL_PX, scale, FontRole::UiRegular);
                draw_vcentered(surf, text, &te, next_x + sp(6, scale), row_y, row_h, next_x + c_tags - sp(4, scale), scale, dim_col);
            }
            next_x += c_tags;
        }
        if st.show_col_rating && next_x < rx + usable_w {
            let r = fs_ops::get_rating(&e.path);
            if r > 0 {
                let stars = "\u{2605}".repeat(r as usize);
                draw_vcentered(surf, text, &stars, next_x + sp(6, scale), row_y, row_h, next_x + c_rating - sp(4, scale), scale, (240, 185, 25));
            }
            next_x += c_rating;
        }
        if show_in_folder {
            let rem_w = (rx + usable_w - next_x).max(0);
            if rem_w > sp(20, scale) {
                let par = e
                    .path
                    .parent()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                let par_e = text.elide_right(&par, (rem_w - sp(10, scale)).max(0), FONT_LOGICAL_PX, scale, FontRole::UiRegular);
                draw_vcentered(surf, text, &par_e, next_x + sp(6, scale), row_y, row_h, rx + usable_w - sp(4, scale), scale, dim_col);
            }
        }

        out.hits.push(HitRect { id: rid, x: rx, y: row_y, w: usable_w, h: row_h });
        if e.is_dir && tab.loc.has_tree() {
            // Pushed AFTER `row:{idx}` so reverse hit-testing catches chevron clicks first
            out.hits.push(HitRect {
                id: exp_id,
                x: rx + indent_px,
                y: row_y,
                w: sp(20, scale),
                h: row_h,
            });
        }
        out.item_rects.push((idx, rx, row_y, usable_w, row_h));
        row_y += row_h;
    }

    if need_sb {
        let sbx = rx + rw - sb_w;
        if let Some(sb) = VScrollbar::from_counts(
            sbx,
            ry + head_h,
            sb_w,
            list_h,
            visible_rows,
            total_rows,
            tab.scroll,
            sp(24, scale),
            (14.0 * scale).round() as i32,
        ) {
            surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
            let hcol = if st.hover_id == Some("scroll:thumb")
                || st.hover_id == Some("pane2:scroll:thumb")
                || st.dragging_content_scroll
            {
                pal.scroll_handle_hover
            } else {
                pal.scroll_handle
            };
            surf.fill_rect(sb.track_x + thick1, sb.thumb_y, (sb.track_w - thick1 * 2).max(2), sb.thumb_h, hcol);
            out.content_sb = Some(sb);
            out.content_sb_rect = (sb.hit_x, sb.track_y, sb.hit_w, sb.track_h);
            out.hits.push(HitRect {
                id: "scroll:thumb".into(),
                x: sb.hit_x,
                y: sb.track_y,
                w: sb.hit_w,
                h: sb.track_h,
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_icon_view(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut ExplorerIcons,
    pal: &ExplorerPalette,
    scale: f32,
    st: &RenderState<'_>,
    tab: &ExplorerTab,
    rect: (i32, i32, i32, i32),
    out: &mut LayoutOutput,
) {
    let (rx, ry, rw, rh) = rect;
    surf.fill_rect(rx, ry, rw, rh, pal.bg);

    let thick1 = sp(1, scale).max(1);
    let icon_log = tab.view.icon_logical_px();
    let icon_px = sp(icon_log, scale) as u32;
    let (cell_w_log, cell_h_log) = tab.view.cell_logical_size();
    let cell_w = sp(cell_w_log, scale);
    let cell_h = sp(cell_h_log, scale);
    let pad = sp(10, scale);
    let compact = tab.view.is_compact_icon_list();

    if tab.filtered.is_empty() {
        let msg = tab.empty_message(st.search_loading);
        let mw = text.measure_width(msg, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        draw_vcentered(surf, text, msg, rx + (rw - mw) / 2, ry + sp(26, scale), sp(24, scale), rx + rw, scale, pal.empty_text);
        return;
    }

    let sb_w_full = sp(10, scale);
    let cols_no_sb = ((rw - pad * 2) / cell_w).max(1);
    let vis_rows = ((rh - pad) / cell_h).max(1);
    let total_rows_probe = ((tab.filtered.len() as i32) + cols_no_sb - 1) / cols_no_sb;
    let need_sb = total_rows_probe > vis_rows;
    let sb_w = if need_sb { sb_w_full } else { 0 };
    let usable_w = (rw - sb_w).max(sp(80, scale));
    let cols = ((usable_w - pad * 2) / cell_w).max(1);
    out.visible_cols = cols;
    out.visible_rows = vis_rows;
    let total_rows = ((tab.filtered.len() as i32) + cols - 1) / cols;
    out.max_scroll = (total_rows - vis_rows).max(0);

    let start_row = tab.scroll.clamp(0, out.max_scroll);
    let start_idx = (start_row * cols) as usize;
    let mut deferred_rename: Option<(i32, i32, i32, i32)> = None;

    for (pos, &idx) in tab.filtered.iter().skip(start_idx).enumerate() {
        let (col, row) = if tab.view == ViewMode::List {
            // Python QListView.Flow.TopToBottom for List mode
            let r = pos as i32 % vis_rows;
            let c = pos as i32 / vis_rows;
            if c >= cols {
                break;
            }
            (c, r)
        } else {
            let c = pos as i32 % cols;
            let r = pos as i32 / cols;
            (c, r)
        };
        let cx = rx + pad + col * cell_w;
        let cy = ry + pad + row * cell_h;
        if cy + cell_h > ry + rh + sp(12, scale) {
            break;
        }
        let e = &tab.entries[idx];
        let rid = format!("row:{idx}");
        let is_sel = tab.selected.contains(&idx);
        let is_hov = st.hover_id == Some(rid.as_str());
        let is_cut = st.cut_paths.contains(&e.path);
        let txt_col = if is_cut { pal.disabled } else { pal.text };
        let bw = (cell_w - sp(4, scale)).max(sp(32, scale));
        let bh = (cell_h - sp(4, scale)).max(sp(18, scale));

        if is_sel {
            surf.fill_rect(cx, cy, bw, bh, if is_hov { pal.cell_sel_hover } else { pal.selfocus });
        } else if is_hov {
            surf.fill_rect(cx, cy, bw, bh, pal.hover);
        }

        if compact {
            // Compact horizontal row: 16px icon on left, single-line label on right
            if let Some(p) = icons.load(&e.icon_name, icon_px) {
                surf.blit_icon(cx + sp(4, scale), cy + (bh - p.h as i32) / 2, &p);
            }
            let tx = cx + sp(26, scale);
            let max_tw = (bw - sp(30, scale)).max(sp(24, scale));
            if st.inline_rename.is_some_and(|r| r.idx == idx) {
                let rbw = max_tw.max(sp(140, scale)).min((rx + usable_w - tx - sp(2, scale)).max(sp(60, scale)));
                deferred_rename = Some((tx - sp(2, scale), cy, rbw, bh));
            } else {
                let disp = display_entry_name(e, st.show_ext);
                let lbl = text.elide_right(&disp, max_tw, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
                draw_vcentered(surf, text, &lbl, tx, cy, bh, cx + bw - sp(4, scale), scale, txt_col);
            }
        } else {
            // Grid icon cell (Medium 48px, Large 96px, ExtraLarge 256px) with 2-line centered wrapped label
            let pix = if e.is_dir && e.icon_name == "folder" && icon_log >= 48 && st.folder_previews {
                icons
                    .load_folder_preview(&e.path, e.mtime, icon_px)
                    .or_else(|| icons.load(&e.icon_name, icon_px))
            } else if (e.is_image || e.is_video || e.name_lower.ends_with(".pdf")) && icon_log >= 48 {
                icons.load_thumb(&e.path, icon_px).or_else(|| icons.load(&e.icon_name, icon_px))
            } else {
                icons.load(&e.icon_name, icon_px)
            };
            if let Some(p) = pix {
                let px_x = cx + (bw - p.w as i32) / 2;
                let px_y = cy + sp(6, scale) + (icon_px as i32 - p.h as i32) / 2;
                surf.blit_icon(px_x, px_y, &p);
            }

            let lbl_y = cy + sp(10, scale) + icon_px as i32;
            let lbl_max_w = (bw - sp(8, scale)).max(sp(32, scale));
            if let Some(ren) = st.inline_rename.filter(|r| r.idx == idx) {
                let text_w = text.measure_width(&ren.text, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
                deferred_rename = Some(grid_inline_rename_rect(
                    cx, bw, lbl_y, rx, ry, usable_w, rh, text_w, scale,
                ));
            } else {
                let disp = display_entry_name(e, st.show_ext);
                let lines = wrap_icon_label(&disp, lbl_max_w, |s| {
                    text.measure_width(s, FONT_LOGICAL_PX, scale, FontRole::UiRegular)
                });
                let line_h = sp(16, scale);
                for (li, line) in lines.iter().take(2).enumerate() {
                    let lw = text.measure_width(line, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
                    let lx = cx + (bw - lw) / 2;
                    let ly = lbl_y + (li as i32) * line_h;
                    draw_vcentered(surf, text, line, lx, ly, line_h, cx + bw - sp(2, scale), scale, txt_col);
                }
            }
        }
        out.hits.push(HitRect { id: rid, x: cx, y: cy, w: cell_w, h: cell_h });
        out.item_rects.push((idx, cx, cy, bw, bh));
    }

    // Draw active inline rename box LAST so adjacent cells never paint over it
    if let (Some(ren), Some(rrect)) = (st.inline_rename, deferred_rename) {
        draw_inline_rename_box(surf, text, pal, scale, ren, rrect, out);
    }

    if need_sb && out.max_scroll > 0 {
        let sbx = rx + rw - sb_w;
        if let Some(sb) = VScrollbar::from_counts(
            sbx,
            ry,
            sb_w,
            rh,
            vis_rows,
            total_rows,
            tab.scroll,
            sp(24, scale),
            (14.0 * scale).round() as i32,
        ) {
            surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
            let hcol = if st.hover_id == Some("scroll:thumb")
                || st.hover_id == Some("pane2:scroll:thumb")
                || st.dragging_content_scroll
            {
                pal.scroll_handle_hover
            } else {
                pal.scroll_handle
            };
            surf.fill_rect(sb.track_x + thick1, sb.thumb_y, (sb.track_w - thick1 * 2).max(2), sb.thumb_h, hcol);
            out.content_sb = Some(sb);
            out.content_sb_rect = (sb.hit_x, sb.track_y, sb.hit_w, sb.track_h);
            out.hits.push(HitRect {
                id: "scroll:thumb".into(),
                x: sb.hit_x,
                y: sb.track_y,
                w: sb.hit_w,
                h: sb.track_h,
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_tiles_view(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut ExplorerIcons,
    pal: &ExplorerPalette,
    scale: f32,
    st: &RenderState<'_>,
    tab: &ExplorerTab,
    rect: (i32, i32, i32, i32),
    out: &mut LayoutOutput,
) {
    let (rx, ry, rw, rh) = rect;
    surf.fill_rect(rx, ry, rw, rh, pal.bg);

    let thick1 = sp(1, scale).max(1);
    let icon_px = sp(48, scale) as u32;
    let tile_w = sp(252, scale);
    let tile_h = sp(64, scale);
    let pad = sp(10, scale);
    let vis_rows = ((rh - pad) / tile_h).max(1);
    let cols_probe = ((rw - pad * 2) / tile_w).max(1);
    let total_rows_probe = ((tab.filtered.len() as i32) + cols_probe - 1) / cols_probe;
    let need_sb = total_rows_probe > vis_rows;
    let sb_w = if need_sb { sp(10, scale) } else { 0 };
    let usable_w = (rw - sb_w).max(sp(80, scale));
    let cols = ((usable_w - pad * 2) / tile_w).max(1);
    out.visible_cols = cols;
    out.visible_rows = vis_rows;
    let total_rows = ((tab.filtered.len() as i32) + cols - 1) / cols;
    out.max_scroll = (total_rows - vis_rows).max(0);

    if tab.filtered.is_empty() {
        let msg = tab.empty_message(st.search_loading);
        let mw = text.measure_width(msg, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
        draw_vcentered(surf, text, msg, rx + (rw - mw) / 2, ry + sp(26, scale), sp(24, scale), rx + rw, scale, pal.empty_text);
        return;
    }

    let start_row = tab.scroll.clamp(0, out.max_scroll);
    let start_idx = (start_row * cols) as usize;
    for (pos, &idx) in tab.filtered.iter().skip(start_idx).enumerate() {
        let col = pos as i32 % cols;
        let row = pos as i32 / cols;
        let cx = rx + pad + col * tile_w;
        let cy = ry + pad + row * tile_h;
        if cy + tile_h > ry + rh + sp(12, scale) {
            break;
        }
        let e = &tab.entries[idx];
        let rid = format!("row:{idx}");
        let is_sel = tab.selected.contains(&idx);
        let is_hov = st.hover_id == Some(rid.as_str());
        let bw = tile_w - sp(6, scale);
        let bh = tile_h - sp(6, scale);
        if is_sel {
            surf.fill_rect(cx, cy, bw, bh, if is_hov { pal.cell_sel_hover } else { pal.selfocus });
        } else if is_hov {
            surf.fill_rect(cx, cy, bw, bh, pal.hover);
        }

        let pix = if e.is_dir && e.icon_name == "folder" && st.folder_previews {
            icons
                .load_folder_preview(&e.path, e.mtime, icon_px)
                .or_else(|| icons.load(&e.icon_name, icon_px))
        } else if e.is_image || e.is_video || e.name_lower.ends_with(".pdf") {
            icons.load_thumb(&e.path, icon_px).or_else(|| icons.load(&e.icon_name, icon_px))
        } else {
            icons.load(&e.icon_name, icon_px)
        };
        if let Some(p) = pix {
            let py = cy + (bh - p.h as i32) / 2;
            surf.blit_icon(cx + sp(6, scale), py, &p);
        }

        let tx = cx + sp(62, scale);
        let max_tw = (cx + bw - tx - sp(6, scale)).max(0);
        let disp = display_entry_name(e, st.show_ext);
        if let Some(ren) = st.inline_rename.filter(|r| r.idx == idx) {
            draw_inline_rename_box(
                surf,
                text,
                pal,
                scale,
                ren,
                (tx - sp(2, scale), cy + sp(4, scale), max_tw.max(sp(140, scale)), sp(22, scale)),
                out,
            );
        } else {
            let lbl = text.elide_right(&disp, max_tw, FONT_LOGICAL_PX, scale, FontRole::UiRegular);
            draw_vcentered(surf, text, &lbl, tx, cy + sp(6, scale), sp(18, scale), cx + bw - sp(4, scale), scale, pal.text);
        }
        let kind_e = text.elide_right(&e.kind_label, max_tw, 11.0, scale, FontRole::UiRegular);
        let (asc, desc, _) = text.line_metrics(11.0, scale, FontRole::UiRegular);
        surf.draw_text(text, tx, cy + sp(24, scale) + (sp(16, scale) + asc - desc) / 2, cx + bw - sp(4, scale), &kind_e, 11.0, scale, FontRole::UiRegular, pal.dim);
        if !e.is_dir {
            let sz_s = fs_ops::fmt_size(e.size);
            surf.draw_text(text, tx, cy + sp(40, scale) + (sp(16, scale) + asc - desc) / 2, cx + bw - sp(4, scale), &sz_s, 11.0, scale, FontRole::UiRegular, pal.dim);
        }
        // Use full tile pitch (tile_w x tile_h) to eliminate dead 6px hit-test gaps between tiles!
        out.hits.push(HitRect { id: rid, x: cx, y: cy, w: tile_w, h: tile_h });
        out.item_rects.push((idx, cx, cy, bw, bh));
    }

    if need_sb && out.max_scroll > 0 {
        let sbx = rx + rw - sb_w;
        if let Some(sb) = VScrollbar::from_counts(
            sbx,
            ry,
            sb_w,
            rh,
            vis_rows,
            total_rows,
            tab.scroll,
            sp(24, scale),
            (14.0 * scale).round() as i32,
        ) {
            surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
            let hcol = if st.hover_id == Some("scroll:thumb")
                || st.hover_id == Some("pane2:scroll:thumb")
                || st.dragging_content_scroll
            {
                pal.scroll_handle_hover
            } else {
                pal.scroll_handle
            };
            surf.fill_rect(sb.track_x + thick1, sb.thumb_y, (sb.track_w - thick1 * 2).max(2), sb.thumb_h, hcol);
            out.content_sb = Some(sb);
            out.content_sb_rect = (sb.hit_x, sb.track_y, sb.hit_w, sb.track_h);
            out.hits.push(HitRect {
                id: "scroll:thumb".into(),
                x: sb.hit_x,
                y: sb.track_y,
                w: sb.hit_w,
                h: sb.track_h,
            });
        }
    }
}

fn draw_refresh_glyph(surf: &mut ShmSurface, cx: i32, cy: i32, r: i32, thick: i32, c: Rgb) {
    // 290-degree clockwise circular arrow matching widgets.py AddressBar refresh glyph
    let steps = 36;
    let start_ang = -0.35_f64;
    let sweep = 4.95_f64;
    for i in 0..=steps {
        let a = start_ang + (i as f64 / steps as f64) * sweep;
        let x = cx + (a.cos() * r as f64).round() as i32;
        let y = cy + (a.sin() * r as f64).round() as i32;
        surf.fill_rect(x - thick / 2, y - thick / 2, thick, thick, c);
    }
    // Crisp arrowhead at top-right of the circle
    let ax = cx + (r as f64 * 0.85).round() as i32;
    let ay = cy - (r as f64 * 0.45).round() as i32;
    draw_line_simple(surf, ax, ay, ax - thick * 2, ay, thick, c);
    draw_line_simple(surf, ax, ay, ax, ay - thick * 2, thick, c);
}

fn draw_search_glyph(surf: &mut ShmSurface, cx: i32, cy: i32, r: i32, thick: i32, c: Rgb) {
    // Lens top-left, handle extending bottom-right matching py_dark.png
    let ocx = cx - thick;
    let ocy = cy - thick;
    for i in 0..28 {
        let a = (i as f64 / 28.0) * std::f64::consts::TAU;
        let x = ocx + (a.cos() * r as f64).round() as i32;
        let y = ocy + (a.sin() * r as f64).round() as i32;
        surf.fill_rect(x - thick / 2, y - thick / 2, thick, thick, c);
    }
    let hx0 = ocx + ((r as f64) * 0.72).round() as i32;
    let hy0 = ocy + ((r as f64) * 0.72).round() as i32;
    let hx1 = hx0 + (r as f64 * 0.75).round() as i32;
    let hy1 = hy0 + (r as f64 * 0.75).round() as i32;
    draw_line_simple(surf, hx0, hy0, hx1, hy1, thick, c);
}
