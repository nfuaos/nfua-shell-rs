//! Flagship HiDPI UI renderer & hit-testing for NFUA Studio.
//!
//! Architecture:
//! - Compact Menu bar (`File`, `Edit`, `View`, `Help`)
//! - Optional read-only / problems notice banner
//! - Flagship Studio Header: sharp 90° 3×3 NFUA emblem + `Studio` title,
//!   modern segmented pill tab switcher (`Themes & Presets`, `Desktop & Bar`, `Icons`),
//!   and quick `Roll back` + `Save current look` action pills
//! - Page 1 (`Themes & Presets`): Visual 3-column Theme Gallery with rich miniature
//!   desktop mockups + Active badge + 1-click Apply, Quick Icon Look Studio with live
//!   mini visual icon previews, and elevated right-hand Saved Looks & Inspector drawer
//!   with visual summary chips and expandable Details & Diff table
//! - Page 2 (`Desktop & Bar`): Modernized live desktop editor with overlay pills,
//!   Live sync toggle switch, quick element selector bar, miniature desktop canvas,
//!   and elevated Property Inspector (toggle switches, segmented pills, HSL gradient sliders)
//! - Page 3 (`Icons`): Modern 3-pane icon studio with category pill nav + count badges,
//!   rounded search & segmented filter bar, elevated icon tiles, and dual-surface Detail pane
//! - Inline dismissible status toast banner

use crate::apply as applymod;
use crate::canvas::CanvasState;
use crate::catalog::{self, Catalog};
use crate::draw;
use crate::guide;
use crate::iconlook::{self, IconFamiliesData};
use crate::modern_palette::{self, MODERN_COLOR_SLOTS};
use crate::presets;
use crate::scene::{self, PropKind, Scene};
use crate::theme::{draw_txt, draw_txt_clipped, hex, hex_to_hsl, Palette, Rgb};
use crate::userlayer::ChoiceEntry;
use nfua_common_rs::icon_loader::{IconLoader, IconPixmap};
use nfua_common_rs::modern_ui::{self, ModernPaletteId};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self as shell_theme, ThemeTarget, UiStyle};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;

pub const DEFAULT_W_LOG: u32 = 1280;
pub const DEFAULT_H_LOG: u32 = 800;
pub const MIN_W_LOG: u32 = 820;
pub const MIN_H_LOG: u32 = 540;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageId {
    Presets,
    Desktop,
    Icons,
}

impl PageId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Presets => "presets",
            Self::Desktop => "desktop",
            Self::Icons => "icons",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s {
            "presets" => Some(Self::Presets),
            "desktop" => Some(Self::Desktop),
            "icons" => Some(Self::Icons),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct VisualThemeCard {
    pub preset_name: Option<&'static str>,
    pub title: &'static str,
    pub desc: &'static str,
    pub bg: &'static str,
    pub bg2: &'static str,
    pub win: &'static str,
    pub bar: &'static str,
    pub accent: &'static str,
    pub fg: &'static str,
    pub center: bool,
    pub parts_json: Option<&'static str>,
}

pub const VISUAL_THEMES: &[VisualThemeCard] = &[
    VisualThemeCard {
        preset_name: Some("NFUA default"),
        title: "NFUA Default",
        desc: "Clean dark shell with sharp blue accents",
        bg: "#121b2d",
        bg2: "#1d3254",
        win: "#20242c",
        bar: "#101217",
        accent: "#0078d7",
        fg: "#cfd6e4",
        center: false,
        parts_json: None,
    },
    VisualThemeCard {
        preset_name: None,
        title: "Classic Dark",
        desc: "Crisp charcoal surfaces and classic left taskbar",
        bg: "#14171f",
        bg2: "#222938",
        win: "#202227",
        bar: "#101216",
        accent: "#0078d7",
        fg: "#d0d5df",
        center: false,
        parts_json: Some(
            r#"{"mode":{"apps":"dark","shell":"dark"},"taskbar":{"style":"classic","alignment":"left","accent":false}}"#,
        ),
    },
    VisualThemeCard {
        preset_name: None,
        title: "Classic Light",
        desc: "Bright airy workspace with cool light chrome",
        bg: "#c9daf0",
        bg2: "#e8effa",
        win: "#ffffff",
        bar: "#e7ebf2",
        accent: "#0067c0",
        fg: "#2a3240",
        center: false,
        parts_json: Some(
            r#"{"mode":{"apps":"light","shell":"light"},"taskbar":{"style":"classic","alignment":"left","accent":false}}"#,
        ),
    },
    VisualThemeCard {
        preset_name: None,
        title: "Modern Centered",
        desc: "Sleek dark desktop with centered taskbar dock",
        bg: "#111b2e",
        bg2: "#1f3557",
        win: "#222733",
        bar: "#121620",
        accent: "#4cc2ff",
        fg: "#dce4f2",
        center: true,
        parts_json: Some(
            r#"{"mode":{"apps":"dark","shell":"dark"},"taskbar":{"style":"modern","alignment":"center","accent":false}}"#,
        ),
    },
    VisualThemeCard {
        preset_name: None,
        title: "Accent Bar",
        desc: "Bold accent-tinted taskbar and active window edges",
        bg: "#151a2e",
        bg2: "#193961",
        win: "#212532",
        bar: "#005a9e",
        accent: "#0078d7",
        fg: "#ffffff",
        center: false,
        parts_json: Some(
            r#"{"mode":{"apps":"dark","shell":"dark"},"taskbar":{"accent":true},"frames":{"accent_border":true}}"#,
        ),
    },
    VisualThemeCard {
        preset_name: None,
        title: "High Contrast",
        desc: "Pure black canvas with vivid gold focus accents",
        bg: "#000000",
        bg2: "#121212",
        win: "#0a0a0a",
        bar: "#000000",
        accent: "#ffd400",
        fg: "#ffffff",
        center: false,
        parts_json: Some(
            r##"{"mode":{"apps":"dark","shell":"dark"},"frames":{"border_color":"#ffffff","accent_color":"#ffd400","accent_border":true}}"##,
        ),
    },
];

#[derive(Debug, Clone, Copy, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }
    pub fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
    pub fn intersect(self, other: Rect) -> Option<Rect> {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = (self.x + self.w).min(other.x + other.w);
        let y1 = (self.y + self.h).min(other.y + other.h);
        if x1 > x0 && y1 > y0 {
            Some(Rect::new(x0, y0, x1 - x0, y1 - y0))
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HitTarget {
    Menu(usize),
    Tab(PageId),
    DismissToast,
    // Modern Design Palette & Per-Slot Color Customizer
    ShellStyleToggle(UiStyle),
    ModernPaletteCard(ModernPaletteId),
    ModernColorSlot(String),
    ModernColorResetAll,
    ModernSlotHex(String),
    ModernSlotSlider(String, char),
    ModernSlotReset(String),
    ModernSlotClose,
    // Presets page
    ThemeCard(usize),
    ThemeCardApply(usize),
    PresetRow(usize),
    PresetNew,
    PresetImport,
    LookCombo(String),
    LookApply,
    LookSave,
    PresetApply,
    PresetCompare,
    PresetEdit,
    PresetDuplicate,
    PresetRename,
    PresetExport,
    PresetDelete,
    PresetRollback,
    PresetPartToggle(String),
    ToggleDetails,
    // Desktop / Live page
    LiveCheckStart,
    LiveCheckNotes,
    LiveCheckAlttab,
    LiveCheckSync,
    LiveSelectElement(String),
    LiveCanvas,
    LiveUndo,
    LiveRedo,
    LiveApply,
    LiveRollback,
    LiveSavePreset,
    LiveReload,
    PropChoice(String, String),
    PropChoiceValue(String, String, String),
    PropBool(String, String),
    PropSpinDec(String, String),
    PropSpinInc(String, String),
    PropOwnColour(String, String),
    PropHexField(String, String),
    PropEyedropper(String, String),
    PropSlider(String, String, char), // 'h', 's', 'l'
    PropFontField(String, String),
    PropBrowse(String, String),
    // Icons page
    AreaRow(Option<String>, Option<String>),
    AreaExpand(String),
    IconSearch,
    IconSearchClear,
    IconFilterCombo,
    IconFilterSet(String),
    IconTile(String),
    IconChange,
    IconPickFolder,
    IconReset,
    IconRestart(String),
}

#[derive(Debug, Clone)]
pub struct HitBox {
    pub rect: Rect,
    pub target: HitTarget,
    pub enabled: bool,
}

#[derive(Debug, Clone)]
pub struct PresetEntry {
    pub path: Option<PathBuf>,
    pub data: Value,
    pub builtin: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActiveField {
    None,
    IconSearch,
    ModernSlotHex(String),
    PropHex(String, String),
    PropFont(String, String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
enum PillStyle {
    Primary,
    Secondary,
    OutlineAccent,
    Danger,
    Ghost,
}

struct SummaryChip {
    label: String,
    swatch: Option<Rgb>,
}

pub struct StudioView {
    pub dev: bool,
    pub page: PageId,
    pub theme_setting: String,
    pub gate_text: Option<String>,
    pub catalog: Catalog,
    pub choices: BTreeMap<String, ChoiceEntry>,
    pub shell_table: HashMap<String, applymod::ShellAppEntry>,

    // Live shell theme snapshot (for Active badge on Theme Gallery & Modern Palette picker)
    pub live_apps_mode: String,
    pub live_shell_mode: String,
    pub live_accent: String,
    pub live_ui_style: UiStyle,
    pub live_modern_palette: ModernPaletteId,
    pub live_custom_colors: Map<String, Value>,
    pub selected_color_slot: Option<String>,
    pub modern_slider_drag: Option<(String, char, Rect, String)>,
    pub active_theme_card: Option<usize>,

    // Presets page state
    pub presets: Vec<PresetEntry>,
    pub selected_preset: usize,
    pub selected_theme_card: Option<usize>,
    pub presets_busy: bool,
    pub presets_status: String,
    pub compare_now: Option<Map<String, Value>>,
    pub show_preset_details: bool,
    pub expanded_preset_parts: BTreeSet<String>,
    pub presets_main_scroll: i32,
    pub preset_list_scroll: i32,
    pub preset_tree_scroll: i32,
    pub icon_families: IconFamiliesData,
    pub look_now: BTreeMap<String, Option<String>>,
    pub look_selected: BTreeMap<String, Option<String>>,

    // Desktop / Live page state
    pub scene: Scene,
    pub live_loaded: bool,
    pub live_loading: bool,
    pub live_syncing: bool,
    pub live_sync_on: bool,
    pub live_status: String,
    pub canvas: CanvasState,
    pub inspector_scroll: i32,
    pub eyedrop_target: Option<(String, String)>,
    pub slider_drag: Option<(String, String, char, Rect)>,

    // Icons page state
    pub filter: String,
    pub search_text: String,
    pub selected_area: Option<String>,
    pub selected_app: Option<String>,
    pub expanded_areas: BTreeSet<String>,
    pub selected_slot: Option<String>,
    pub tree_scroll: i32,
    pub grid_scroll: i32,
    pub detail_scroll: i32,
    pub tiles_painted: u64,

    // Shared UI interaction
    pub hover: Option<HitTarget>,
    pub active_field: ActiveField,
    pub field_buf: String,
    pub status_msg: String,
    pub menubar_rects: Vec<(i32, i32, i32, i32)>,
    pub hits: Vec<HitBox>,
    pub scroll_regions: Vec<(Rect, &'static str)>,
    /// Largest scroll offset per scroll region, measured during the last render.
    pub scroll_max: Vec<(&'static str, i32)>,
}

impl StudioView {
    pub fn new(dev: bool, theme_setting: String, filter: String, gate_text: Option<String>) -> Self {
        let catalog = Catalog::load(None, true);
        let choices = crate::userlayer::user_choices();
        let shell_table = applymod::shell_apps();
        let icon_families = iconlook::load();
        let snap = shell_theme::current_theme();
        let mut expanded_preset_parts = BTreeSet::new();
        for p in [
            "mode", "accent", "fonts", "iconlook", "taskbar", "startmenu", "frames", "alttab",
            "notes", "desktop", "wallpaper",
        ] {
            expanded_preset_parts.insert(p.to_string());
        }
        let mut v = Self {
            dev,
            page: if dev { PageId::Icons } else { PageId::Presets },
            theme_setting,
            gate_text,
            catalog,
            choices,
            shell_table,
            live_apps_mode: snap.mode(ThemeTarget::Apps).as_str().to_string(),
            live_shell_mode: snap.mode(ThemeTarget::Shell).as_str().to_string(),
            live_accent: snap.accent.clone(),
            live_ui_style: shell_theme::ui_style(),
            live_modern_palette: modern_ui::current_palette_id(),
            live_custom_colors: modern_ui::current_custom_colors(),
            selected_color_slot: None,
            modern_slider_drag: None,
            active_theme_card: None,
            presets: Vec::new(),
            selected_preset: 0,
            selected_theme_card: Some(0),
            presets_busy: false,
            presets_status: String::new(),
            compare_now: None,
            show_preset_details: false,
            expanded_preset_parts,
            presets_main_scroll: 0,
            preset_list_scroll: 0,
            preset_tree_scroll: 0,
            icon_families,
            look_now: BTreeMap::new(),
            look_selected: BTreeMap::new(),
            scene: Scene::blank(),
            live_loaded: false,
            live_loading: false,
            live_syncing: false,
            live_sync_on: false,
            live_status: String::new(),
            canvas: CanvasState::default(),
            inspector_scroll: 0,
            eyedrop_target: None,
            slider_drag: None,
            filter,
            search_text: String::new(),
            selected_area: None,
            selected_app: None,
            expanded_areas: BTreeSet::new(),
            selected_slot: None,
            tree_scroll: 0,
            grid_scroll: 0,
            detail_scroll: 0,
            tiles_painted: 0,
            hover: None,
            active_field: ActiveField::None,
            field_buf: String::new(),
            status_msg: String::new(),
            menubar_rects: Vec::new(),
            hits: Vec::new(),
            scroll_regions: Vec::new(),
            scroll_max: Vec::new(),
        };
        v.refresh_live_theme_state();
        v.reload_presets(None);
        v.init_icon_looks_sync();
        if let Some(first) = v.visible_slots().first() {
            v.selected_slot = Some(first.id.clone());
        }
        v
    }

    pub fn refresh_live_theme_state(&mut self) {
        let snap = shell_theme::current_theme();
        self.live_apps_mode = snap.mode(ThemeTarget::Apps).as_str().to_string();
        self.live_shell_mode = snap.mode(ThemeTarget::Shell).as_str().to_string();
        self.live_accent = snap.accent.clone();
        self.live_ui_style = shell_theme::ui_style();
        self.live_modern_palette = modern_ui::current_palette_id();
        self.live_custom_colors = modern_ui::current_custom_colors();
    }

    /// Active `#rrggbb` hex value for a Modern Design color slot (honouring live drag preview).
    pub fn effective_modern_slot_hex(&self, slot_key: &str) -> String {
        if let Some((ref k, _, _, ref h)) = self.modern_slider_drag {
            if k == slot_key {
                return h.clone();
            }
        }
        modern_palette::slot_hex(
            self.live_modern_palette,
            &self.live_accent,
            &self.live_custom_colors,
            slot_key,
        )
    }

    /// Which visual theme card best represents the currently applied look.
    pub fn detected_active_card(&self) -> Option<usize> {
        if let Some(idx) = self.active_theme_card {
            if idx < VISUAL_THEMES.len() {
                return Some(idx);
            }
        }
        if self.live_apps_mode == "light" && self.live_shell_mode == "light" {
            return Some(2); // Classic Light
        }
        if self.live_accent.eq_ignore_ascii_case("#ffd400") {
            return Some(5); // High Contrast
        }
        if self.live_apps_mode == "dark" && self.live_shell_mode == "dark" {
            return Some(0); // NFUA Default
        }
        None
    }

    /// Returns `(title, subtitle, badge, data, is_own_saved_preset)` for the currently inspected look.
    pub fn inspected_look(&self) -> Option<(String, String, &'static str, Value, bool)> {
        if let Some(idx) = self.selected_theme_card {
            if let Some(card) = VISUAL_THEMES.get(idx) {
                if card.preset_name.is_none() {
                    return Some((
                        card.title.to_string(),
                        card.desc.to_string(),
                        "Curated",
                        theme_card_preset(card),
                        false,
                    ));
                }
            }
        }
        let cur = self.current_preset()?;
        let name = cur
            .data
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("Preset")
            .to_string();
        let mut sub_bits = Vec::new();
        if cur.builtin {
            if name == presets::DEFAULT_NAME {
                sub_bits.push("Signature dark shell, blue accent, and default icons.".to_string());
            } else {
                sub_bits.push("Built-in curated icon look.".to_string());
            }
        } else {
            if let Some(a) = cur
                .data
                .get("author")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                sub_bits.push(format!("By {a}"));
            }
            if let Some(m) = cur
                .data
                .get("made")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                sub_bits.push(format!("Saved {m}"));
            }
            if sub_bits.is_empty() {
                sub_bits.push("Saved user appearance preset.".to_string());
            }
        }
        let badge = if cur.builtin { "Built-in" } else { "Saved" };
        Some((name, sub_bits.join(" · "), badge, cur.data.clone(), !cur.builtin))
    }

    pub fn reload_presets(&mut self, select_name: Option<&str>) {
        let keep = select_name.map(String::from).or_else(|| {
            self.presets
                .get(self.selected_preset)
                .and_then(|p| p.data.get("name").and_then(Value::as_str).map(String::from))
        });
        let mut list = Vec::new();
        list.push(PresetEntry {
            path: None,
            data: presets::builtin_default(),
            builtin: true,
        });
        for b in presets::builtin_looks() {
            list.push(PresetEntry {
                path: None,
                data: b,
                builtin: true,
            });
        }
        for (path, data) in presets::user_presets() {
            list.push(PresetEntry {
                path: Some(path),
                data,
                builtin: false,
            });
        }
        let mut pick = 0;
        if let Some(k) = &keep {
            if let Some(idx) = list
                .iter()
                .position(|p| p.data.get("name").and_then(Value::as_str) == Some(k.as_str()))
            {
                pick = idx;
            }
        }
        self.presets = list;
        self.selected_preset = pick.min(self.presets.len().saturating_sub(1));
        self.compare_now = None;
    }

    pub fn init_icon_looks_sync(&mut self) {
        self.icon_families = iconlook::load();
        self.look_selected.clear();
        for fam in &self.icon_families.families {
            let def = fam.variants.first().map(|v| v.id.clone());
            self.look_selected.insert(fam.id.clone(), def);
        }
    }

    pub fn apply_look_read(&mut self, map: Map<String, Value>) {
        self.look_now.clear();
        for (fid, val) in map {
            let opt = val.as_str().map(String::from);
            self.look_now.insert(fid.clone(), opt.clone());
            self.look_selected.insert(fid, opt);
        }
    }

    pub fn visible_slots(&self) -> Vec<&catalog::Slot> {
        let mut slots = self.catalog.select(
            &self.search_text,
            &self.filter,
            self.selected_area.as_deref(),
            self.selected_app.as_deref(),
            &self.choices,
        );
        if !self.dev {
            slots.retain(|s| {
                (s.area != "shared" && s.area != "other") || self.choices.contains_key(&s.id)
            });
        }
        slots
    }

    pub fn all_visible_for_tree(&self) -> Vec<&catalog::Slot> {
        if self.dev {
            self.catalog.slots.iter().collect()
        } else {
            self.catalog
                .slots
                .iter()
                .filter(|s| {
                    (s.area != "shared" && s.area != "other") || self.choices.contains_key(&s.id)
                })
                .collect()
        }
    }

    pub fn current_preset(&self) -> Option<&PresetEntry> {
        self.presets.get(self.selected_preset)
    }

    pub fn select_slot(&mut self, sid: &str) -> bool {
        if self.catalog.get(sid).is_none() {
            return false;
        }
        if !self.visible_slots().iter().any(|s| s.id == sid) {
            self.search_text.clear();
            self.filter = "all".into();
            self.selected_area = None;
            self.selected_app = None;
        }
        self.selected_slot = Some(sid.to_string());
        true
    }

    pub fn banner_text(&self) -> String {
        let mut parts = Vec::new();
        if let Some(g) = &self.gate_text {
            parts.push(g.clone());
        }
        if self.dev {
            let mut bad = crate::userlayer::user_problems();
            bad.extend(self.catalog.problems.clone());
            if !bad.is_empty() {
                let head: Vec<String> = bad.iter().take(4).cloned().collect();
                let ell = if bad.len() > 4 { " ..." } else { "" };
                parts.push(format!("Problems: {}{ell}", head.join("; ")));
            }
        }
        parts.join("  ")
    }

    fn active_toast_text(&self) -> &str {
        match self.page {
            PageId::Presets => {
                if !self.presets_status.is_empty() {
                    &self.presets_status
                } else {
                    &self.status_msg
                }
            }
            PageId::Desktop => {
                if !self.live_status.is_empty() {
                    &self.live_status
                } else {
                    &self.status_msg
                }
            }
            PageId::Icons => &self.status_msg,
        }
    }

    pub fn hit_test(&self, x: i32, y: i32) -> Option<&HitBox> {
        self.hits.iter().rev().find(|hb| hb.rect.contains(x, y))
    }

    pub fn scroll_target_at(&self, x: i32, y: i32) -> Option<&'static str> {
        self.scroll_regions
            .iter()
            .rev()
            .find(|(r, _)| r.contains(x, y))
            .map(|(_, name)| *name)
    }

    /// Record how far a scroll region can scroll: `content_end` is the on-screen y just past
    /// its content as drawn with offset `scroll` (the end padding already added).
    fn note_scroll_extent(&mut self, name: &'static str, view: Rect, content_end: i32, scroll: i32) {
        let max = (content_end + scroll - (view.y + view.h)).max(0);
        match self.scroll_max.iter_mut().find(|(n, _)| *n == name) {
            Some(slot) => slot.1 = slot.1.max(max),
            None => self.scroll_max.push((name, max)),
        }
    }

    /// `value` limited to `0..=max` of region `name` (only the lower bound before the first render).
    pub fn clamp_scroll(&self, name: &str, value: i32) -> i32 {
        match self.scroll_max.iter().find(|(n, _)| *n == name) {
            Some(&(_, max)) => value.clamp(0, max),
            None => value.max(0),
        }
    }

    fn scroll_field(&mut self, name: &str) -> Option<&mut i32> {
        Some(match name {
            "presets_main" => &mut self.presets_main_scroll,
            "preset_list" => &mut self.preset_list_scroll,
            "preset_tree" => &mut self.preset_tree_scroll,
            "inspector" => &mut self.inspector_scroll,
            "area_tree" => &mut self.tree_scroll,
            "icon_grid" => &mut self.grid_scroll,
            "icon_detail" => &mut self.detail_scroll,
            _ => return None,
        })
    }

    /// Scroll region `name` by `delta` pixels, never past its content. True when it moved.
    pub fn scroll_by(&mut self, name: &str, delta: i32) -> bool {
        let Some(cur) = self.scroll_field(name).map(|v| *v) else {
            return false;
        };
        let next = self.clamp_scroll(name, cur + delta);
        if let Some(v) = self.scroll_field(name) {
            *v = next;
        }
        next != cur
    }

    /// Pull every scroll offset back inside its content after a render (the window grew, a
    /// list got shorter...). True when one changed and the frame should be drawn again.
    pub fn settle_scrolls(&mut self) -> bool {
        let names: Vec<&'static str> = self.scroll_max.iter().map(|(n, _)| *n).collect();
        let mut changed = false;
        for n in names {
            let cur = self.scroll_field(n).map(|v| *v);
            if let Some(cur) = cur {
                let ok = self.clamp_scroll(n, cur);
                if ok != cur {
                    if let Some(v) = self.scroll_field(n) {
                        *v = ok;
                    }
                    changed = true;
                }
            }
        }
        changed
    }

    fn push_hit_clipped(&mut self, rect: Rect, clip: Rect, target: HitTarget, enabled: bool) {
        if let Some(inter) = rect.intersect(clip) {
            self.hits.push(HitBox {
                rect: inter,
                target,
                enabled,
            });
        }
    }

    pub fn render(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons: &mut IconLoader,
        pal: &Palette,
        scale: f32,
    ) {
        let w = surf.width() as i32;
        let h = surf.height() as i32;
        let sc = |v: i32| -> i32 { (v as f32 * scale).round() as i32 };
        let b1 = (1.0 * scale).round().max(1.0) as i32;

        self.hits.clear();
        self.menubar_rects.clear();
        self.scroll_regions.clear();
        self.scroll_max.clear();
        surf.clear(pal.window);

        let mb_h = sc(22);
        let btext = self.banner_text();
        let banner_h = if btext.is_empty() { 0 } else { sc(26) };
        let header_h = sc(50);
        let top_h = mb_h + banner_h + header_h;

        let toast_str = self.active_toast_text().to_string();
        let toast_h = if toast_str.is_empty() { 0 } else { sc(36) };

        let body = Rect::new(0, top_h, w, (h - top_h - toast_h).max(1));

        // Render page body FIRST so scrollable content can never bleed over the top header or bottom toast!
        match self.page {
            PageId::Presets => self.render_presets_page(surf, text, icons, pal, scale, body),
            PageId::Desktop => self.render_live_page(surf, text, pal, scale, body),
            PageId::Icons => self.render_icons_page(surf, text, icons, pal, scale, body),
        }

        // --- TOP CHROME (Menu bar + Optional banner + Flagship Studio Header) ---
        let mut y = 0;

        // 1. Compact Menu bar (File | Edit | View | Help)
        surf.fill_rect(0, y, w, mb_h, pal.header);
        let menus = ["File", "Edit", "View", "Help"];
        let mut mx = sc(8);
        let menu_px = 11.5_f32;
        let (_, _, mlh) = text.line_metrics(menu_px, scale, FontRole::UiRegular);
        for (i, label) in menus.iter().enumerate() {
            let tw = text.measure_width(label, menu_px, scale, FontRole::UiRegular);
            let mw = tw + sc(16);
            let mr = Rect::new(mx, y, mw, mb_h);
            let hovered = self.hover.as_ref() == Some(&HitTarget::Menu(i));
            if hovered {
                draw::fill_rounded_rect(
                    surf,
                    mr.x + sc(1),
                    mr.y + sc(2),
                    mr.w - sc(2),
                    mr.h - sc(4),
                    sc(4),
                    pal.hover,
                );
            }
            draw_txt(
                surf,
                text,
                mr.x + sc(8),
                mr.y + (mr.h - mlh) / 2,
                label,
                menu_px,
                scale,
                FontRole::UiRegular,
                if hovered { pal.text } else { pal.text_dim },
            );
            self.menubar_rects.push((mr.x, mr.y, mr.w, mr.h));
            self.hits.push(HitBox {
                rect: mr,
                target: HitTarget::Menu(i),
                enabled: true,
            });
            mx += mw;
        }
        surf.fill_rect(0, y + mb_h - b1, w, b1, pal.line);
        y += mb_h;

        // 2. Optional read-only / problems banner
        if banner_h > 0 {
            surf.fill_rect(0, y, w, banner_h, pal.banner);
            let (_, _, blh) = text.line_metrics(11.0, scale, FontRole::UiRegular);
            let elided = text.elide_right(&btext, w - sc(24), 11.0, scale, FontRole::UiRegular);
            draw_txt(
                surf,
                text,
                sc(12),
                y + (banner_h - blh) / 2,
                &elided,
                11.0,
                scale,
                FontRole::UiRegular,
                pal.banner_text,
            );
            surf.fill_rect(0, y + banner_h - b1, w, b1, pal.line);
            y += banner_h;
        }

        // 3. Flagship Studio Header Bar
        surf.fill_rect(0, y, w, header_h, pal.header);
        surf.fill_rect(0, y + header_h - b1, w, b1, pal.border);

        // Brand emblem (NFUA 3×3 Logo Rule #1: strict 90° sharp corners!) + "Studio" title
        let logo_sz = sc(22);
        let logo_x = sc(14);
        let logo_y = y + (header_h - logo_sz) / 2;
        surf.draw_nfua_logo_3x3(logo_x, logo_y, logo_sz);

        let title_px = 14.5_f32;
        let (_, _, tlh) = text.line_metrics(title_px, scale, FontRole::UiBold);
        let title_x = logo_x + logo_sz + sc(10);
        draw_txt(
            surf,
            text,
            title_x,
            y + (header_h - tlh) / 2,
            "Studio",
            title_px,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        let title_w = text.measure_width("Studio", title_px, scale, FontRole::UiBold);
        let brand_right = title_x + title_w + sc(14);

        // Right-side global action pills: Roll back + Save current look
        let ro = self.gate_text.is_some() || self.presets_busy;
        let has_backup = !presets::backups().is_empty();
        let compact_hdr = w < sc(1040);
        let rb_label = if compact_hdr {
            "Roll back"
        } else {
            "Roll back last apply"
        };
        let save_label = if compact_hdr {
            "Save look"
        } else {
            "Save current look"
        };
        let hdr_pill_h = sc(30);
        let hdr_pill_y = y + (header_h - hdr_pill_h) / 2;
        let save_tw = text.measure_width(save_label, 11.5, scale, FontRole::UiBold);
        let save_w = save_tw + sc(34);
        let rb_tw = text.measure_width(rb_label, 11.5, scale, FontRole::UiRegular);
        let rb_w = rb_tw + sc(34);

        let save_x = w - sc(14) - save_w;
        let rb_x = save_x - sc(8) - rb_w;
        let right_actions_left = rb_x - sc(12);

        let rb_target = if self.page == PageId::Desktop {
            HitTarget::LiveRollback
        } else {
            HitTarget::PresetRollback
        };
        let save_target = if self.page == PageId::Desktop {
            HitTarget::LiveSavePreset
        } else {
            HitTarget::PresetNew
        };
        let rb_enabled = has_backup && !ro && !(self.page == PageId::Desktop && (self.live_syncing || self.live_loading));
        let save_enabled = !ro && !(self.page == PageId::Desktop && !self.live_loaded);

        self.draw_icon_pill_button(
            surf,
            text,
            pal,
            scale,
            Rect::new(rb_x, hdr_pill_y, rb_w, hdr_pill_h),
            rb_label,
            "undo",
            PillStyle::Secondary,
            rb_enabled,
            rb_target,
        );
        self.draw_icon_pill_button(
            surf,
            text,
            pal,
            scale,
            Rect::new(save_x, hdr_pill_y, save_w, hdr_pill_h),
            save_label,
            "plus",
            PillStyle::OutlineAccent,
            save_enabled,
            save_target,
        );

        // Centered (or gracefully positioned) Segmented Pill Tab Switcher
        let tabs: &[(PageId, &str)] = if self.dev {
            &[
                (PageId::Icons, "Icons"),
                (PageId::Presets, "Presets"),
                (PageId::Desktop, "Desktop"),
            ]
        } else {
            &[
                (PageId::Presets, "Themes & Presets"),
                (PageId::Desktop, "Desktop & Bar"),
                (PageId::Icons, "Icons"),
            ]
        };
        let tab_px = 11.5_f32;
        let (_, _, tab_lh) = text.line_metrics(tab_px, scale, FontRole::UiBold);
        let pad_x = if compact_hdr { sc(12) } else { sc(16) };
        let tab_ws: Vec<i32> = tabs
            .iter()
            .map(|(_, lbl)| text.measure_width(lbl, tab_px, scale, FontRole::UiBold) + pad_x * 2)
            .collect();
        let track_pad = sc(3);
        let seg_gap = sc(2);
        let total_tabs_w: i32 =
            tab_ws.iter().sum::<i32>() + seg_gap * (tabs.len() as i32 - 1) + track_pad * 2;
        let track_h = sc(34);
        let track_y = y + (header_h - track_h) / 2;
        let ideal_x = (w - total_tabs_w) / 2;
        let track_x = ideal_x
            .min(right_actions_left - total_tabs_w)
            .max(brand_right);

        draw::fill_pill(surf, track_x, track_y, total_tabs_w, track_h, pal.panel_elevated);
        draw::stroke_pill(surf, track_x, track_y, total_tabs_w, track_h, b1, pal.line);

        let mut tx = track_x + track_pad;
        for (&(pid, label), &tw_box) in tabs.iter().zip(tab_ws.iter()) {
            let active = self.page == pid;
            let tr = Rect::new(tx, track_y + track_pad, tw_box, track_h - track_pad * 2);
            let hovered = self.hover.as_ref() == Some(&HitTarget::Tab(pid));
            if active {
                draw::fill_pill(surf, tr.x, tr.y, tr.w, tr.h, pal.accent);
            } else if hovered {
                draw::fill_pill(surf, tr.x, tr.y, tr.w, tr.h, pal.hover);
            }
            let role = if active {
                FontRole::UiBold
            } else {
                FontRole::UiRegular
            };
            let fg = if active {
                pal.accent_ink
            } else if hovered {
                pal.text
            } else {
                pal.text_dim
            };
            let tw = text.measure_width(label, tab_px, scale, role);
            draw_txt(
                surf,
                text,
                tr.x + (tr.w - tw) / 2,
                tr.y + (tr.h - tab_lh) / 2,
                label,
                tab_px,
                scale,
                role,
                fg,
            );
            self.hits.push(HitBox {
                rect: tr,
                target: HitTarget::Tab(pid),
                enabled: true,
            });
            tx += tw_box + seg_gap;
        }

        // --- BOTTOM INLINE STATUS TOAST BANNER ---
        if toast_h > 0 {
            let ty = h - toast_h;
            surf.fill_rect(0, ty, w, toast_h, pal.window);
            let bar_r = Rect::new(sc(12), ty + sc(4), w - sc(24), toast_h - sc(8));
            draw::fill_rounded_rect(surf, bar_r.x, bar_r.y, bar_r.w, bar_r.h, sc(8), pal.toast_bg);
            draw::stroke_rounded_rect(surf, bar_r.x, bar_r.y, bar_r.w, bar_r.h, sc(8), b1, pal.border);
            // Vivid accent pill dot on left
            draw::fill_circle(
                surf,
                (bar_r.x + sc(14)) as f32,
                (bar_r.y + bar_r.h / 2) as f32,
                sc(4) as f32,
                pal.accent,
            );
            let close_w = sc(24);
            let msg_max = (bar_r.w - sc(38) - close_w).max(sc(40));
            let el = text.elide_right(&toast_str, msg_max, 11.5, scale, FontRole::UiRegular);
            let (_, _, slh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
            draw_txt(
                surf,
                text,
                bar_r.x + sc(26),
                bar_r.y + (bar_r.h - slh) / 2,
                &el,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            let clr = Rect::new(
                bar_r.x + bar_r.w - close_w - sc(4),
                bar_r.y + sc(3),
                close_w,
                bar_r.h - sc(6),
            );
            let hov_x = self.hover.as_ref() == Some(&HitTarget::DismissToast);
            if hov_x {
                draw::fill_pill(surf, clr.x, clr.y, clr.w, clr.h, pal.hover);
            }
            let xw = text.measure_width("×", 12.0, scale, FontRole::UiRegular);
            draw_txt(
                surf,
                text,
                clr.x + (clr.w - xw) / 2,
                clr.y + (clr.h - slh) / 2,
                "×",
                12.0,
                scale,
                FontRole::UiRegular,
                if hov_x { pal.text } else { pal.text_dim },
            );
            self.hits.push(HitBox {
                rect: clr,
                target: HitTarget::DismissToast,
                enabled: true,
            });
        }
    }

    // -----------------------------------------------------------------------
    // Page 1: Themes & Presets (Visual Theme Gallery + Icon Look Studio + Inspector)
    // -----------------------------------------------------------------------
    fn render_presets_page(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons: &mut IconLoader,
        pal: &Palette,
        scale: f32,
        area: Rect,
    ) {
        let sc = |v: i32| -> i32 { (v as f32 * scale).round() as i32 };
        let b1 = (1.0 * scale).round().max(1.0) as i32;
        let pad = sc(14);
        let gap = sc(14);
        let ro = self.gate_text.is_some() || self.presets_busy;

        // 2-column responsive layout: Main Showcase (64%) | Inspector Drawer (36%, clamped 310..440)
        let inner_w = (area.w - pad * 2).max(sc(400));
        let insp_w = ((inner_w * 36) / 100).clamp(sc(300), sc(436));
        let main_w = (inner_w - insp_w - gap).max(sc(340));
        let main_r = Rect::new(area.x + pad, area.y, main_w, area.h);
        let insp_r = Rect::new(main_r.x + main_r.w + gap, area.y + pad, insp_w, (area.h - pad * 2).max(sc(200)));

        self.scroll_regions.push((main_r, "presets_main"));

        // ===================================================================
        // LEFT / MAIN SHOWCASE COLUMN: Modern Design Palette + Theme Gallery + Icon Look
        // ===================================================================
        let mut cy = main_r.y + pad - self.presets_main_scroll;
        let (_, _, h_lh) = text.line_metrics(14.0, scale, FontRole::UiBold);
        let (_, _, sub_lh) = text.line_metrics(11.0, scale, FontRole::UiRegular);

        // Section 0: Modern Design Palette (C1-C6) + Shell Style Toggle + Per-Slot Color Customizer
        cy = self.render_modern_palette_section(surf, text, pal, scale, main_r, cy, ro);

        // Section 1 Header: Theme Gallery
        if cy + sc(26) > main_r.y && cy < main_r.y + main_r.h {
            draw_txt(
                surf,
                text,
                main_r.x,
                cy,
                "Theme Gallery",
                14.0,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            let gw = text.measure_width("Theme Gallery", 14.0, scale, FontRole::UiBold);
            let sub = "One-click looks · Automatic backup before apply";
            let sub_avail = (main_r.w - gw - sc(14)).max(0);
            if sub_avail > sc(120) {
                let sub_el = text.elide_right(sub, sub_avail, 11.0, scale, FontRole::UiRegular);
                draw_txt(
                    surf,
                    text,
                    main_r.x + gw + sc(12),
                    cy + (h_lh - sub_lh) / 2,
                    &sub_el,
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            }
        }
        cy += h_lh + sc(10);

        // Responsive Theme Gallery Grid (3 cols normally, 2 cols on narrow windows)
        let cols = if main_r.w < sc(560) { 2 } else { 3 };
        let cgap = sc(10);
        let card_w = (main_r.w - cgap * (cols - 1)) / cols;
        let card_h = sc(160);
        let active_card = self.detected_active_card();

        for (i, card) in VISUAL_THEMES.iter().enumerate() {
            let col = i as i32 % cols;
            let row = i as i32 / cols;
            let cr = Rect::new(
                main_r.x + col * (card_w + cgap),
                cy + row * (card_h + cgap),
                card_w,
                card_h,
            );
            if cr.y + cr.h > main_r.y && cr.y < main_r.y + main_r.h {
                let selected = self.selected_theme_card == Some(i);
                let is_active = active_card == Some(i);
                let card_hov = self.hover.as_ref() == Some(&HitTarget::ThemeCard(i))
                    || self.hover.as_ref() == Some(&HitTarget::ThemeCardApply(i));
                let card_bg = if card_hov && !selected {
                    pal.tile_hover
                } else {
                    pal.panel
                };
                let card_rad = sc(10);
                draw::fill_rounded_rect(surf, cr.x, cr.y, cr.w, cr.h, card_rad, card_bg);
                draw::stroke_rounded_rect(
                    surf,
                    cr.x,
                    cr.y,
                    cr.w,
                    cr.h,
                    card_rad,
                    if selected { (b1 * 2).max(2) } else { b1 },
                    if selected {
                        pal.accent
                    } else if card_hov {
                        pal.field_border
                    } else {
                        pal.border
                    },
                );

                // Rich miniature desktop mockup inside card
                let mpad = sc(8);
                let mock_r = Rect::new(cr.x + mpad, cr.y + mpad, cr.w - mpad * 2, sc(92));
                draw_theme_card_mockup(surf, mock_r, card, scale);

                // Active emerald green pill badge in top-right of mockup
                if is_active {
                    let badge_txt = "Active";
                    let btw = text.measure_width(badge_txt, 9.5, scale, FontRole::UiBold);
                    let (_, _, blh) = text.line_metrics(9.5, scale, FontRole::UiBold);
                    let bw = btw + sc(20);
                    let bh = sc(18);
                    let bx = mock_r.x + mock_r.w - bw - sc(6);
                    let by = mock_r.y + sc(6);
                    draw::fill_pill(surf, bx, by, bw, bh, pal.good_bg);
                    draw::stroke_pill(surf, bx, by, bw, bh, b1, pal.good);
                    draw::fill_circle(
                        surf,
                        (bx + sc(8)) as f32,
                        (by + bh / 2) as f32,
                        sc(3) as f32,
                        pal.good,
                    );
                    draw_txt(
                        surf,
                        text,
                        bx + sc(14),
                        by + (bh - blh) / 2,
                        badge_txt,
                        9.5,
                        scale,
                        FontRole::UiBold,
                        pal.good,
                    );
                }

                // Register card body click first (so Apply pill button on top takes priority)
                self.push_hit_clipped(cr, main_r, HitTarget::ThemeCard(i), true);

                // Card Footer: Title + 1-click Apply pill + Friendly 1-line description
                let foot_y = mock_r.y + mock_r.h + sc(8);
                let apply_w = sc(54);
                let apply_h = sc(22);
                let apply_r = Rect::new(cr.x + cr.w - mpad - apply_w, foot_y - sc(1), apply_w, apply_h);
                let title_avail = (apply_r.x - (cr.x + mpad) - sc(6)).max(sc(40));
                let title_el = text.elide_right(card.title, title_avail, 12.0, scale, FontRole::UiBold);
                draw_txt(
                    surf,
                    text,
                    cr.x + mpad,
                    foot_y + sc(1),
                    &title_el,
                    12.0,
                    scale,
                    FontRole::UiBold,
                    pal.text,
                );

                // 1-click Apply pill button (vivid accent on hover/selected, subtle pill otherwise)
                let apply_style = if card_hov || selected {
                    PillStyle::Primary
                } else {
                    PillStyle::Secondary
                };
                self.draw_pill_button_clipped(
                    surf,
                    text,
                    pal,
                    scale,
                    apply_r,
                    main_r,
                    "Apply",
                    apply_style,
                    !ro,
                    HitTarget::ThemeCardApply(i),
                );

                // 1-line friendly description
                let desc_y = foot_y + sc(25);
                let desc_el = text.elide_right(
                    card.desc,
                    cr.w - mpad * 2,
                    10.5,
                    scale,
                    FontRole::UiRegular,
                );
                draw_txt(
                    surf,
                    text,
                    cr.x + mpad,
                    desc_y,
                    &desc_el,
                    10.5,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            }
        }
        let rows_cards = (VISUAL_THEMES.len() as i32 + cols - 1) / cols;
        cy += rows_cards * (card_h + cgap) + sc(10);

        // Section 2: Quick Icon Look Studio (modern visual cards with live previews!)
        let families = self.icon_families.families.clone();
        if !families.is_empty() {
            let sec_h = sc(30);
            if cy + sec_h > main_r.y && cy < main_r.y + main_r.h {
                draw_txt(
                    surf,
                    text,
                    main_r.x,
                    cy + (sec_h - h_lh) / 2,
                    "Quick Icon Look",
                    14.0,
                    scale,
                    FontRole::UiBold,
                    pal.text,
                );
                // Right-aligned Apply Icon Look (vivid accent pill) + Save as preset... (outline pill)
                let save_lbl = "Save as preset...";
                let apply_lbl = "Apply Icon Look";
                let save_bw = text.measure_width(save_lbl, 11.0, scale, FontRole::UiRegular) + sc(24);
                let apply_bw = text.measure_width(apply_lbl, 11.0, scale, FontRole::UiBold) + sc(26);
                let bh = sc(28);
                let by = cy + (sec_h - bh) / 2;
                let apply_x = main_r.x + main_r.w - apply_bw;
                let save_x = apply_x - sc(8) - save_bw;
                self.draw_pill_button_clipped(
                    surf,
                    text,
                    pal,
                    scale,
                    Rect::new(save_x, by, save_bw, bh),
                    main_r,
                    save_lbl,
                    PillStyle::Secondary,
                    !ro,
                    HitTarget::LookSave,
                );
                self.draw_pill_button_clipped(
                    surf,
                    text,
                    pal,
                    scale,
                    Rect::new(apply_x, by, apply_bw, bh),
                    main_r,
                    apply_lbl,
                    PillStyle::Primary,
                    !ro,
                    HitTarget::LookApply,
                );
            }
            cy += sec_h + sc(8);

            // Responsive 2-column grid of Visual Icon Look Cards
            let ic_cols = if main_r.w < sc(460) { 1 } else { 2 };
            let igap = sc(10);
            let ic_w = (main_r.w - igap * (ic_cols - 1)) / ic_cols;
            let ic_h = sc(62);
            let fam_data = self.icon_families.clone();

            for (idx, fam) in families.iter().enumerate() {
                let col = idx as i32 % ic_cols;
                let row = idx as i32 / ic_cols;
                let cr = Rect::new(
                    main_r.x + col * (ic_w + igap),
                    cy + row * (ic_h + igap),
                    ic_w,
                    ic_h,
                );
                if cr.y + cr.h > main_r.y && cr.y < main_r.y + main_r.h {
                    let sel_vid = self
                        .look_selected
                        .get(&fam.id)
                        .and_then(|o| o.as_deref())
                        .map(String::from);
                    let cur_vid = self
                        .look_now
                        .get(&fam.id)
                        .and_then(|o| o.as_deref());
                    let dirty_look = sel_vid.as_deref() != cur_vid && self.look_now.contains_key(&fam.id);
                    let sel_title = match sel_vid.as_deref() {
                        Some(vid) => fam
                            .variants
                            .iter()
                            .find(|v| v.id == vid)
                            .map(|v| v.title.as_str())
                            .unwrap_or("Custom picks"),
                        None => "Custom picks",
                    };
                    let enabled = !ro && (fam.kind == "slots" || self.look_now.contains_key(&fam.id));
                    let hov = enabled && self.hover.as_ref() == Some(&HitTarget::LookCombo(fam.id.clone()));

                    draw::fill_rounded_rect(
                        surf,
                        cr.x,
                        cr.y,
                        cr.w,
                        cr.h,
                        sc(8),
                        if hov { pal.tile_hover } else { pal.panel },
                    );
                    draw::stroke_rounded_rect(
                        surf,
                        cr.x,
                        cr.y,
                        cr.w,
                        cr.h,
                        sc(8),
                        b1,
                        if dirty_look {
                            pal.accent
                        } else if hov {
                            pal.field_border
                        } else {
                            pal.border
                        },
                    );

                    // Live mini visual icon preview tile on left
                    let prev_sz = sc(42);
                    let prev_x = cr.x + sc(10);
                    let prev_y = cr.y + (cr.h - prev_sz) / 2;
                    draw::draw_icon_look_preview(
                        surf,
                        prev_x,
                        prev_y,
                        prev_sz,
                        fam,
                        sel_vid.as_deref(),
                        pal,
                        icons,
                        &fam_data,
                    );

                    // Family title + rounded selector dropdown on right
                    let rx = prev_x + prev_sz + sc(10);
                    let rw = (cr.x + cr.w - rx - sc(10)).max(sc(80));
                    let title_el = text.elide_right(&fam.title, rw - sc(12), 11.0, scale, FontRole::UiBold);
                    draw_txt(
                        surf,
                        text,
                        rx,
                        cr.y + sc(8),
                        &title_el,
                        11.0,
                        scale,
                        FontRole::UiBold,
                        pal.text,
                    );
                    if dirty_look {
                        draw::fill_circle(
                            surf,
                            (cr.x + cr.w - sc(14)) as f32,
                            (cr.y + sc(14)) as f32,
                            sc(3) as f32,
                            pal.accent,
                        );
                    }
                    let combo_r = Rect::new(rx, cr.y + sc(28), rw, sc(24));
                    self.draw_combo_clipped(
                        surf,
                        text,
                        pal,
                        scale,
                        combo_r,
                        main_r,
                        sel_title,
                        enabled,
                        HitTarget::LookCombo(fam.id.clone()),
                    );
                }
            }
            cy += ((families.len() as i32 + ic_cols - 1) / ic_cols) * (ic_h + igap);
        }
        self.note_scroll_extent("presets_main", main_r, cy + pad, self.presets_main_scroll);

        // ===================================================================
        // RIGHT INSPECTOR DRAWER: Saved Looks + Selected Look & Visual Chips
        // ===================================================================
        draw::fill_rounded_rect(surf, insp_r.x, insp_r.y, insp_r.w, insp_r.h, sc(10), pal.panel);
        draw::stroke_rounded_rect(surf, insp_r.x, insp_r.y, insp_r.w, insp_r.h, sc(10), b1, pal.border);

        let ip = sc(14);
        let ix = insp_r.x + ip;
        let iw = (insp_r.w - ip * 2).max(sc(180));
        let mut iy = insp_r.y + ip;

        // --- Saved Looks Header + Compact +Save & Import Pills ---
        let sh_h = sc(26);
        let (_, _, slh) = text.line_metrics(12.5, scale, FontRole::UiBold);
        draw_txt(
            surf,
            text,
            ix,
            iy + (sh_h - slh) / 2,
            "Saved Looks",
            12.5,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        let imp_w = text.measure_width("Import...", 10.5, scale, FontRole::UiRegular) + sc(18);
        let new_w = text.measure_width("+ Save", 10.5, scale, FontRole::UiBold) + sc(18);
        let bh_sm = sc(24);
        let imp_x = ix + iw - imp_w;
        let new_x = imp_x - sc(6) - new_w;
        self.draw_pill_button(
            surf,
            text,
            pal,
            scale,
            Rect::new(new_x, iy + (sh_h - bh_sm) / 2, new_w, bh_sm),
            "+ Save",
            PillStyle::OutlineAccent,
            !ro,
            HitTarget::PresetNew,
        );
        self.draw_pill_button(
            surf,
            text,
            pal,
            scale,
            Rect::new(imp_x, iy + (sh_h - bh_sm) / 2, imp_w, bh_sm),
            "Import...",
            PillStyle::Secondary,
            !ro,
            HitTarget::PresetImport,
        );
        iy += sh_h + sc(8);

        // --- Saved Looks List (compact adaptive height so zero wasted black void!) ---
        let row_h = sc(32);
        let max_list_h = if self.show_preset_details {
            sc(116)
        } else {
            sc(168)
        };
        let desired_list_h = (self.presets.len() as i32 * row_h + sc(8)).clamp(sc(72), max_list_h);
        let list_r = Rect::new(ix, iy, iw, desired_list_h);
        draw::fill_rounded_rect(surf, list_r.x, list_r.y, list_r.w, list_r.h, sc(8), pal.panel_elevated);
        draw::stroke_rounded_rect(surf, list_r.x, list_r.y, list_r.w, list_r.h, sc(8), b1, pal.line);
        self.scroll_regions.push((list_r, "preset_list"));

        let mut ry = list_r.y + sc(4) - self.preset_list_scroll;
        let (_, _, row_lh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
        let using_card_only = self
            .selected_theme_card
            .and_then(|i| VISUAL_THEMES.get(i))
            .map(|c| c.preset_name.is_none())
            .unwrap_or(false);
        for (idx, p) in self.presets.iter().enumerate() {
            let rr = Rect::new(list_r.x + sc(4), ry, list_r.w - sc(8), row_h - sc(2));
            if rr.y >= list_r.y && rr.y + rr.h <= list_r.y + list_r.h {
                let sel = !using_card_only && idx == self.selected_preset;
                let hov = self.hover.as_ref() == Some(&HitTarget::PresetRow(idx));
                if sel {
                    draw::fill_rounded_rect(surf, rr.x, rr.y, rr.w, rr.h, sc(6), pal.tile_sel);
                    draw::fill_rounded_rect(
                        surf,
                        rr.x + sc(2),
                        rr.y + sc(5),
                        sc(3),
                        rr.h - sc(10),
                        sc(2),
                        pal.accent,
                    );
                } else if hov {
                    draw::fill_rounded_rect(surf, rr.x, rr.y, rr.w, rr.h, sc(6), pal.hover);
                }

                // Mini swatch dot reflecting preset mode + accent (readable on the row behind it)
                let row_bg = if sel {
                    pal.tile_sel
                } else if hov {
                    pal.hover
                } else {
                    pal.panel_elevated
                };
                let dot_col = shell_theme::ensure_visible_on_bg(
                    preset_accent_rgb(&p.data, pal.accent),
                    row_bg,
                    3.0,
                );
                draw::fill_circle(
                    surf,
                    (rr.x + sc(16)) as f32,
                    (rr.y + rr.h / 2) as f32,
                    sc(4) as f32,
                    dot_col,
                );

                let raw_name = p
                    .data
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("Preset");
                let badge_w = if p.builtin { sc(52) } else { 0 };
                let name_avail = (rr.w - sc(32) - badge_w).max(sc(40));
                let role = if sel {
                    FontRole::UiBold
                } else {
                    FontRole::UiRegular
                };
                let el = text.elide_right(raw_name, name_avail, 11.5, scale, role);
                draw_txt(
                    surf,
                    text,
                    rr.x + sc(26),
                    rr.y + (rr.h - row_lh) / 2,
                    &el,
                    11.5,
                    scale,
                    role,
                    pal.text,
                );
                if p.builtin {
                    let bdg = Rect::new(rr.x + rr.w - sc(50), rr.y + (rr.h - sc(18)) / 2, sc(46), sc(18));
                    draw::fill_pill(surf, bdg.x, bdg.y, bdg.w, bdg.h, pal.chip_bg);
                    let (_, _, blh) = text.line_metrics(9.5, scale, FontRole::UiRegular);
                    let bw = text.measure_width("Built-in", 9.5, scale, FontRole::UiRegular);
                    draw_txt(
                        surf,
                        text,
                        bdg.x + (bdg.w - bw) / 2,
                        bdg.y + (bdg.h - blh) / 2,
                        "Built-in",
                        9.5,
                        scale,
                        FontRole::UiRegular,
                        pal.text_dim,
                    );
                }
                if let Some(inter) = rr.intersect(list_r) {
                    self.hits.push(HitBox {
                        rect: inter,
                        target: HitTarget::PresetRow(idx),
                        enabled: true,
                    });
                }
            }
            ry += row_h;
        }
        self.note_scroll_extent("preset_list", list_r, ry + sc(4), self.preset_list_scroll);
        iy += list_r.h + sc(12);

        // Divider between Saved Looks list and Selected Look Inspector
        surf.fill_rect(ix, iy, iw, b1, pal.line);
        iy += sc(12);

        // --- Selected Look Inspector ---
        if let Some((title_str, sub_str, badge_lbl, data, own)) = self.inspected_look() {
            // Title + badge pill
            let bdg_w = text.measure_width(badge_lbl, 9.5, scale, FontRole::UiBold) + sc(16);
            let title_el = text.elide_right(&title_str, (iw - bdg_w - sc(8)).max(sc(60)), 13.5, scale, FontRole::UiBold);
            let (_, _, t_lh) = text.line_metrics(13.5, scale, FontRole::UiBold);
            draw_txt(
                surf,
                text,
                ix,
                iy,
                &title_el,
                13.5,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            let bdg_r = Rect::new(ix + iw - bdg_w, iy + sc(1), bdg_w, sc(18));
            draw::fill_pill(surf, bdg_r.x, bdg_r.y, bdg_r.w, bdg_r.h, pal.accent_soft);
            let (_, _, blh) = text.line_metrics(9.5, scale, FontRole::UiBold);
            let btw = text.measure_width(badge_lbl, 9.5, scale, FontRole::UiBold);
            draw_txt(
                surf,
                text,
                bdg_r.x + (bdg_r.w - btw) / 2,
                bdg_r.y + (bdg_r.h - blh) / 2,
                badge_lbl,
                9.5,
                scale,
                FontRole::UiBold,
                pal.accent,
            );
            iy += t_lh + sc(4);

            // Friendly subtitle
            let sub_el = text.elide_right(&sub_str, iw, 11.0, scale, FontRole::UiRegular);
            draw_txt(
                surf,
                text,
                ix,
                iy,
                &sub_el,
                11.0,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            iy += sub_lh + sc(10);

            // Clean Visual Summary Chips (ZERO raw truncated strings!)
            let chips = extract_summary_chips(&data);
            if !chips.is_empty() {
                let chip_h = sc(24);
                let chip_gap = sc(6);
                let (_, _, clh) = text.line_metrics(10.5, scale, FontRole::UiRegular);
                let mut cx = ix;
                let mut chip_rows = 1;
                for chip in &chips {
                    let sw_extra = if chip.swatch.is_some() { sc(14) } else { 0 };
                    let tw = text.measure_width(&chip.label, 10.5, scale, FontRole::UiRegular);
                    let cw = (tw + sc(18) + sw_extra).min(iw);
                    if cx + cw > ix + iw && cx > ix {
                        if chip_rows >= 3 {
                            break;
                        }
                        cx = ix;
                        iy += chip_h + chip_gap;
                        chip_rows += 1;
                    }
                    draw::fill_rounded_rect(surf, cx, iy, cw, chip_h, sc(11), pal.chip_bg);
                    draw::stroke_rounded_rect(surf, cx, iy, cw, chip_h, sc(11), b1, pal.chip_border);
                    let mut tx = cx + sc(9);
                    if let Some(sw_col) = chip.swatch {
                        let ssz = sc(10);
                        draw::fill_rounded_rect(
                            surf,
                            tx,
                            iy + (chip_h - ssz) / 2,
                            ssz,
                            ssz,
                            sc(3),
                            sw_col,
                        );
                        draw::stroke_rounded_rect(
                            surf,
                            tx,
                            iy + (chip_h - ssz) / 2,
                            ssz,
                            ssz,
                            sc(3),
                            b1,
                            pal.border,
                        );
                        tx += ssz + sc(5);
                    }
                    let txt_avail = (cx + cw - tx - sc(6)).max(sc(16));
                    let cel = text.elide_right(&chip.label, txt_avail, 10.5, scale, FontRole::UiRegular);
                    draw_txt(
                        surf,
                        text,
                        tx,
                        iy + (chip_h - clh) / 2,
                        &cel,
                        10.5,
                        scale,
                        FontRole::UiRegular,
                        pal.text,
                    );
                    cx += cw + chip_gap;
                }
                iy += chip_h + sc(12);
            }

            // Primary Action Row: Vivid Apply Look + Compare with now
            let act_h = sc(30);
            let cmp_w = (text.measure_width("Compare", 11.5, scale, FontRole::UiRegular) + sc(26)).max(sc(92));
            let apply_w = (iw - cmp_w - sc(8)).max(sc(100));
            self.draw_pill_button(
                surf,
                text,
                pal,
                scale,
                Rect::new(ix, iy, apply_w, act_h),
                "Apply Look",
                PillStyle::Primary,
                !ro,
                HitTarget::PresetApply,
            );
            self.draw_pill_button(
                surf,
                text,
                pal,
                scale,
                Rect::new(ix + apply_w + sc(8), iy, cmp_w, act_h),
                "Compare",
                PillStyle::Secondary,
                !self.presets_busy,
                HitTarget::PresetCompare,
            );
            iy += act_h + sc(8);

            // Secondary Management Action Pills (fit neatly on one row across 300..436 logical px)
            let sec_actions: [(&str, bool, PillStyle, HitTarget); 5] = [
                ("Duplicate", !ro && !using_card_only, PillStyle::Secondary, HitTarget::PresetDuplicate),
                ("Edit", own && !ro, PillStyle::Secondary, HitTarget::PresetEdit),
                ("Rename", own && !ro, PillStyle::Secondary, HitTarget::PresetRename),
                ("Export", !self.presets_busy && !using_card_only, PillStyle::Secondary, HitTarget::PresetExport),
                ("Delete", own && !ro, PillStyle::Danger, HitTarget::PresetDelete),
            ];
            let sgap = sc(5);
            let sw = (iw - sgap * 4) / 5;
            let sh = sc(26);
            for (k, (lbl, en, sty, tgt)) in sec_actions.into_iter().enumerate() {
                self.draw_pill_button(
                    surf,
                    text,
                    pal,
                    scale,
                    Rect::new(ix + k as i32 * (sw + sgap), iy, sw, sh),
                    lbl,
                    sty,
                    en,
                    tgt,
                );
            }
            iy += sh + sc(10);

            // Expandable "Details & Diff" Toggle Header
            let parts_count = data
                .get("parts")
                .and_then(Value::as_object)
                .map(Map::len)
                .unwrap_or(0);
            let tog_h = sc(28);
            let tog_r = Rect::new(ix, iy, iw, tog_h);
            let tog_hov = self.hover.as_ref() == Some(&HitTarget::ToggleDetails);
            draw::fill_rounded_rect(
                surf,
                tog_r.x,
                tog_r.y,
                tog_r.w,
                tog_r.h,
                sc(7),
                if tog_hov { pal.hover } else { pal.panel_elevated },
            );
            draw::stroke_rounded_rect(surf, tog_r.x, tog_r.y, tog_r.w, tog_r.h, sc(7), b1, pal.line);
            let arrow = if self.show_preset_details { "▾" } else { "▸" };
            let tog_lbl = format!("{arrow}  Details & Diff  ({parts_count} parts)");
            draw_txt(
                surf,
                text,
                tog_r.x + sc(10),
                tog_r.y + (tog_h - row_lh) / 2,
                &tog_lbl,
                11.0,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            if self.compare_now.is_some() {
                let d_lbl = "Live diff";
                let dw = text.measure_width(d_lbl, 9.5, scale, FontRole::UiBold) + sc(14);
                let dr = Rect::new(tog_r.x + tog_r.w - dw - sc(6), tog_r.y + sc(5), dw, sc(18));
                draw::fill_pill(surf, dr.x, dr.y, dr.w, dr.h, pal.good_bg);
                let (_, _, dlh) = text.line_metrics(9.5, scale, FontRole::UiBold);
                draw_txt(
                    surf,
                    text,
                    dr.x + sc(7),
                    dr.y + (dr.h - dlh) / 2,
                    d_lbl,
                    9.5,
                    scale,
                    FontRole::UiBold,
                    pal.good,
                );
            }
            self.hits.push(HitBox {
                rect: tog_r,
                target: HitTarget::ToggleDetails,
                enabled: true,
            });
            iy += tog_h + sc(6);

            // Expandable 3-Column Details & Diff Table
            let rem_h = insp_r.y + insp_r.h - ip - iy;
            if self.show_preset_details && rem_h >= sc(70) {
                let tree_r = Rect::new(ix, iy, iw, rem_h);
                draw::fill_rounded_rect(surf, tree_r.x, tree_r.y, tree_r.w, tree_r.h, sc(8), pal.panel_elevated);
                draw::stroke_rounded_rect(surf, tree_r.x, tree_r.y, tree_r.w, tree_r.h, sc(8), b1, pal.line);
                self.scroll_regions.push((tree_r, "preset_tree"));

                let hdr_h = sc(24);
                let col0_w = (tree_r.w * 42) / 100;
                let col1_w = if self.compare_now.is_some() {
                    (tree_r.w * 29) / 100
                } else {
                    tree_r.w - col0_w - sc(8)
                };
                let (_, _, hlh) = text.line_metrics(10.5, scale, FontRole::UiBold);
                surf.fill_rect(tree_r.x + b1, tree_r.y + hdr_h, tree_r.w - b1 * 2, b1, pal.line);
                draw_txt(
                    surf,
                    text,
                    tree_r.x + sc(8),
                    tree_r.y + (hdr_h - hlh) / 2,
                    "Setting",
                    10.5,
                    scale,
                    FontRole::UiBold,
                    pal.text_dim,
                );
                draw_txt(
                    surf,
                    text,
                    tree_r.x + col0_w + sc(6),
                    tree_r.y + (hdr_h - hlh) / 2,
                    "Preset",
                    10.5,
                    scale,
                    FontRole::UiBold,
                    pal.text_dim,
                );
                if self.compare_now.is_some() {
                    draw_txt(
                        surf,
                        text,
                        tree_r.x + col0_w + col1_w + sc(6),
                        tree_r.y + (hdr_h - hlh) / 2,
                        "Now",
                        10.5,
                        scale,
                        FontRole::UiBold,
                        pal.text_dim,
                    );
                }

                let body_top = tree_r.y + hdr_h + b1;
                let body_bot = tree_r.y + tree_r.h - sc(3);
                let trow_h = sc(22);
                let mut ty = body_top + sc(2) - self.preset_tree_scroll;
                let (_, _, t_lh2) = text.line_metrics(10.5, scale, FontRole::UiRegular);

                if let Some(parts_obj) = data.get("parts").and_then(Value::as_object) {
                    let mut pids: Vec<&String> = parts_obj.keys().collect();
                    let canonical = [
                        "mode", "accent", "fonts", "icons", "iconlook", "taskbar", "startmenu",
                        "frames", "alttab", "notes", "desktop", "wallpaper",
                    ];
                    pids.sort_by_key(|p| {
                        canonical
                            .iter()
                            .position(|&c| c == p.as_str())
                            .unwrap_or(99)
                    });
                    for pid in pids {
                        let vals = parts_obj
                            .get(pid)
                            .and_then(Value::as_object)
                            .cloned()
                            .unwrap_or_default();
                        let expanded = self.expanded_preset_parts.contains(pid);
                        let rr = Rect::new(tree_r.x + sc(2), ty, tree_r.w - sc(4), trow_h);
                        if rr.y >= body_top && rr.y + rr.h <= body_bot {
                            let arr = if vals.is_empty() {
                                "· "
                            } else if expanded {
                                "▾ "
                            } else {
                                "▸ "
                            };
                            let ptitle = format!("{arr}{}", presets::part_title(pid));
                            let pt_el = text.elide_right(&ptitle, col0_w - sc(8), 10.5, scale, FontRole::UiBold);
                            draw_txt(
                                surf,
                                text,
                                rr.x + sc(6),
                                rr.y + (trow_h - t_lh2) / 2,
                                &pt_el,
                                10.5,
                                scale,
                                FontRole::UiBold,
                                pal.text,
                            );
                            if pid == "icons" {
                                let summary = if vals.is_empty() {
                                    "All defaults".to_string()
                                } else {
                                    format!("{} custom", vals.len())
                                };
                                let el = text.elide_right(&summary, col1_w - sc(8), 10.5, scale, FontRole::UiRegular);
                                draw_txt(
                                    surf,
                                    text,
                                    tree_r.x + col0_w + sc(6),
                                    rr.y + (trow_h - t_lh2) / 2,
                                    &el,
                                    10.5,
                                    scale,
                                    FontRole::UiRegular,
                                    pal.text_dim,
                                );
                            }
                            self.push_hit_clipped(
                                rr,
                                Rect::new(tree_r.x, body_top, tree_r.w, (body_bot - body_top).max(1)),
                                HitTarget::PresetPartToggle(pid.clone()),
                                !vals.is_empty(),
                            );
                        }
                        ty += trow_h;

                        if expanded {
                            let mut ks: Vec<&String> = vals.keys().collect();
                            ks.sort();
                            let now_part = self
                                .compare_now
                                .as_ref()
                                .and_then(|m| m.get(pid))
                                .and_then(Value::as_object);
                            for k in ks {
                                let cr = Rect::new(tree_r.x + sc(2), ty, tree_r.w - sc(4), trow_h);
                                if cr.y >= body_top && cr.y + cr.h <= body_bot {
                                    let pv = &vals[k];
                                    let nv = now_part.and_then(|m| m.get(k));
                                    let differs = nv.map(|n| n != pv).unwrap_or(false);
                                    if differs {
                                        draw::fill_rounded_rect(
                                            surf,
                                            cr.x + sc(2),
                                            cr.y + sc(1),
                                            cr.w - sc(4),
                                            cr.h - sc(2),
                                            sc(4),
                                            pal.accent_soft,
                                        );
                                    }
                                    let role = if differs {
                                        FontRole::UiBold
                                    } else {
                                        FontRole::UiRegular
                                    };
                                    let kel = text.elide_right(k, col0_w - sc(22), 10.5, scale, FontRole::UiRegular);
                                    draw_txt(
                                        surf,
                                        text,
                                        cr.x + sc(18),
                                        cr.y + (trow_h - t_lh2) / 2,
                                        &kel,
                                        10.5,
                                        scale,
                                        FontRole::UiRegular,
                                        pal.text_dim,
                                    );
                                    let ptxt = friendly_part_value(pv);
                                    let pel = text.elide_right(&ptxt, col1_w - sc(8), 10.5, scale, role);
                                    draw_txt(
                                        surf,
                                        text,
                                        tree_r.x + col0_w + sc(6),
                                        cr.y + (trow_h - t_lh2) / 2,
                                        &pel,
                                        10.5,
                                        scale,
                                        role,
                                        if differs { pal.accent } else { pal.text },
                                    );
                                    if let Some(nval) = nv {
                                        let ntxt = friendly_part_value(nval);
                                        let col2_w = (tree_r.w - col0_w - col1_w - sc(12)).max(sc(30));
                                        let nel = text.elide_right(&ntxt, col2_w, 10.5, scale, role);
                                        draw_txt(
                                            surf,
                                            text,
                                            tree_r.x + col0_w + col1_w + sc(6),
                                            cr.y + (trow_h - t_lh2) / 2,
                                            &nel,
                                            10.5,
                                            scale,
                                            role,
                                            pal.text,
                                        );
                                    }
                                }
                                ty += trow_h;
                            }
                        }
                    }
                }
                self.note_scroll_extent("preset_tree", Rect::new(tree_r.x, body_top, tree_r.w, body_bot - body_top), ty + sc(2), self.preset_tree_scroll);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_modern_palette_section(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &Palette,
        scale: f32,
        main_r: Rect,
        mut cy: i32,
        ro: bool,
    ) -> i32 {
        let sc = |v: i32| -> i32 { (v as f32 * scale).round() as i32 };
        let b1 = (1.0 * scale).round().max(1.0) as i32;
        let (_, _, h_lh) = text.line_metrics(14.0, scale, FontRole::UiBold);

        // --- Header Row: Title + 1-Click Shell Style: Classic | Modern Segmented Toggle ---
        let hdr_h = sc(30);
        if cy + hdr_h > main_r.y && cy < main_r.y + main_r.h {
            draw_txt(
                surf,
                text,
                main_r.x,
                cy + (hdr_h - h_lh) / 2,
                "Modern Design & Palette",
                14.0,
                scale,
                FontRole::UiBold,
                pal.text,
            );

            // Right-aligned Shell Style: Classic | Modern toggle
            let style_opts: [(UiStyle, &str); 2] = [
                (UiStyle::Classic, "Classic"),
                (UiStyle::Modern, "Modern"),
            ];
            let seg_px = 10.5_f32;
            let (_, _, slh) = text.line_metrics(seg_px, scale, FontRole::UiBold);
            let seg_pad = sc(12);
            let sw0 = text.measure_width("Classic", seg_px, scale, FontRole::UiBold) + seg_pad * 2;
            let sw1 = text.measure_width("Modern", seg_px, scale, FontRole::UiBold) + seg_pad * 2;
            let track_pad = sc(3);
            let seg_gap = sc(2);
            let track_w = sw0 + sw1 + seg_gap + track_pad * 2;
            let track_h = sc(26);
            let track_x = main_r.x + main_r.w - track_w;
            let track_y = cy + (hdr_h - track_h) / 2;

            let title_w = text.measure_width("Modern Design & Palette", 14.0, scale, FontRole::UiBold);
            let lbl = "Shell Style:";
            let lbl_w = text.measure_width(lbl, 11.0, scale, FontRole::UiRegular);
            let (_, _, llh) = text.line_metrics(11.0, scale, FontRole::UiRegular);
            if track_x - lbl_w - sc(8) > main_r.x + title_w + sc(8) {
                draw_txt(
                    surf,
                    text,
                    track_x - lbl_w - sc(8),
                    cy + (hdr_h - llh) / 2,
                    lbl,
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            }

            draw::fill_pill(surf, track_x, track_y, track_w, track_h, pal.panel_elevated);
            draw::stroke_pill(surf, track_x, track_y, track_w, track_h, b1, pal.line);

            let mut sx = track_x + track_pad;
            for ((st_val, st_lbl), seg_w) in style_opts.into_iter().zip([sw0, sw1]) {
                let sr = Rect::new(sx, track_y + track_pad, seg_w, track_h - track_pad * 2);
                let active = self.live_ui_style == st_val;
                let tgt = HitTarget::ShellStyleToggle(st_val);
                let hov = !ro && self.hover.as_ref() == Some(&tgt);
                if active {
                    draw::fill_pill(
                        surf,
                        sr.x,
                        sr.y,
                        sr.w,
                        sr.h,
                        if ro { pal.button_disabled } else { pal.accent },
                    );
                } else if hov {
                    draw::fill_pill(surf, sr.x, sr.y, sr.w, sr.h, pal.hover);
                }
                let role = if active { FontRole::UiBold } else { FontRole::UiRegular };
                let tw = text.measure_width(st_lbl, seg_px, scale, role);
                draw_txt(
                    surf,
                    text,
                    sr.x + (sr.w - tw) / 2,
                    sr.y + (sr.h - slh) / 2,
                    st_lbl,
                    seg_px,
                    scale,
                    role,
                    if ro {
                        pal.text_disabled
                    } else if active {
                        pal.accent_ink
                    } else if hov {
                        pal.text
                    } else {
                        pal.text_dim
                    },
                );
                self.push_hit_clipped(sr, main_r, tgt, !ro);
                sx += seg_w + seg_gap;
            }
        }
        cy += hdr_h + sc(8);

        // --- 6 Clickable High-Contrast Modern Palette Cards (C1-C6) ---
        let pcols = if main_r.w < sc(540) { 2 } else { 3 };
        let pgap = sc(8);
        let pcard_w = (main_r.w - pgap * (pcols - 1)) / pcols;
        let pcard_h = sc(74);
        let accent_snapshot = self.live_accent.clone();

        for (i, pid) in ModernPaletteId::ALL.into_iter().enumerate() {
            let col = i as i32 % pcols;
            let row = i as i32 / pcols;
            let cr = Rect::new(
                main_r.x + col * (pcard_w + pgap),
                cy + row * (pcard_h + pgap),
                pcard_w,
                pcard_h,
            );
            if cr.y + cr.h > main_r.y && cr.y < main_r.y + main_r.h {
                let is_active = self.live_modern_palette == pid;
                let tgt = HitTarget::ModernPaletteCard(pid);
                let hov = !ro && self.hover.as_ref() == Some(&tgt);
                let card_bg = if hov && !is_active {
                    pal.tile_hover
                } else {
                    pal.panel
                };
                let card_rad = sc(10);
                draw::fill_rounded_rect(surf, cr.x, cr.y, cr.w, cr.h, card_rad, card_bg);
                draw::stroke_rounded_rect(
                    surf,
                    cr.x,
                    cr.y,
                    cr.w,
                    cr.h,
                    card_rad,
                    if is_active { (b1 * 2).max(2) } else { b1 },
                    if is_active {
                        pal.accent
                    } else if hov {
                        pal.field_border
                    } else {
                        pal.border
                    },
                );

                let cpad = sc(9);
                let top_y = cr.y + sc(9);

                // Code badge pill (C6, C1..C5)
                let code = modern_palette::palette_code(pid);
                let code_w = sc(26);
                let code_h = sc(17);
                draw::fill_pill(
                    surf,
                    cr.x + cpad,
                    top_y,
                    code_w,
                    code_h,
                    if is_active { pal.accent } else { pal.chip_bg },
                );
                let (_, _, clh) = text.line_metrics(9.5, scale, FontRole::UiBold);
                let ctw = text.measure_width(code, 9.5, scale, FontRole::UiBold);
                draw_txt(
                    surf,
                    text,
                    cr.x + cpad + (code_w - ctw) / 2,
                    top_y + (code_h - clh) / 2,
                    code,
                    9.5,
                    scale,
                    FontRole::UiBold,
                    if is_active { pal.accent_ink } else { pal.text_dim },
                );

                // Active emerald green pill badge on top-right
                let mut right_limit = cr.x + cr.w - cpad;
                if is_active {
                    let btxt = "Active";
                    let btw = text.measure_width(btxt, 9.5, scale, FontRole::UiBold);
                    let bw = btw + sc(20);
                    let bh = sc(17);
                    let bx = cr.x + cr.w - cpad - bw;
                    draw::fill_pill(surf, bx, top_y, bw, bh, pal.good_bg);
                    draw::stroke_pill(surf, bx, top_y, bw, bh, b1, pal.good);
                    draw::fill_circle(
                        surf,
                        (bx + sc(8)) as f32,
                        (top_y + bh / 2) as f32,
                        sc(3) as f32,
                        pal.good,
                    );
                    draw_txt(
                        surf,
                        text,
                        bx + sc(14),
                        top_y + (bh - clh) / 2,
                        btxt,
                        9.5,
                        scale,
                        FontRole::UiBold,
                        pal.good,
                    );
                    right_limit = bx - sc(5);
                }

                // Palette display name
                let name_x = cr.x + cpad + code_w + sc(6);
                let name_avail = (right_limit - name_x).max(sc(30));
                let (_, _, nlh) = text.line_metrics(11.5, scale, FontRole::UiBold);
                let name_el =
                    text.elide_right(pid.display_name(), name_avail, 11.5, scale, FontRole::UiBold);
                draw_txt(
                    surf,
                    text,
                    name_x,
                    top_y + (code_h - nlh) / 2,
                    &name_el,
                    11.5,
                    scale,
                    FontRole::UiBold,
                    pal.text,
                );

                // Bottom row: 5 live preview swatch dots (canvas, sidebar, card, card2, border_strong)
                let swatches = modern_palette::palette_preview_swatches(pid, &accent_snapshot);
                let tray_y = cr.y + cr.h - sc(32);
                let tray_h = sc(24);
                let dot_r = sc(6) as f32;
                let dot_step = sc(16);
                let dots_w = sc(10) + dot_step * 4 + sc(16);
                let tray_w = dots_w.min(cr.w - cpad * 2);
                draw::fill_pill(surf, cr.x + cpad, tray_y, tray_w, tray_h, swatches[0]);
                draw::stroke_pill(surf, cr.x + cpad, tray_y, tray_w, tray_h, b1, swatches[4]);
                let dot_cy = (tray_y + tray_h / 2) as f32;
                for (si, &sw_col) in swatches.iter().enumerate() {
                    let dot_cx = (cr.x + cpad + sc(12) + si as i32 * dot_step) as f32;
                    draw::fill_circle(surf, dot_cx, dot_cy, dot_r, sw_col);
                    draw::stroke_circle(
                        surf,
                        dot_cx,
                        dot_cy,
                        dot_r,
                        (1.0 * scale).max(1.0),
                        draw::mix_rgb(swatches[4], (255, 255, 255), 0.25),
                    );
                }

                // Short tagline to the right of the 5 swatch dots when room permits
                let tag_x = cr.x + cpad + tray_w + sc(8);
                let tag_avail = (cr.x + cr.w - cpad - tag_x).max(0);
                if tag_avail > sc(48) {
                    let (_, _, tlh) = text.line_metrics(9.5, scale, FontRole::UiRegular);
                    let tag_el = text.elide_right(
                        modern_palette::palette_tagline(pid),
                        tag_avail,
                        9.5,
                        scale,
                        FontRole::UiRegular,
                    );
                    draw_txt(
                        surf,
                        text,
                        tag_x,
                        tray_y + (tray_h - tlh) / 2,
                        &tag_el,
                        9.5,
                        scale,
                        FontRole::UiRegular,
                        pal.text_dim,
                    );
                }

                self.push_hit_clipped(cr, main_r, tgt, !ro);
            }
        }
        let prows = (ModernPaletteId::ALL.len() as i32 + pcols - 1) / pcols;
        cy += prows * (pcard_h + pgap) + sc(6);

        // --- Per-Slot Color Customizer Card (13 slots + Reset Palette Colors + Inline HSL/Hex Editor) ---
        let cc_pad = sc(12);
        let cc_hdr_h = sc(26);
        let inner_cc_w = (main_r.w - cc_pad * 2).max(sc(200));
        let slot_cols = if inner_cc_w >= sc(620) {
            4
        } else if inner_cc_w >= sc(430) {
            3
        } else {
            2
        };
        let slot_gap = sc(7);
        let slot_h = sc(36);
        let slot_rows = (MODERN_COLOR_SLOTS.len() as i32 + slot_cols - 1) / slot_cols;
        let grid_h = slot_rows * slot_h + (slot_rows - 1).max(0) * slot_gap;
        let has_editor = self.selected_color_slot.is_some();
        let editor_h = if has_editor { sc(126) } else { 0 };
        let cc_total_h = cc_pad
            + cc_hdr_h
            + sc(8)
            + grid_h
            + if has_editor { sc(10) + editor_h } else { 0 }
            + cc_pad;

        let cc_r = Rect::new(main_r.x, cy, main_r.w, cc_total_h);
        if cc_r.y + cc_r.h > main_r.y && cc_r.y < main_r.y + main_r.h {
            draw::fill_rounded_rect(surf, cc_r.x, cc_r.y, cc_r.w, cc_r.h, sc(10), pal.panel);
            draw::stroke_rounded_rect(surf, cc_r.x, cc_r.y, cc_r.w, cc_r.h, sc(10), b1, pal.border);

            let cx0 = cc_r.x + cc_pad;
            let mut iy = cc_r.y + cc_pad;

            // Custom Colors Header + Count Pill + 1-Click Reset Palette Colors Pill
            let (_, _, ch_lh) = text.line_metrics(12.5, scale, FontRole::UiBold);
            draw_txt(
                surf,
                text,
                cx0,
                iy + (cc_hdr_h - ch_lh) / 2,
                "Custom Colors",
                12.5,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            let title_w = text.measure_width("Custom Colors", 12.5, scale, FontRole::UiBold);
            let ov_count = self.live_custom_colors.len();
            let badge_str = if ov_count > 0 {
                format!("{ov_count} custom")
            } else {
                "Palette defaults".to_string()
            };
            let (_, _, bdg_lh) = text.line_metrics(9.5, scale, FontRole::UiBold);
            let bdg_w = text.measure_width(&badge_str, 9.5, scale, FontRole::UiBold) + sc(16);
            let bdg_h = sc(18);
            let bdg_x = cx0 + title_w + sc(8);
            let bdg_y = iy + (cc_hdr_h - bdg_h) / 2;
            draw::fill_pill(
                surf,
                bdg_x,
                bdg_y,
                bdg_w,
                bdg_h,
                if ov_count > 0 { pal.accent_soft } else { pal.chip_bg },
            );
            draw_txt(
                surf,
                text,
                bdg_x + sc(8),
                bdg_y + (bdg_h - bdg_lh) / 2,
                &badge_str,
                9.5,
                scale,
                FontRole::UiBold,
                if ov_count > 0 { pal.accent } else { pal.text_dim },
            );

            let reset_lbl = "Reset Palette Colors";
            let reset_w = text.measure_width(reset_lbl, 11.0, scale, FontRole::UiRegular) + sc(22);
            let reset_h = sc(24);
            let reset_x = cx0 + inner_cc_w - reset_w;
            let reset_y = iy + (cc_hdr_h - reset_h) / 2;
            if pal.is_light && reset_x - (bdg_x + bdg_w) > sc(120) {
                let (_, _, nl_h) = text.line_metrics(10.0, scale, FontRole::UiRegular);
                draw_txt(
                    surf,
                    text,
                    bdg_x + bdg_w + sc(8),
                    iy + (cc_hdr_h - nl_h) / 2,
                    "Dark palette slots",
                    10.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            }
            self.draw_pill_button_clipped(
                surf,
                text,
                pal,
                scale,
                Rect::new(reset_x, reset_y, reset_w, reset_h),
                main_r,
                reset_lbl,
                PillStyle::Secondary,
                !ro && ov_count > 0,
                HitTarget::ModernColorResetAll,
            );
            iy += cc_hdr_h + sc(8);

            // 13 Clickable Color Slot Chips
            let slot_w = (inner_cc_w - slot_gap * (slot_cols - 1)) / slot_cols;
            let (_, _, sl_lbl_h) = text.line_metrics(10.5, scale, FontRole::UiBold);
            let (_, _, sl_hex_h) = text.line_metrics(9.5, scale, FontRole::UiRegular);
            for (idx, slot) in MODERN_COLOR_SLOTS.iter().enumerate() {
                let col = idx as i32 % slot_cols;
                let row = idx as i32 / slot_cols;
                let sr = Rect::new(
                    cx0 + col * (slot_w + slot_gap),
                    iy + row * (slot_h + slot_gap),
                    slot_w,
                    slot_h,
                );
                if sr.y + sr.h > main_r.y && sr.y < main_r.y + main_r.h {
                    let is_sel = self.selected_color_slot.as_deref() == Some(slot.key);
                    let is_custom = !slot.is_accent && self.live_custom_colors.contains_key(slot.key);
                    let tgt = HitTarget::ModernColorSlot(slot.key.to_string());
                    let hov = self.hover.as_ref() == Some(&tgt);
                    let bg = if is_sel {
                        pal.tile_sel
                    } else if hov {
                        pal.tile_hover
                    } else {
                        pal.panel_elevated
                    };
                    let bd_col = if is_sel {
                        pal.accent
                    } else if is_custom {
                        pal.box_border
                    } else if hov {
                        pal.field_border
                    } else {
                        pal.border
                    };
                    draw::fill_rounded_rect(surf, sr.x, sr.y, sr.w, sr.h, sc(7), bg);
                    draw::stroke_rounded_rect(
                        surf,
                        sr.x,
                        sr.y,
                        sr.w,
                        sr.h,
                        sc(7),
                        if is_sel { (b1 * 2).max(2) } else { b1 },
                        bd_col,
                    );

                    // Rounded swatch square
                    let hex_s = self.effective_modern_slot_hex(slot.key);
                    let sw_sz = sc(20);
                    let sw_x = sr.x + sc(8);
                    let sw_y = sr.y + (sr.h - sw_sz) / 2;
                    draw::fill_rounded_rect(surf, sw_x, sw_y, sw_sz, sw_sz, sc(5), hex(&hex_s));
                    draw::stroke_rounded_rect(
                        surf,
                        sw_x,
                        sw_y,
                        sw_sz,
                        sw_sz,
                        sc(5),
                        b1,
                        modern_palette::swatch_edge(hex(&hex_s), pal.box_border),
                    );

                    // Label + uppercase hex
                    let tx = sw_x + sw_sz + sc(8);
                    let tavail = (sr.x + sr.w - tx - sc(12)).max(sc(24));
                    let lbl_el = text.elide_right(slot.label, tavail, 10.5, scale, FontRole::UiBold);
                    draw_txt(
                        surf,
                        text,
                        tx,
                        sr.y + sc(4),
                        &lbl_el,
                        10.5,
                        scale,
                        FontRole::UiBold,
                        pal.text,
                    );
                    let hex_up = hex_s.to_ascii_uppercase();
                    let hex_el = text.elide_right(&hex_up, tavail, 9.5, scale, FontRole::UiRegular);
                    draw_txt(
                        surf,
                        text,
                        tx,
                        sr.y + sc(4) + sl_lbl_h + ((sr.h - sc(8) - sl_lbl_h - sl_hex_h).max(0) / 2),
                        &hex_el,
                        9.5,
                        scale,
                        FontRole::UiRegular,
                        pal.text_dim,
                    );

                    // Accent dot when customized
                    if is_custom {
                        draw::fill_circle(
                            surf,
                            (sr.x + sr.w - sc(8)) as f32,
                            (sr.y + sc(8)) as f32,
                            sc(3) as f32,
                            pal.accent,
                        );
                    }

                    self.push_hit_clipped(sr, main_r, tgt, true);
                }
            }
            iy += grid_h;

            // Inline HSL + Hex Color Editor Drawer for the selected slot
            if let Some(sel_key) = self.selected_color_slot.clone() {
                iy += sc(10);
                let ed_r = Rect::new(cx0, iy, inner_cc_w, editor_h);
                if ed_r.y + ed_r.h > main_r.y && ed_r.y < main_r.y + main_r.h {
                    draw::fill_rounded_rect(
                        surf,
                        ed_r.x,
                        ed_r.y,
                        ed_r.w,
                        ed_r.h,
                        sc(8),
                        pal.panel_elevated,
                    );
                    draw::stroke_rounded_rect(
                        surf,
                        ed_r.x,
                        ed_r.y,
                        ed_r.w,
                        ed_r.h,
                        sc(8),
                        b1,
                        pal.accent,
                    );

                    let ep = sc(10);
                    let left_w = ((ed_r.w - ep * 3) * 40 / 100).clamp(sc(170), sc(240));
                    let left_x = ed_r.x + ep;
                    let right_x = left_x + left_w + ep;
                    let right_w = (ed_r.x + ed_r.w - ep - right_x).max(sc(120));

                    let slot_lbl = modern_palette::slot_spec(&sel_key)
                        .map(|s| s.label)
                        .unwrap_or(sel_key.as_str());
                    let cur_hex = self.effective_modern_slot_hex(&sel_key);

                    // Left column: Title + Swatch + Hex input + Reset/Done buttons
                    let (_, _, etlh) = text.line_metrics(11.5, scale, FontRole::UiBold);
                    let ed_title = format!("Edit {slot_lbl}");
                    draw_txt(
                        surf,
                        text,
                        left_x,
                        ed_r.y + ep,
                        &ed_title,
                        11.5,
                        scale,
                        FontRole::UiBold,
                        pal.text,
                    );
                    let etw = text.measure_width(&ed_title, 11.5, scale, FontRole::UiBold);
                    let kh_avail = (left_w - etw - sc(8)).max(0);
                    if kh_avail > sc(30) {
                        let (_, _, kh_h) = text.line_metrics(9.5, scale, FontRole::UiRegular);
                        let kh_el = text.elide_right(&sel_key, kh_avail, 9.5, scale, FontRole::UiRegular);
                        draw_txt(
                            surf,
                            text,
                            left_x + etw + sc(6),
                            ed_r.y + ep + (etlh - kh_h) / 2,
                            &kh_el,
                            9.5,
                            scale,
                            FontRole::UiRegular,
                            pal.text_dim,
                        );
                    }

                    let row1_y = ed_r.y + ep + etlh + sc(8);
                    let sw_sz = sc(34);
                    draw::fill_rounded_rect(surf, left_x, row1_y, sw_sz, sw_sz, sc(7), hex(&cur_hex));
                    draw::stroke_rounded_rect(
                        surf,
                        left_x,
                        row1_y,
                        sw_sz,
                        sw_sz,
                        sc(7),
                        b1,
                        modern_palette::swatch_edge(hex(&cur_hex), pal.box_border),
                    );

                    let hex_r = Rect::new(
                        left_x + sw_sz + sc(8),
                        row1_y + sc(4),
                        (left_w - sw_sz - sc(8)).max(sc(80)),
                        sc(26),
                    );
                    let focused = self.active_field == ActiveField::ModernSlotHex(sel_key.clone());
                    let disp = if focused {
                        self.field_buf.clone()
                    } else {
                        cur_hex.clone()
                    };
                    self.draw_text_field_clipped(
                        surf,
                        text,
                        pal,
                        scale,
                        hex_r,
                        main_r,
                        &disp,
                        "#rrggbb",
                        !ro,
                        focused,
                        HitTarget::ModernSlotHex(sel_key.clone()),
                    );

                    // Bottom left action pills: Reset slot + Done
                    let act_y = ed_r.y + ed_r.h - ep - sc(24);
                    let can_reset = !ro
                        && (sel_key == "accent" || self.live_custom_colors.contains_key(&sel_key));
                    let done_w = sc(58);
                    let rst_w = (left_w - done_w - sc(6)).max(sc(72));
                    self.draw_pill_button_clipped(
                        surf,
                        text,
                        pal,
                        scale,
                        Rect::new(left_x, act_y, rst_w, sc(24)),
                        main_r,
                        "Reset slot",
                        PillStyle::Secondary,
                        can_reset,
                        HitTarget::ModernSlotReset(sel_key.clone()),
                    );
                    self.draw_pill_button_clipped(
                        surf,
                        text,
                        pal,
                        scale,
                        Rect::new(left_x + rst_w + sc(6), act_y, done_w, sc(24)),
                        main_r,
                        "Done",
                        PillStyle::OutlineAccent,
                        true,
                        HitTarget::ModernSlotClose,
                    );

                    // Right column: 3 Anti-aliased HSL Gradient Sliders
                    let (h_deg, s_pct, l_pct) = hex_to_hsl(&cur_hex);
                    let sliders: [(&str, char, f32, f32, String); 3] = [
                        ("Hue", 'h', h_deg, 359.0, format!("{}°", h_deg.round() as i32)),
                        ("Sat", 's', s_pct, 100.0, format!("{}%", s_pct.round() as i32)),
                        ("Light", 'l', l_pct, 100.0, format!("{}%", l_pct.round() as i32)),
                    ];
                    let lbl_w = sc(38);
                    let val_w = sc(36);
                    let mut sy = ed_r.y + ep + sc(6);
                    let row_step = sc(32);
                    let (_, _, s_lh) = text.line_metrics(10.5, scale, FontRole::UiRegular);
                    for (sl_lbl, ch, val, max_v, readout) in sliders {
                        let sl_r = Rect::new(
                            right_x + lbl_w,
                            sy,
                            (right_w - lbl_w - val_w - sc(6)).max(sc(60)),
                            sc(22),
                        );
                        draw_txt(
                            surf,
                            text,
                            right_x,
                            sy + (sc(22) - s_lh) / 2,
                            sl_lbl,
                            10.5,
                            scale,
                            FontRole::UiRegular,
                            if !ro { pal.text_dim } else { pal.text_disabled },
                        );
                        let track_h = sc(7);
                        let track_y = sl_r.y + (sl_r.h - track_h) / 2;
                        draw::fill_hsl_slider_track(
                            surf,
                            sl_r.x,
                            track_y,
                            sl_r.w,
                            track_h,
                            ch,
                            h_deg,
                            s_pct,
                            l_pct,
                            !ro,
                            pal.line,
                        );
                        let frac = (val / max_v).clamp(0.0, 1.0);
                        let kr = sc(6) as f32;
                        let kx = sl_r.x as f32 + kr + (sl_r.w as f32 - kr * 2.0).max(0.0) * frac;
                        let ky = sl_r.y as f32 + sl_r.h as f32 * 0.5;
                        draw::fill_circle(
                            surf,
                            kx,
                            ky,
                            kr,
                            if !ro { (255, 255, 255) } else { pal.text_disabled },
                        );
                        draw::stroke_circle(
                            surf,
                            kx,
                            ky,
                            kr,
                            (1.5 * scale).max(1.5),
                            if !ro { pal.accent } else { pal.border },
                        );
                        draw_txt(
                            surf,
                            text,
                            sl_r.x + sl_r.w + sc(6),
                            sy + (sc(22) - s_lh) / 2,
                            &readout,
                            10.0,
                            scale,
                            FontRole::UiRegular,
                            pal.text_dim,
                        );
                        self.push_hit_clipped(
                            sl_r,
                            main_r,
                            HitTarget::ModernSlotSlider(sel_key.clone(), ch),
                            !ro,
                        );
                        sy += row_step;
                    }
                }
            }
        }

        cy + cc_total_h + sc(16)
    }

    // -----------------------------------------------------------------------
    // Page 2: Desktop & Bar (Modernized Live Editor)
    // -----------------------------------------------------------------------
    fn render_live_page(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &Palette,
        scale: f32,
        area: Rect,
    ) {
        let sc = |v: i32| -> i32 { (v as f32 * scale).round() as i32 };
        let b1 = (1.0 * scale).round().max(1.0) as i32;
        let pad = sc(12);
        let ro = self.gate_text.is_some();

        // 1. Top Control Card: Overlay Toggle Pills + Live Sync Switch
        let top_h = sc(40);
        let top_r = Rect::new(area.x + pad, area.y + pad, area.w - pad * 2, top_h);
        draw::fill_rounded_rect(surf, top_r.x, top_r.y, top_r.w, top_r.h, sc(9), pal.panel);
        draw::stroke_rounded_rect(surf, top_r.x, top_r.y, top_r.w, top_r.h, sc(9), b1, pal.border);

        let (_, _, olh) = text.line_metrics(11.0, scale, FontRole::UiRegular);
        let mut ox = top_r.x + sc(12);
        let lbl_ov = "Overlays:";
        draw_txt(
            surf,
            text,
            ox,
            top_r.y + (top_h - olh) / 2,
            lbl_ov,
            11.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        ox += text.measure_width(lbl_ov, 11.0, scale, FontRole::UiRegular) + sc(10);

        let overlays = [
            ("Start menu", self.canvas.show_start, HitTarget::LiveCheckStart),
            ("Notifications", self.canvas.show_notes, HitTarget::LiveCheckNotes),
            ("Task switcher", self.canvas.show_alttab, HitTarget::LiveCheckAlttab),
        ];
        let chip_h = sc(26);
        let chip_y = top_r.y + (top_h - chip_h) / 2;
        for (lbl, active, tgt) in overlays {
            let tw = text.measure_width(lbl, 11.0, scale, FontRole::UiRegular);
            let cw = tw + sc(26);
            let cr = Rect::new(ox, chip_y, cw, chip_h);
            let hov = self.hover.as_ref() == Some(&tgt);
            let bg = if active {
                pal.accent_soft
            } else if hov {
                pal.hover
            } else {
                pal.panel_elevated
            };
            let bd = if active { pal.accent } else { pal.line };
            draw::fill_pill(surf, cr.x, cr.y, cr.w, cr.h, bg);
            draw::stroke_pill(surf, cr.x, cr.y, cr.w, cr.h, b1, bd);
            draw::fill_circle(
                surf,
                (cr.x + sc(10)) as f32,
                (cr.y + cr.h / 2) as f32,
                sc(3) as f32,
                if active { pal.accent } else { pal.text_faint },
            );
            draw_txt(
                surf,
                text,
                cr.x + sc(18),
                cr.y + (cr.h - olh) / 2,
                lbl,
                11.0,
                scale,
                if active { FontRole::UiBold } else { FontRole::UiRegular },
                if active { pal.accent } else { pal.text },
            );
            self.hits.push(HitBox {
                rect: cr,
                target: tgt,
                enabled: true,
            });
            ox += cw + sc(8);
        }

        // Right-aligned Live Sync toggle switch
        let live_lbl = "Live sync to desktop";
        let live_tw = text.measure_width(live_lbl, 11.5, scale, FontRole::UiRegular);
        let sw_w = sc(38);
        let sw_h = sc(20);
        let sw_total = live_tw + sc(10) + sw_w;
        let sw_x = top_r.x + top_r.w - sc(12) - sw_total;
        let (_, _, llh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
        draw_txt(
            surf,
            text,
            sw_x,
            top_r.y + (top_h - llh) / 2,
            live_lbl,
            11.5,
            scale,
            FontRole::UiRegular,
            if !ro { pal.text } else { pal.text_disabled },
        );
        self.draw_toggle_switch(
            surf,
            pal,
            scale,
            Rect::new(sw_x + live_tw + sc(10), top_r.y + (top_h - sw_h) / 2, sw_w, sw_h),
            self.live_sync_on,
            !ro,
            HitTarget::LiveCheckSync,
        );

        // 2. Bottom Action Bar Card
        let bot_h = sc(44);
        let bot_r = Rect::new(area.x + pad, area.y + area.h - pad - bot_h, area.w - pad * 2, bot_h);
        draw::fill_rounded_rect(surf, bot_r.x, bot_r.y, bot_r.w, bot_r.h, sc(9), pal.panel);
        draw::stroke_rounded_rect(surf, bot_r.x, bot_r.y, bot_r.w, bot_r.h, sc(9), b1, pal.border);

        // 3. Main Split: Canvas Card (Left) | Property Inspector Card (Right)
        let mid_y = top_r.y + top_r.h + sc(10);
        let mid_h = (bot_r.y - mid_y - sc(10)).max(sc(180));
        let side_w = ((area.w - pad * 2) * 37 / 100).clamp(sc(310), sc(420));
        let canvas_card_w = (area.w - pad * 2 - side_w - sc(12)).max(sc(300));
        let canvas_card = Rect::new(area.x + pad, mid_y, canvas_card_w, mid_h);
        let side_card = Rect::new(canvas_card.x + canvas_card.w + sc(12), mid_y, side_w, mid_h);

        // Canvas Card frame + Quick Element Selector Pill Bar
        draw::fill_rounded_rect(
            surf,
            canvas_card.x,
            canvas_card.y,
            canvas_card.w,
            canvas_card.h,
            sc(10),
            pal.panel,
        );
        draw::stroke_rounded_rect(
            surf,
            canvas_card.x,
            canvas_card.y,
            canvas_card.w,
            canvas_card.h,
            sc(10),
            b1,
            pal.border,
        );

        let qbar_h = sc(34);
        let quick_els: &[(&str, &str)] = &[
            ("title", "Title bar"),
            ("taskbar", "Taskbar"),
            ("taskbuttons", "Buttons"),
            ("border", "Border"),
            ("startmenu", "Start"),
            ("notes", "Notifications"),
            ("desktopicons", "Icons"),
            ("wallpaper", "Wallpaper"),
        ];
        let mut qx = canvas_card.x + sc(10);
        let qy = canvas_card.y + sc(6);
        let qph = sc(22);
        let is_active = |eid: &str| {
            self.canvas.selected == eid
                || (eid == "title" && (self.canvas.selected == "titletext" || self.canvas.selected == "close"))
        };
        // In a narrow window the last tabs (Wallpaper) used to vanish: tighten the padding,
        // then the font, until the whole row fits.
        let q_avail = canvas_card.x + canvas_card.w - sc(8) - qx;
        let mut q_fit = (10.5_f32, sc(16), sc(5));
        'fit: for size in [10.5_f32, 10.0, 9.5] {
            let widths: Vec<i32> = quick_els
                .iter()
                .map(|&(eid, l)| {
                    let role = if is_active(eid) { FontRole::UiBold } else { FontRole::UiRegular };
                    text.measure_width(l, size, scale, role)
                })
                .collect();
            for (pad, gap) in [(sc(16), sc(5)), (sc(12), sc(4)), (sc(8), sc(3))] {
                q_fit = (size, pad, gap);
                if pill_row_width(&widths, pad, gap) <= q_avail {
                    break 'fit;
                }
            }
        }
        let (q_size, q_pad, q_gap) = q_fit;
        let (_, _, qlh) = text.line_metrics(q_size, scale, FontRole::UiRegular);
        for &(eid, elbl) in quick_els {
            let active = is_active(eid);
            let tw = text.measure_width(elbl, q_size, scale, if active { FontRole::UiBold } else { FontRole::UiRegular });
            let pw = tw + q_pad;
            if qx + pw > canvas_card.x + canvas_card.w - sc(8) {
                break;
            }
            let pr = Rect::new(qx, qy, pw, qph);
            let tgt = HitTarget::LiveSelectElement(eid.to_string());
            let hov = self.hover.as_ref() == Some(&tgt);
            if active {
                draw::fill_pill(surf, pr.x, pr.y, pr.w, pr.h, pal.accent);
            } else if hov {
                draw::fill_pill(surf, pr.x, pr.y, pr.w, pr.h, pal.hover);
            } else {
                draw::fill_pill(surf, pr.x, pr.y, pr.w, pr.h, pal.panel_elevated);
            }
            draw_txt(
                surf,
                text,
                pr.x + q_pad / 2,
                pr.y + (pr.h - qlh) / 2,
                elbl,
                q_size,
                scale,
                if active { FontRole::UiBold } else { FontRole::UiRegular },
                if active { pal.accent_ink } else { pal.text_dim },
            );
            self.hits.push(HitBox {
                rect: pr,
                target: tgt,
                enabled: true,
            });
            qx += pw + q_gap;
        }
        surf.fill_rect(
            canvas_card.x + b1,
            canvas_card.y + qbar_h,
            canvas_card.w - b1 * 2,
            b1,
            pal.line,
        );

        let canvas_r = Rect::new(
            canvas_card.x + sc(10),
            canvas_card.y + qbar_h + sc(10),
            (canvas_card.w - sc(20)).max(sc(100)),
            (canvas_card.h - qbar_h - sc(20)).max(sc(100)),
        );
        self.canvas.render(
            surf,
            text,
            &self.scene,
            (canvas_r.x, canvas_r.y, canvas_r.w, canvas_r.h),
            pal.panel_elevated,
        );
        self.hits.push(HitBox {
            rect: canvas_r,
            target: HitTarget::LiveCanvas,
            enabled: true,
        });

        // --- Right Elevated Property Inspector Card ---
        draw::fill_rounded_rect(surf, side_card.x, side_card.y, side_card.w, side_card.h, sc(10), pal.panel);
        draw::stroke_rounded_rect(surf, side_card.x, side_card.y, side_card.w, side_card.h, sc(10), b1, pal.border);

        let sp = sc(14);
        let sx = side_card.x + sp;
        let sw_in = (side_card.w - sp * 2).max(sc(140));
        let mut sy = side_card.y + sp;

        let spec = scene::element_spec(&self.canvas.selected);
        let (_, _, st_lh) = text.line_metrics(13.5, scale, FontRole::UiBold);
        draw_txt(
            surf,
            text,
            sx,
            sy,
            spec.title,
            13.5,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        let pend = self.scene.pending_count();
        if pend > 0 {
            let plbl = format!("{pend} unsaved");
            let pw = text.measure_width(&plbl, 9.5, scale, FontRole::UiBold) + sc(14);
            let pr = Rect::new(sx + sw_in - pw, sy + sc(1), pw, sc(18));
            draw::fill_pill(surf, pr.x, pr.y, pr.w, pr.h, pal.accent_soft);
            let (_, _, plh) = text.line_metrics(9.5, scale, FontRole::UiBold);
            draw_txt(
                surf,
                text,
                pr.x + sc(7),
                pr.y + (pr.h - plh) / 2,
                &plbl,
                9.5,
                scale,
                FontRole::UiBold,
                pal.accent,
            );
        }
        sy += st_lh + sc(6);

        let mut notes: Vec<String> = Vec::new();
        for p in &spec.props {
            if !self.scene.editable(p.part) {
                let why = self
                    .scene
                    .readable
                    .get(p.part)
                    .and_then(|r| r.as_ref().err())
                    .map(|s| s.as_str())
                    .unwrap_or("not installed");
                let msg = format!("{}: {why}", presets::part_title(p.part));
                if !notes.contains(&msg) {
                    notes.push(msg);
                }
            }
        }
        if ro {
            notes.push("Preview only in automation session.".into());
        }
        if !notes.is_empty() {
            // Each note is its own sentence ("Window frames: not installed. Preview only ...").
            let ntxt = notes
                .iter()
                .map(|n| if n.ends_with(['.', '!', '?']) { n.clone() } else { format!("{n}.") })
                .collect::<Vec<_>>()
                .join(" ");
            let lines = draw_wrapped_text(
                surf,
                text,
                sx,
                sy,
                sw_in,
                2,
                &ntxt,
                10.5,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            sy += lines * sc(15) + sc(6);
        }
        surf.fill_rect(sx, sy, sw_in, b1, pal.line);
        sy += sc(10);

        let insp_r = Rect::new(sx, sy, sw_in, (side_card.y + side_card.h - sp - sy).max(sc(60)));
        self.scroll_regions.push((insp_r, "inspector"));

        let mut py = insp_r.y - self.inspector_scroll;
        let (_, _, lh) = text.line_metrics(11.5, scale, FontRole::UiRegular);

        for prop in &spec.props {
            let editable = self.scene.editable(prop.part);
            let val = self.scene.get(prop.part, prop.key);

            match &prop.kind {
                PropKind::Bool => {
                    // Modern horizontal toggle-switch row!
                    let row_r = Rect::new(insp_r.x, py, insp_r.w, sc(30));
                    if row_r.y >= insp_r.y && row_r.y + row_r.h <= insp_r.y + insp_r.h {
                        let tsw_w = sc(38);
                        let tsw_h = sc(20);
                        let lbl_el = text.elide_right(
                            prop.label,
                            (row_r.w - tsw_w - sc(10)).max(sc(40)),
                            11.5,
                            scale,
                            FontRole::UiRegular,
                        );
                        draw_txt(
                            surf,
                            text,
                            row_r.x,
                            row_r.y + (row_r.h - lh) / 2,
                            &lbl_el,
                            11.5,
                            scale,
                            FontRole::UiRegular,
                            if editable { pal.text } else { pal.text_disabled },
                        );
                        self.draw_toggle_switch(
                            surf,
                            pal,
                            scale,
                            Rect::new(
                                row_r.x + row_r.w - tsw_w,
                                row_r.y + (row_r.h - tsw_h) / 2,
                                tsw_w,
                                tsw_h,
                            ),
                            val.as_bool().unwrap_or(false),
                            editable,
                            HitTarget::PropBool(prop.part.into(), prop.key.into()),
                        );
                    }
                    py += sc(34);
                    continue;
                }
                _ => {
                    // Property label above control
                    if py >= insp_r.y && py + sc(18) <= insp_r.y + insp_r.h {
                        let el = text.elide_right(prop.label, insp_r.w, 11.0, scale, FontRole::UiRegular);
                        draw_txt(
                            surf,
                            text,
                            insp_r.x,
                            py,
                            &el,
                            11.0,
                            scale,
                            FontRole::UiRegular,
                            pal.text_dim,
                        );
                    }
                    py += sc(19);
                }
            }

            match &prop.kind {
                PropKind::Choice(choices) => {
                    let cr = Rect::new(insp_r.x, py, insp_r.w, sc(28));
                    if cr.y >= insp_r.y && cr.y + cr.h <= insp_r.y + insp_r.h {
                        let cur_s = val.as_str().unwrap_or("");
                        // Use sleek 1-click segmented pills when <= 3 short options!
                        if choices.len() <= 3 && choices.iter().all(|c| c.len() <= 10) {
                            draw::fill_rounded_rect(
                                surf,
                                cr.x,
                                cr.y,
                                cr.w,
                                cr.h,
                                sc(8),
                                pal.panel_elevated,
                            );
                            draw::stroke_rounded_rect(surf, cr.x, cr.y, cr.w, cr.h, sc(8), b1, pal.line);
                            let n = choices.len().max(1) as i32;
                            let seg_w = (cr.w - sc(4)) / n;
                            for (ci, &opt) in choices.iter().enumerate() {
                                let sr = Rect::new(
                                    cr.x + sc(2) + ci as i32 * seg_w,
                                    cr.y + sc(2),
                                    if ci as i32 == n - 1 {
                                        cr.x + cr.w - sc(2) - (cr.x + sc(2) + ci as i32 * seg_w)
                                    } else {
                                        seg_w
                                    },
                                    cr.h - sc(4),
                                );
                                let sel = cur_s == opt;
                                let tgt = HitTarget::PropChoiceValue(
                                    prop.part.into(),
                                    prop.key.into(),
                                    opt.into(),
                                );
                                let hov = editable && self.hover.as_ref() == Some(&tgt);
                                if sel {
                                    draw::fill_rounded_rect(
                                        surf,
                                        sr.x,
                                        sr.y,
                                        sr.w,
                                        sr.h,
                                        sc(6),
                                        if editable { pal.accent } else { pal.button_disabled },
                                    );
                                } else if hov {
                                    draw::fill_rounded_rect(surf, sr.x, sr.y, sr.w, sr.h, sc(6), pal.hover);
                                }
                                let role = if sel { FontRole::UiBold } else { FontRole::UiRegular };
                                let tw = text.measure_width(opt, 11.0, scale, role);
                                let (_, _, slh2) = text.line_metrics(11.0, scale, role);
                                draw_txt(
                                    surf,
                                    text,
                                    sr.x + (sr.w - tw) / 2,
                                    sr.y + (sr.h - slh2) / 2,
                                    opt,
                                    11.0,
                                    scale,
                                    role,
                                    if !editable {
                                        pal.text_disabled
                                    } else if sel {
                                        pal.accent_ink
                                    } else {
                                        pal.text
                                    },
                                );
                                self.push_hit_clipped(sr, insp_r, tgt, editable);
                            }
                        } else {
                            self.draw_combo_clipped(
                                surf,
                                text,
                                pal,
                                scale,
                                cr,
                                insp_r,
                                cur_s,
                                editable,
                                HitTarget::PropChoice(prop.part.into(), prop.key.into()),
                            );
                        }
                    }
                    py += sc(36);
                }
                PropKind::Int(_, _) => {
                    let sr = Rect::new(insp_r.x, py, insp_r.w, sc(28));
                    if sr.y >= insp_r.y && sr.y + sr.h <= insp_r.y + insp_r.h {
                        let num_s = if let Some(n) = val.as_i64() {
                            n.to_string()
                        } else {
                            val.as_str().unwrap_or("auto").to_string()
                        };
                        self.draw_spinbox(
                            surf,
                            text,
                            pal,
                            scale,
                            sr,
                            insp_r,
                            &num_s,
                            editable,
                            prop.part,
                            prop.key,
                        );
                    }
                    py += sc(36);
                }
                PropKind::Bool => {}
                PropKind::Colour => {
                    let hex_v = val.as_str().unwrap_or("#000000").to_string();
                    py += self.draw_colour_editor(
                        surf,
                        text,
                        pal,
                        scale,
                        insp_r,
                        py,
                        prop.part,
                        prop.key,
                        &hex_v,
                        editable,
                    );
                }
                PropKind::ColourOpt(extra) => {
                    let is_own = val.is_null();
                    let opt_r = Rect::new(insp_r.x, py, insp_r.w, sc(24));
                    if opt_r.y >= insp_r.y && opt_r.y + opt_r.h <= insp_r.y + insp_r.h {
                        let tsw_w = sc(34);
                        let tsw_h = sc(18);
                        draw_txt(
                            surf,
                            text,
                            opt_r.x,
                            opt_r.y + (opt_r.h - lh) / 2,
                            "Use theme's default colour",
                            11.0,
                            scale,
                            FontRole::UiRegular,
                            if editable { pal.text } else { pal.text_disabled },
                        );
                        self.draw_toggle_switch(
                            surf,
                            pal,
                            scale,
                            Rect::new(
                                opt_r.x + opt_r.w - tsw_w,
                                opt_r.y + (opt_r.h - tsw_h) / 2,
                                tsw_w,
                                tsw_h,
                            ),
                            is_own,
                            editable,
                            HitTarget::PropOwnColour(prop.part.into(), prop.key.into()),
                        );
                    }
                    py += sc(28);
                    let shown = if is_own {
                        self.scene.shown_colour(prop.part, extra)
                    } else {
                        val.as_str().unwrap_or("#000000").to_string()
                    };
                    py += self.draw_colour_editor(
                        surf,
                        text,
                        pal,
                        scale,
                        insp_r,
                        py,
                        prop.part,
                        prop.key,
                        &shown,
                        editable && !is_own,
                    );
                }
                PropKind::Font => {
                    let fr = Rect::new(insp_r.x, py, insp_r.w, sc(28));
                    if fr.y >= insp_r.y && fr.y + fr.h <= insp_r.y + insp_r.h {
                        let focused = self.active_field
                            == ActiveField::PropFont(prop.part.into(), prop.key.into());
                        let disp = if focused {
                            self.field_buf.clone()
                        } else {
                            val.as_str().unwrap_or("").to_string()
                        };
                        self.draw_text_field(
                            surf,
                            text,
                            pal,
                            scale,
                            fr,
                            &disp,
                            "",
                            editable,
                            focused,
                            HitTarget::PropFontField(prop.part.into(), prop.key.into()),
                        );
                    }
                    py += sc(36);
                }
                PropKind::File => {
                    let bw = sc(80);
                    let fr = Rect::new(insp_r.x, py, (insp_r.w - bw - sc(6)).max(sc(60)), sc(28));
                    let br = Rect::new(fr.x + fr.w + sc(6), py, bw, sc(28));
                    if fr.y >= insp_r.y && fr.y + fr.h <= insp_r.y + insp_r.h {
                        draw::fill_rounded_rect(surf, fr.x, fr.y, fr.w, fr.h, sc(7), pal.field);
                        draw::stroke_rounded_rect(surf, fr.x, fr.y, fr.w, fr.h, sc(7), b1, pal.field_border);
                        let path_s = val.as_str().unwrap_or("");
                        let el = text.elide_right(path_s, fr.w - sc(14), 11.0, scale, FontRole::UiRegular);
                        draw_txt(
                            surf,
                            text,
                            fr.x + sc(8),
                            fr.y + (fr.h - lh) / 2,
                            &el,
                            11.0,
                            scale,
                            FontRole::UiRegular,
                            pal.field_text,
                        );
                        self.draw_pill_button_clipped(
                            surf,
                            text,
                            pal,
                            scale,
                            br,
                            insp_r,
                            "Browse...",
                            PillStyle::Secondary,
                            editable && !ro,
                            HitTarget::PropBrowse(prop.part.into(), prop.key.into()),
                        );
                    }
                    py += sc(36);
                }
            }
        }
        self.note_scroll_extent("inspector", insp_r, py + sc(10), self.inspector_scroll);

        // Bottom Bar Buttons (Undo / Redo / Reload on left; Roll back / Save / Apply to desktop on right)
        let busy = self.live_syncing || self.live_loading;
        let has_pend = self.scene.pending_count() > 0;
        let has_bak = !presets::backups().is_empty();
        let bh = sc(28);
        let by = bot_r.y + (bot_r.h - bh) / 2;

        let left_btns: [(&str, bool, HitTarget); 3] = [
            ("Undo", !self.scene.undo_stack.is_empty(), HitTarget::LiveUndo),
            ("Redo", !self.scene.redo_stack.is_empty(), HitTarget::LiveRedo),
            ("Read again", !busy, HitTarget::LiveReload),
        ];
        let mut bx = bot_r.x + sc(10);
        for (lbl, en, tgt) in left_btns {
            let bw = (text.measure_width(lbl, 11.0, scale, FontRole::UiRegular) + sc(24)).max(sc(64));
            self.draw_pill_button(
                surf,
                text,
                pal,
                scale,
                Rect::new(bx, by, bw, bh),
                lbl,
                PillStyle::Secondary,
                en,
                tgt,
            );
            bx += bw + sc(6);
        }

        let apply_lbl = "Apply to desktop";
        let apply_w = text.measure_width(apply_lbl, 11.5, scale, FontRole::UiBold) + sc(28);
        let save_lbl = "Save as preset...";
        let save_w = text.measure_width(save_lbl, 11.0, scale, FontRole::UiRegular) + sc(24);
        let rb_lbl = "Roll back";
        let rb_w = text.measure_width(rb_lbl, 11.0, scale, FontRole::UiRegular) + sc(24);

        let rx_apply = bot_r.x + bot_r.w - sc(10) - apply_w;
        let rx_save = rx_apply - sc(8) - save_w;
        let rx_rb = rx_save - sc(8) - rb_w;

        if rx_rb > bx + sc(4) {
            self.draw_pill_button(
                surf,
                text,
                pal,
                scale,
                Rect::new(rx_rb, by, rb_w, bh),
                rb_lbl,
                PillStyle::Secondary,
                !ro && !busy && has_bak,
                HitTarget::LiveRollback,
            );
        }
        if rx_save > bx + sc(4) {
            self.draw_pill_button(
                surf,
                text,
                pal,
                scale,
                Rect::new(rx_save, by, save_w, bh),
                save_lbl,
                PillStyle::OutlineAccent,
                !ro && self.live_loaded,
                HitTarget::LiveSavePreset,
            );
        }
        self.draw_pill_button(
            surf,
            text,
            pal,
            scale,
            Rect::new(rx_apply, by, apply_w, bh),
            apply_lbl,
            PillStyle::Primary,
            !ro && !busy && has_pend,
            HitTarget::LiveApply,
        );
    }

    // -----------------------------------------------------------------------
    // Page 3: Icons (Modernized 3-Pane Icon Browser & Customizer)
    // -----------------------------------------------------------------------
    fn render_icons_page(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons: &mut IconLoader,
        pal: &Palette,
        scale: f32,
        area: Rect,
    ) {
        let sc = |v: i32| -> i32 { (v as f32 * scale).round() as i32 };
        let b1 = (1.0 * scale).round().max(1.0) as i32;
        let ui_px = 11.5_f32;
        let (_, _, lh) = text.line_metrics(ui_px, scale, FontRole::UiRegular);

        let left_w = sc(218).min(area.w / 4);
        let right_w = sc(380).min(area.w * 34 / 100);
        let mid_w = (area.w - left_w - right_w).max(sc(220));

        let left_r = Rect::new(area.x, area.y, left_w, area.h);
        let mid_r = Rect::new(area.x + left_w, area.y, mid_w, area.h);
        let right_r = Rect::new(mid_r.x + mid_r.w, area.y, right_w, area.h);

        // --- LEFT SIDEBAR: Modern Category Pill Navigation ---
        surf.fill_rect(left_r.x, left_r.y, left_r.w, left_r.h, pal.side);
        surf.fill_rect(left_r.x + left_r.w - b1, left_r.y, b1, left_r.h, pal.line);
        self.scroll_regions.push((left_r, "area_tree"));

        let vis_all = self.all_visible_for_tree();
        let mut area_counts: HashMap<String, usize> = HashMap::new();
        let mut app_counts: HashMap<(String, String), usize> = HashMap::new();
        for s in &vis_all {
            *area_counts.entry(s.area.clone()).or_insert(0) += 1;
            *app_counts.entry((s.area.clone(), s.app.clone())).or_insert(0) += 1;
        }
        let total_vis = vis_all.len();
        let tree_areas: Vec<(String, String, Vec<(String, String)>)> = self
            .catalog
            .areas()
            .into_iter()
            .map(|(k, t, srcs)| {
                let kids = srcs
                    .into_iter()
                    .map(|s| (s.app.clone(), s.title.clone()))
                    .collect();
                (k.to_string(), t.to_string(), kids)
            })
            .collect();

        let row_h = sc(30);
        let mut ty = left_r.y + sc(10) - self.tree_scroll;
        if ty >= left_r.y && ty + sc(16) <= left_r.y + left_r.h {
            draw_txt(
                surf,
                text,
                left_r.x + sc(14),
                ty,
                "CATEGORIES",
                9.5,
                scale,
                FontRole::UiBold,
                pal.text_faint,
            );
        }
        ty += sc(20);

        // Root item: All icons
        let root_r = Rect::new(left_r.x + sc(8), ty, left_r.w - sc(16) - b1, row_h - sc(2));
        let root_sel = self.selected_area.is_none() && self.selected_app.is_none();
        let root_hov = self.hover.as_ref() == Some(&HitTarget::AreaRow(None, None));
        if root_r.y >= left_r.y && root_r.y + root_r.h <= left_r.y + left_r.h {
            if root_sel {
                draw::fill_rounded_rect(surf, root_r.x, root_r.y, root_r.w, root_r.h, sc(7), pal.tile_sel);
                draw::fill_rounded_rect(surf, root_r.x + sc(2), root_r.y + sc(5), sc(3), root_r.h - sc(10), sc(2), pal.accent);
            } else if root_hov {
                draw::fill_rounded_rect(surf, root_r.x, root_r.y, root_r.w, root_r.h, sc(7), pal.hover);
            }
            draw_txt(
                surf,
                text,
                root_r.x + sc(12),
                root_r.y + (root_r.h - lh) / 2,
                "All icons",
                ui_px,
                scale,
                if root_sel { FontRole::UiBold } else { FontRole::UiRegular },
                pal.text,
            );
            draw_count_badge(surf, text, pal, scale, root_r, total_vis, root_sel);
            self.push_hit_clipped(root_r, left_r, HitTarget::AreaRow(None, None), true);
        }
        ty += row_h;

        for (akey, atitle, kids) in &tree_areas {
            let ac = area_counts.get(akey).copied().unwrap_or(0);
            if !self.dev && ac == 0 {
                continue;
            }
            let has_kids = kids.len() > 1 || akey == "other";
            let exp = self.expanded_areas.contains(akey);
            let ar = Rect::new(left_r.x + sc(8), ty, left_r.w - sc(16) - b1, row_h - sc(2));
            let sel = self.selected_area.as_deref() == Some(akey.as_str()) && self.selected_app.is_none();
            let tgt = HitTarget::AreaRow(Some(akey.clone()), None);
            let hov = self.hover.as_ref() == Some(&tgt);
            if ar.y >= left_r.y && ar.y + ar.h <= left_r.y + left_r.h {
                if sel {
                    draw::fill_rounded_rect(surf, ar.x, ar.y, ar.w, ar.h, sc(7), pal.tile_sel);
                    draw::fill_rounded_rect(surf, ar.x + sc(2), ar.y + sc(5), sc(3), ar.h - sc(10), sc(2), pal.accent);
                } else if hov {
                    draw::fill_rounded_rect(surf, ar.x, ar.y, ar.w, ar.h, sc(7), pal.hover);
                }
                if has_kids {
                    let tri_r = Rect::new(ar.x + sc(4), ar.y, sc(18), ar.h);
                    draw_txt(
                        surf,
                        text,
                        tri_r.x + sc(4),
                        ar.y + (ar.h - lh) / 2,
                        if exp { "▾" } else { "▸" },
                        10.5,
                        scale,
                        FontRole::UiRegular,
                        pal.text_dim,
                    );
                    self.push_hit_clipped(tri_r, left_r, HitTarget::AreaExpand(akey.clone()), true);
                }
                let role = if sel { FontRole::UiBold } else { FontRole::UiRegular };
                let lbl = text.elide_right(atitle, (ar.w - sc(56)).max(sc(40)), ui_px, scale, role);
                draw_txt(
                    surf,
                    text,
                    ar.x + sc(22),
                    ar.y + (ar.h - lh) / 2,
                    &lbl,
                    ui_px,
                    scale,
                    role,
                    pal.text,
                );
                draw_count_badge(surf, text, pal, scale, ar, ac, sel);
                self.push_hit_clipped(
                    Rect::new(ar.x + sc(20), ar.y, ar.w - sc(20), ar.h),
                    left_r,
                    tgt,
                    true,
                );
            }
            ty += row_h;

            if has_kids && exp {
                for (app_id, app_t) in kids {
                    let c = app_counts.get(&(akey.clone(), app_id.clone())).copied().unwrap_or(0);
                    if !self.dev && c == 0 {
                        continue;
                    }
                    let kr = Rect::new(left_r.x + sc(16), ty, left_r.w - sc(24) - b1, row_h - sc(4));
                    let ksel = self.selected_area.as_deref() == Some(akey.as_str())
                        && self.selected_app.as_deref() == Some(app_id.as_str());
                    let ktgt = HitTarget::AreaRow(Some(akey.clone()), Some(app_id.clone()));
                    let khov = self.hover.as_ref() == Some(&ktgt);
                    if kr.y >= left_r.y && kr.y + kr.h <= left_r.y + left_r.h {
                        if ksel {
                            draw::fill_rounded_rect(surf, kr.x, kr.y, kr.w, kr.h, sc(6), pal.tile_sel);
                        } else if khov {
                            draw::fill_rounded_rect(surf, kr.x, kr.y, kr.w, kr.h, sc(6), pal.hover);
                        }
                        let role = if ksel { FontRole::UiBold } else { FontRole::UiRegular };
                        let lbl = text.elide_right(app_t, (kr.w - sc(44)).max(sc(30)), 11.0, scale, role);
                        draw_txt(
                            surf,
                            text,
                            kr.x + sc(12),
                            kr.y + (kr.h - lh) / 2,
                            &lbl,
                            11.0,
                            scale,
                            role,
                            if ksel { pal.text } else { pal.text_dim },
                        );
                        draw_count_badge(surf, text, pal, scale, kr, c, ksel);
                        self.push_hit_clipped(kr, left_r, ktgt, true);
                    }
                    ty += row_h - sc(2);
                }
            }
        }
        self.note_scroll_extent("area_tree", left_r, ty + sc(10), self.tree_scroll);

        // --- CENTER: Search Pill + Segmented Filter + Elevated Icon Grid ---
        let mpad = sc(12);
        let flt_w = if self.dev { sc(150) } else { sc(136) };
        let search_r = Rect::new(
            mid_r.x + mpad,
            mid_r.y + mpad,
            (mid_r.w - mpad * 2 - flt_w - sc(8)).max(sc(100)),
            sc(30),
        );
        let search_focused = self.active_field == ActiveField::IconSearch;
        let search_disp = if search_focused {
            self.field_buf.clone()
        } else {
            self.search_text.clone()
        };
        // Rounded search bar with vector magnifying glass
        draw::fill_pill(surf, search_r.x, search_r.y, search_r.w, search_r.h, pal.field);
        draw::stroke_pill(
            surf,
            search_r.x,
            search_r.y,
            search_r.w,
            search_r.h,
            if search_focused { (b1 * 2).max(2) } else { b1 },
            if search_focused { pal.field_border_focus } else { pal.field_border },
        );
        let mag_sz = sc(14);
        draw::draw_search_icon(
            surf,
            search_r.x + sc(10),
            search_r.y + (search_r.h - mag_sz) / 2,
            mag_sz,
            pal.text_dim,
        );
        let s_show = if search_disp.is_empty() && !search_focused {
            "Search icons (name, place, app)..."
        } else {
            &search_disp
        };
        let s_fg = if search_disp.is_empty() && !search_focused {
            pal.text_dim
        } else {
            pal.field_text
        };
        let s_avail = (search_r.w - sc(50)).max(sc(20));
        let s_el = text.elide_right(s_show, s_avail, 11.5, scale, FontRole::UiRegular);
        draw_txt(
            surf,
            text,
            search_r.x + sc(28),
            search_r.y + (search_r.h - lh) / 2,
            &s_el,
            11.5,
            scale,
            FontRole::UiRegular,
            s_fg,
        );
        if search_focused {
            let cw = text.measure_width(&s_el, 11.5, scale, FontRole::UiRegular);
            surf.fill_rect(
                search_r.x + sc(28) + cw + 1,
                search_r.y + sc(6),
                b1.max(2),
                search_r.h - sc(12),
                pal.accent,
            );
        }
        self.hits.push(HitBox {
            rect: search_r,
            target: HitTarget::IconSearch,
            enabled: true,
        });
        if !search_disp.is_empty() {
            let clr = Rect::new(search_r.x + search_r.w - sc(26), search_r.y + sc(4), sc(20), sc(22));
            let xw = text.measure_width("×", 12.0, scale, FontRole::UiRegular);
            draw_txt(
                surf,
                text,
                clr.x + (clr.w - xw) / 2,
                clr.y + (clr.h - lh) / 2,
                "×",
                12.0,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            self.hits.push(HitBox {
                rect: clr,
                target: HitTarget::IconSearchClear,
                enabled: true,
            });
        }

        // Filter control: Segmented All / Custom pills in user mode, Combo in --dev mode
        let flt_r = Rect::new(search_r.x + search_r.w + sc(8), mid_r.y + mpad, flt_w, sc(30));
        if self.dev {
            let flt_label = catalog::filter_text(&self.filter);
            self.draw_combo(surf, text, pal, scale, flt_r, flt_label, true, HitTarget::IconFilterCombo);
        } else {
            draw::fill_pill(surf, flt_r.x, flt_r.y, flt_r.w, flt_r.h, pal.panel_elevated);
            draw::stroke_pill(surf, flt_r.x, flt_r.y, flt_r.w, flt_r.h, b1, pal.line);
            let half = (flt_r.w - sc(6)) / 2;
            for (fi, (fk, flbl)) in [("all", "All"), ("user", "Custom")].iter().enumerate() {
                let sr = Rect::new(
                    flt_r.x + sc(3) + fi as i32 * half,
                    flt_r.y + sc(3),
                    half,
                    flt_r.h - sc(6),
                );
                let sel = self.filter == *fk;
                let tgt = HitTarget::IconFilterSet((*fk).to_string());
                let hov = self.hover.as_ref() == Some(&tgt);
                if sel {
                    draw::fill_pill(surf, sr.x, sr.y, sr.w, sr.h, pal.accent);
                } else if hov {
                    draw::fill_pill(surf, sr.x, sr.y, sr.w, sr.h, pal.hover);
                }
                let role = if sel { FontRole::UiBold } else { FontRole::UiRegular };
                let tw = text.measure_width(flbl, 10.5, scale, role);
                let (_, _, flh) = text.line_metrics(10.5, scale, role);
                draw_txt(
                    surf,
                    text,
                    sr.x + (sr.w - tw) / 2,
                    sr.y + (sr.h - flh) / 2,
                    flbl,
                    10.5,
                    scale,
                    role,
                    if sel { pal.accent_ink } else { pal.text_dim },
                );
                self.hits.push(HitBox {
                    rect: sr,
                    target: tgt,
                    enabled: true,
                });
            }
        }

        let shown_slots: Vec<catalog::Slot> = self.visible_slots().into_iter().cloned().collect();
        let counts = self.catalog.counts(&self.choices);
        let cnt_text = if self.dev {
            let un = counts.get("current").copied().unwrap_or(0)
                + counts.get("thirdparty").copied().unwrap_or(0)
                + counts.get("fallback").copied().unwrap_or(0)
                + counts.get("none").copied().unwrap_or(0);
            format!(
                "{} shown · {} total ({} custom, {} unassigned, {} stand-in)",
                shown_slots.len(),
                counts.get("slots").copied().unwrap_or(0),
                counts.get("user").copied().unwrap_or(0),
                un,
                counts.get("fallback").copied().unwrap_or(0),
            )
        } else {
            format!(
                "{} icons shown · {} customized",
                shown_slots.len(),
                counts.get("user").copied().unwrap_or(0)
            )
        };
        let cnt_y = search_r.y + search_r.h + sc(8);
        let cnt_el = text.elide_right(&cnt_text, mid_r.w - mpad * 2, 11.0, scale, FontRole::UiRegular);
        draw_txt(
            surf,
            text,
            mid_r.x + mpad,
            cnt_y,
            &cnt_el,
            11.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );

        let grid_y = cnt_y + lh + sc(6);
        let grid_r = Rect::new(
            mid_r.x + mpad,
            grid_y,
            mid_r.w - mpad * 2,
            (mid_r.y + mid_r.h - grid_y - sc(6)).max(sc(60)),
        );
        self.scroll_regions.push((grid_r, "icon_grid"));

        let min_tile_w = sc(114);
        let tgap = sc(8);
        let cols = ((grid_r.w + tgap) / (min_tile_w + tgap)).max(1) as usize;
        let tile_w = (grid_r.w - tgap * (cols as i32 - 1)) / cols as i32;
        let tile_h = sc(96);
        let pic_px = sc(32);

        // Tiles scrolled half out of the viewport must not paint over the search bar / count
        // line above the grid or the margin below it: keep those bands and put them back.
        let keep_above = draw::SavedBand::save(surf, mid_r.x, mid_r.y, mid_r.w, grid_r.y - mid_r.y);
        let below_y = grid_r.y + grid_r.h;
        let keep_below =
            draw::SavedBand::save(surf, mid_r.x, below_y, mid_r.w, mid_r.y + mid_r.h - below_y);

        for (i, slot) in shown_slots.iter().enumerate() {
            let col = i % cols;
            let row = i / cols;
            let tx = grid_r.x + (col as i32) * (tile_w + tgap);
            let ty = grid_r.y + (row as i32) * (tile_h + tgap) - self.grid_scroll;
            if ty + tile_h <= grid_r.y || ty >= grid_r.y + grid_r.h {
                continue;
            }
            let tr = Rect::new(tx, ty, tile_w, tile_h);
            let sel = self.selected_slot.as_deref() == Some(slot.id.as_str());
            let hov = self.hover.as_ref() == Some(&HitTarget::IconTile(slot.id.clone()));
            let bg = if sel {
                pal.tile_sel
            } else if hov {
                pal.tile_hover
            } else {
                pal.panel
            };
            draw::fill_rounded_rect(surf, tr.x, tr.y, tr.w, tr.h, sc(9), bg);
            draw::stroke_rounded_rect(
                surf,
                tr.x,
                tr.y,
                tr.w,
                tr.h,
                sc(9),
                if sel { (b1 * 2).max(2) } else { b1 },
                if sel { pal.accent } else if hov { pal.field_border } else { pal.border },
            );

            let ix = tr.x + (tr.w - pic_px) / 2;
            let iy = tr.y + sc(14);
            if let Some(pix) = resolve_slot_pixmap(slot, &self.choices, icons, pic_px as u32, pal.text) {
                surf.blit_icon(ix, iy, &pix);
                self.tiles_painted += 1;
            } else {
                draw_fallback_symbol(surf, ix, iy, pic_px, slot, pal.text, pal.text_faint);
            }

            let st = slot.state(&self.choices);
            if st == "user" {
                draw::fill_circle(
                    surf,
                    (tr.x + tr.w - sc(10)) as f32,
                    (tr.y + sc(10)) as f32,
                    sc(4) as f32,
                    pal.user,
                );
            } else if self.dev {
                draw::fill_circle(
                    surf,
                    (tr.x + tr.w - sc(10)) as f32,
                    (tr.y + sc(10)) as f32,
                    sc(3) as f32,
                    pal.state_color(st),
                );
            }

            let name = if self.dev {
                slot.id
                    .split_once('.')
                    .map(|(_, t)| t.to_string())
                    .unwrap_or_else(|| slot.id.clone())
            } else {
                slot.friendly_name()
            };
            let n_role = if sel { FontRole::UiBold } else { FontRole::UiRegular };
            let n_el = text.elide_right(&name, tr.w - sc(12), 10.5, scale, n_role);
            let nw = text.measure_width(&n_el, 10.5, scale, n_role);
            draw_txt(
                surf,
                text,
                tr.x + (tr.w - nw) / 2,
                iy + pic_px + sc(8),
                &n_el,
                10.5,
                scale,
                n_role,
                pal.text,
            );
            let a_el = text.elide_right(&slot.app_title, tr.w - sc(12), 9.5, scale, FontRole::UiRegular);
            let aw = text.measure_width(&a_el, 9.5, scale, FontRole::UiRegular);
            draw_txt(
                surf,
                text,
                tr.x + (tr.w - aw) / 2,
                iy + pic_px + sc(24),
                &a_el,
                9.5,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            self.push_hit_clipped(tr, grid_r, HitTarget::IconTile(slot.id.clone()), true);
        }
        keep_above.restore(surf);
        keep_below.restore(surf);
        let grid_rows = (shown_slots.len() as i32 + cols as i32 - 1) / cols as i32;
        let grid_content_h = (grid_rows * (tile_h + tgap) - tgap).max(0);
        self.note_scroll_extent("icon_grid", grid_r, grid_r.y + grid_content_h - self.grid_scroll, self.grid_scroll);

        // --- RIGHT: Modern Icon Detail Inspector ---
        surf.fill_rect(right_r.x, right_r.y, right_r.w, right_r.h, pal.panel);
        surf.fill_rect(right_r.x, right_r.y, b1, right_r.h, pal.line);
        self.scroll_regions.push((right_r, "icon_detail"));

        let dpad = sc(16);
        let dx = right_r.x + dpad;
        let dw = (right_r.w - dpad * 2).max(sc(140));
        let mut dy = right_r.y + sc(16) - self.detail_scroll;

        let slot_opt = self
            .selected_slot
            .as_deref()
            .and_then(|sid| self.catalog.get(sid))
            .cloned();

        let Some(slot) = slot_opt else {
            draw_txt(
                surf,
                text,
                dx,
                dy,
                "Select an icon to inspect",
                13.0,
                scale,
                FontRole::UiBold,
                pal.text_dim,
            );
            self.note_scroll_extent("icon_detail", right_r, dy + sc(40), self.detail_scroll);
            return;
        };

        // Hero Header: 48px rounded icon badge + Title + App · Area + Status Pill
        let hero_sz = sc(52);
        draw::fill_rounded_rect(surf, dx, dy, hero_sz, hero_sz, sc(10), pal.panel_elevated);
        draw::stroke_rounded_rect(surf, dx, dy, hero_sz, hero_sz, sc(10), b1, pal.line);
        let h_pic = sc(34);
        let hix = dx + (hero_sz - h_pic) / 2;
        let hiy = dy + (hero_sz - h_pic) / 2;
        if let Some(pix) = resolve_slot_pixmap(&slot, &self.choices, icons, h_pic as u32, pal.text) {
            surf.blit_icon(hix, hiy, &pix);
        } else {
            draw_fallback_symbol(surf, hix, hiy, h_pic, &slot, pal.text, pal.text_faint);
        }

        let hx = dx + hero_sz + sc(12);
        let hw = (dw - hero_sz - sc(12)).max(sc(60));
        let title_str = if self.dev {
            slot.id.clone()
        } else {
            slot.friendly_name()
        };
        let t_el = text.elide_right(&title_str, hw, 13.5, scale, FontRole::UiBold);
        draw_txt(surf, text, hx, dy + sc(2), &t_el, 13.5, scale, FontRole::UiBold, pal.text);

        let sub = format!("{} · {}", slot.app_title, catalog::area_title(&slot.area));
        let s_el = text.elide_right(&sub, hw, 11.0, scale, FontRole::UiRegular);
        draw_txt(surf, text, hx, dy + sc(22), &s_el, 11.0, scale, FontRole::UiRegular, pal.text_dim);

        let st = slot.state(&self.choices);
        let st_lbl = if self.dev {
            catalog::state_text(st)
        } else if st == "user" {
            "Custom icon"
        } else {
            "Default icon"
        };
        let st_w = text.measure_width(st_lbl, 9.5, scale, FontRole::UiBold) + sc(20);
        let st_r = Rect::new(hx, dy + sc(39), st_w.min(hw), sc(18));
        draw::fill_pill(surf, st_r.x, st_r.y, st_r.w, st_r.h, pal.chip_bg);
        draw::fill_circle(
            surf,
            (st_r.x + sc(8)) as f32,
            (st_r.y + st_r.h / 2) as f32,
            sc(3) as f32,
            pal.state_color(st),
        );
        let (_, _, slh_sm) = text.line_metrics(9.5, scale, FontRole::UiBold);
        let st_el = text.elide_right(st_lbl, (st_r.w - sc(18)).max(sc(16)), 9.5, scale, FontRole::UiBold);
        draw_txt(
            surf,
            text,
            st_r.x + sc(14),
            st_r.y + (st_r.h - slh_sm) / 2,
            &st_el,
            9.5,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        dy += hero_sz + sc(14);

        let wlines = draw_wrapped_text(
            surf,
            text,
            dx,
            dy,
            dw,
            3,
            &slot.where_text,
            11.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        dy += wlines * sc(16) + sc(10);

        // Dual-Surface Multi-Size Preview Card (Light & Dark bands, 100% & 200%)
        let preview_sizes: Vec<u32> = if self.dev {
            slot.sizes.clone()
        } else {
            vec![16, 32, 48]
        };
        for (band_idx, &(band_bg, band_fg, band_name)) in [
            (pal.preview_light_bg, pal.preview_light_fg, "Light"),
            (pal.preview_dark_bg, pal.preview_dark_fg, "Dark"),
        ]
        .iter()
        .enumerate()
        {
            let max_z = preview_sizes.iter().copied().max().unwrap_or(32) as i32;
            let r1_h = max_z.max(16) + 22;
            let r2_h = max_z.min(48) * 2 + 22;
            let band_h = sc(r1_h / 2 + r2_h / 2 + 16);
            draw::fill_rounded_rect(surf, dx, dy, dw, band_h, sc(8), band_bg);
            draw::stroke_rounded_rect(surf, dx, dy, dw, band_h, sc(8), b1, pal.border);

            let mut row_y = dy + sc(6);
            for (row_idx, mult) in [1u32, 2u32].iter().enumerate() {
                let row_h = if row_idx == 0 {
                    sc(r1_h / 2 + 4)
                } else {
                    sc(r2_h / 2 + 4)
                };
                let tag = if row_idx == 0 {
                    format!("{band_name} 100%")
                } else {
                    format!("{band_name} 200%")
                };
                draw_txt(
                    surf,
                    text,
                    dx + sc(10),
                    row_y + (row_h - sc(14)) / 2,
                    &tag,
                    9.5,
                    scale,
                    FontRole::UiBold,
                    band_fg,
                );
                let mut px = dx + sc(78);
                for &z in &preview_sizes {
                    let dev_z = z * mult;
                    let draw_px = (dev_z as i32).min(sc(46));
                    let cw = sc(46).max(draw_px + sc(10));
                    if px + cw > dx + dw - sc(4) {
                        break;
                    }
                    let ix = px + (cw - draw_px) / 2;
                    let iy = row_y + ((row_h - sc(14) - draw_px) / 2).max(0);
                    if let Some(pix) =
                        resolve_slot_pixmap(&slot, &self.choices, icons, draw_px as u32, band_fg)
                    {
                        surf.blit_icon(ix, iy, &pix);
                    } else {
                        draw_fallback_symbol(surf, ix, iy, draw_px, &slot, band_fg, pal.text_faint);
                    }
                    let lbl = format!("{dev_z}px");
                    let lw = text.measure_width(&lbl, 9.5, scale, FontRole::UiRegular);
                    draw_txt(
                        surf,
                        text,
                        px + (cw - lw) / 2,
                        row_y + row_h - sc(13),
                        &lbl,
                        9.5,
                        scale,
                        FontRole::UiRegular,
                        band_fg,
                    );
                    px += cw;
                }
                row_y += row_h;
            }
            dy += band_h + if band_idx == 0 { sc(8) } else { sc(10) };
        }

        // Source description
        let r = slot.resolve(None, None, &self.choices);
        let ch = self.choices.get(&slot.id).cloned();
        let draws_txt = if self.dev {
            if r.step == "fallback" && r.kind == "glyph" {
                format!("Draws built-in fallback symbol \"{}\".", r.name.as_deref().unwrap_or(""))
            } else if r.kind == "file" {
                format!(
                    "Draws {}",
                    r.path
                        .as_ref()
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_default()
                )
            } else if r.kind == "theme" {
                format!("Draws theme icon \"{}\".", r.name.as_deref().unwrap_or(""))
            } else {
                "Draws app default until an icon is assigned.".to_string()
            }
        } else if let Some(ref c) = ch {
            if r.step == "user" {
                let base = std::path::Path::new(&c.source)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&c.source);
                format!("Using custom icon: {base}")
            } else {
                "Custom icon file missing; showing default icon.".to_string()
            }
        } else {
            format!("Using the default {} icon.", slot.app_title)
        };
        let dl = draw_wrapped_text(
            surf,
            text,
            dx,
            dy,
            dw,
            2,
            &draws_txt,
            11.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
        dy += dl * sc(16) + sc(10);

        // Action Pills: Change icon... | From folder... | Reset
        let ro = self.gate_text.is_some();
        let bh = sc(30);
        let gap_b = sc(6);
        let b3w = sc(66);
        let rem = (dw - b3w - gap_b * 2).max(sc(120));
        let b1w = rem / 2;
        let b2w = rem - b1w;
        self.draw_pill_button_clipped(
            surf,
            text,
            pal,
            scale,
            Rect::new(dx, dy, b1w, bh),
            right_r,
            "Change icon...",
            PillStyle::Primary,
            !ro,
            HitTarget::IconChange,
        );
        self.draw_pill_button_clipped(
            surf,
            text,
            pal,
            scale,
            Rect::new(dx + b1w + gap_b, dy, b2w, bh),
            right_r,
            "From folder...",
            PillStyle::Secondary,
            !ro,
            HitTarget::IconPickFolder,
        );
        self.draw_pill_button_clipped(
            surf,
            text,
            pal,
            scale,
            Rect::new(dx + b1w + b2w + gap_b * 2, dy, b3w, bh),
            right_r,
            "Reset",
            PillStyle::Danger,
            ch.is_some() && !ro,
            HitTarget::IconReset,
        );
        dy += bh + sc(10);

        // Apply note + optional Restart pill
        let (how_kind, app_id_opt) = applymod::how(&slot, &self.shell_table);
        let apply_txt = match how_kind {
            Some("restart") => format!(
                "{} stays loaded — restart it to apply a new icon.",
                slot.app_title
            ),
            Some("next-start") => format!("Shown next time {} starts.", slot.app_title),
            _ if slot.folder.is_none() => {
                "Shared symbol — apps show the new icon next time they start.".to_string()
            }
            _ => String::new(),
        };
        if !apply_txt.is_empty() {
            let al = draw_wrapped_text(
                surf,
                text,
                dx,
                dy,
                dw,
                2,
                &apply_txt,
                10.5,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            dy += al * sc(15) + sc(8);
        }
        if let (Some("restart"), Some(aid)) = (how_kind, app_id_opt) {
            let rlbl = format!("Restart {}", slot.app_title);
            let rw = text.measure_width(&rlbl, 11.0, scale, FontRole::UiRegular) + sc(26);
            self.draw_pill_button_clipped(
                surf,
                text,
                pal,
                scale,
                Rect::new(dx, dy, rw.min(dw), bh),
                right_r,
                &rlbl,
                PillStyle::OutlineAccent,
                !ro,
                HitTarget::IconRestart(aid),
            );
            dy += bh + sc(10);
        }

        // Dev Guidelines card
        if self.dev {
            dy += sc(4);
            draw_txt(
                surf,
                text,
                dx,
                dy,
                "Guidelines",
                12.0,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            dy += lh + sc(6);
            let kw = sc(76);
            for (k, v) in guide::guidelines(&slot) {
                draw_txt(surf, text, dx, dy, k, 10.5, scale, FontRole::UiBold, pal.text);
                let vl = draw_wrapped_text(
                    surf,
                    text,
                    dx + kw,
                    dy,
                    (dw - kw).max(sc(80)),
                    3,
                    &v,
                    10.5,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                dy += vl * sc(15) + sc(4);
            }
        }
        self.note_scroll_extent("icon_detail", right_r, dy + sc(16), self.detail_scroll);
    }

    // -----------------------------------------------------------------------
    // Modern Reusable Widget Helpers
    // -----------------------------------------------------------------------
    #[allow(clippy::too_many_arguments)]
    fn draw_pill_button(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &Palette,
        scale: f32,
        r: Rect,
        label: &str,
        style: PillStyle,
        enabled: bool,
        target: HitTarget,
    ) {
        self.draw_pill_button_clipped(surf, text, pal, scale, r, r, label, style, enabled, target);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_pill_button_clipped(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &Palette,
        scale: f32,
        r: Rect,
        clip: Rect,
        label: &str,
        style: PillStyle,
        enabled: bool,
        target: HitTarget,
    ) {
        let b1 = (1.0 * scale).round().max(1.0) as i32;
        let hov = enabled && self.hover.as_ref() == Some(&target);
        let (bg, border, fg, role) = if !enabled {
            (pal.button_disabled, Some(pal.line), pal.text_disabled, FontRole::UiRegular)
        } else {
            match style {
                PillStyle::Primary => (
                    if hov { pal.accent_hover } else { pal.accent },
                    None,
                    pal.accent_ink,
                    FontRole::UiBold,
                ),
                PillStyle::OutlineAccent => (
                    if hov { pal.accent_soft } else { pal.panel },
                    Some(pal.accent),
                    pal.accent,
                    FontRole::UiBold,
                ),
                PillStyle::Danger => (
                    if hov { pal.danger } else { pal.danger_bg },
                    Some(pal.danger),
                    if hov { (255, 255, 255) } else { pal.danger },
                    FontRole::UiRegular,
                ),
                PillStyle::Ghost => (
                    if hov { pal.hover } else { pal.panel },
                    None,
                    pal.text,
                    FontRole::UiRegular,
                ),
                PillStyle::Secondary => (
                    if hov { pal.button_hover } else { pal.button },
                    Some(if hov { pal.field_border } else { pal.border }),
                    pal.text,
                    FontRole::UiRegular,
                ),
            }
        };

        draw::fill_pill(surf, r.x, r.y, r.w, r.h, bg);
        if let Some(bd) = border {
            draw::stroke_pill(surf, r.x, r.y, r.w, r.h, b1, bd);
        }
        let ui_px = 11.0_f32;
        let el = text.elide_right(label, (r.w - (12.0 * scale).round() as i32).max(1), ui_px, scale, role);
        let tw = text.measure_width(&el, ui_px, scale, role);
        let (_, _, lh) = text.line_metrics(ui_px, scale, role);
        draw_txt_clipped(
            surf,
            text,
            r.x + (r.w - tw) / 2,
            r.y + (r.h - lh) / 2,
            r.x + r.w - (2.0 * scale).round() as i32,
            &el,
            ui_px,
            scale,
            role,
            fg,
        );
        self.push_hit_clipped(r, clip, target, enabled);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_icon_pill_button(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &Palette,
        scale: f32,
        r: Rect,
        label: &str,
        icon_kind: &str,
        style: PillStyle,
        enabled: bool,
        target: HitTarget,
    ) {
        let sc = |v: i32| -> i32 { (v as f32 * scale).round() as i32 };
        let b1 = (1.0 * scale).round().max(1.0) as i32;
        let hov = enabled && self.hover.as_ref() == Some(&target);
        let (bg, border, fg, role) = if !enabled {
            (pal.button_disabled, Some(pal.line), pal.text_disabled, FontRole::UiRegular)
        } else {
            match style {
                PillStyle::OutlineAccent => (
                    if hov { pal.accent_soft } else { pal.panel },
                    Some(pal.accent),
                    pal.accent,
                    FontRole::UiBold,
                ),
                PillStyle::Primary => (
                    if hov { pal.accent_hover } else { pal.accent },
                    None,
                    pal.accent_ink,
                    FontRole::UiBold,
                ),
                _ => (
                    if hov { pal.button_hover } else { pal.button },
                    Some(if hov { pal.field_border } else { pal.border }),
                    pal.text,
                    FontRole::UiRegular,
                ),
            }
        };
        draw::fill_pill(surf, r.x, r.y, r.w, r.h, bg);
        if let Some(bd) = border {
            draw::stroke_pill(surf, r.x, r.y, r.w, r.h, b1, bd);
        }
        let ic_sz = sc(13);
        let ui_px = 11.5_f32;
        let el = text.elide_right(label, (r.w - ic_sz - sc(20)).max(1), ui_px, scale, role);
        let tw = text.measure_width(&el, ui_px, scale, role);
        let (_, _, lh) = text.line_metrics(ui_px, scale, role);
        let total = ic_sz + sc(6) + tw;
        let x0 = r.x + (r.w - total) / 2;
        let iy = r.y + (r.h - ic_sz) / 2;
        match icon_kind {
            "undo" => draw::draw_undo_icon(surf, x0, iy, ic_sz, fg),
            "plus" => draw::draw_plus_icon(surf, x0, iy, ic_sz, fg),
            _ => {}
        }
        draw_txt(
            surf,
            text,
            x0 + ic_sz + sc(6),
            r.y + (r.h - lh) / 2,
            &el,
            ui_px,
            scale,
            role,
            fg,
        );
        self.hits.push(HitBox {
            rect: r,
            target,
            enabled,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_toggle_switch(
        &mut self,
        surf: &mut ShmSurface,
        pal: &Palette,
        scale: f32,
        r: Rect,
        checked: bool,
        enabled: bool,
        target: HitTarget,
    ) {
        let sc = |v: i32| -> i32 { (v as f32 * scale).round() as i32 };
        let b1 = (1.0 * scale).round().max(1.0) as i32;
        let hov = enabled && self.hover.as_ref() == Some(&target);
        let track_bg = if !enabled {
            pal.button_disabled
        } else if checked {
            if hov { pal.accent_hover } else { pal.accent }
        } else if hov {
            pal.button_hover
        } else {
            pal.button
        };
        draw::fill_pill(surf, r.x, r.y, r.w, r.h, track_bg);
        if !checked {
            draw::stroke_pill(
                surf,
                r.x,
                r.y,
                r.w,
                r.h,
                b1,
                if enabled { pal.border } else { pal.line },
            );
        }
        let knob_r = ((r.h - sc(6)) as f32 * 0.5).max(3.0);
        let cy = r.y as f32 + r.h as f32 * 0.5;
        let cx = if checked {
            r.x as f32 + r.w as f32 - sc(3) as f32 - knob_r
        } else {
            r.x as f32 + sc(3) as f32 + knob_r
        };
        let knob_col = if !enabled {
            pal.text_disabled
        } else if checked {
            pal.accent_ink
        } else {
            pal.text
        };
        draw::fill_circle(surf, cx, cy, knob_r, knob_col);
        self.hits.push(HitBox {
            rect: r,
            target,
            enabled,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_combo(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &Palette,
        scale: f32,
        r: Rect,
        value: &str,
        enabled: bool,
        target: HitTarget,
    ) {
        self.draw_combo_clipped(surf, text, pal, scale, r, r, value, enabled, target);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_combo_clipped(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &Palette,
        scale: f32,
        r: Rect,
        clip: Rect,
        value: &str,
        enabled: bool,
        target: HitTarget,
    ) {
        let sc = |v: i32| -> i32 { (v as f32 * scale).round() as i32 };
        let b1 = (1.0 * scale).round().max(1.0) as i32;
        let hov = enabled && self.hover.as_ref() == Some(&target);
        let rad = sc(7);
        draw::fill_rounded_rect(
            surf,
            r.x,
            r.y,
            r.w,
            r.h,
            rad,
            if enabled { pal.field } else { pal.button_disabled },
        );
        draw::stroke_rounded_rect(
            surf,
            r.x,
            r.y,
            r.w,
            r.h,
            rad,
            b1,
            if !enabled {
                pal.line
            } else if hov {
                pal.accent
            } else {
                pal.field_border
            },
        );
        let fg = if enabled { pal.field_text } else { pal.text_disabled };
        let (_, _, lh) = text.line_metrics(11.0, scale, FontRole::UiRegular);
        let el = text.elide_right(value, (r.w - sc(26)).max(1), 11.0, scale, FontRole::UiRegular);
        draw_txt(
            surf,
            text,
            r.x + sc(8),
            r.y + (r.h - lh) / 2,
            &el,
            11.0,
            scale,
            FontRole::UiRegular,
            fg,
        );
        draw_txt(
            surf,
            text,
            r.x + r.w - sc(16),
            r.y + (r.h - lh) / 2,
            "▾",
            10.5,
            scale,
            FontRole::UiRegular,
            if enabled { pal.text_dim } else { pal.text_disabled },
        );
        self.push_hit_clipped(r, clip, target, enabled);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text_field(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &Palette,
        scale: f32,
        r: Rect,
        value: &str,
        placeholder: &str,
        enabled: bool,
        focused: bool,
        target: HitTarget,
    ) {
        self.draw_text_field_clipped(
            surf,
            text,
            pal,
            scale,
            r,
            r,
            value,
            placeholder,
            enabled,
            focused,
            target,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text_field_clipped(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &Palette,
        scale: f32,
        r: Rect,
        clip: Rect,
        value: &str,
        placeholder: &str,
        enabled: bool,
        focused: bool,
        target: HitTarget,
    ) {
        let sc = |v: i32| -> i32 { (v as f32 * scale).round() as i32 };
        let b1 = (1.0 * scale).round().max(1.0) as i32;
        let rad = sc(7);
        draw::fill_rounded_rect(
            surf,
            r.x,
            r.y,
            r.w,
            r.h,
            rad,
            if enabled { pal.field } else { pal.button_disabled },
        );
        draw::stroke_rounded_rect(
            surf,
            r.x,
            r.y,
            r.w,
            r.h,
            rad,
            if focused { (b1 * 2).max(2) } else { b1 },
            if !enabled {
                pal.line
            } else if focused {
                pal.field_border_focus
            } else {
                pal.field_border
            },
        );
        let (_, _, lh) = text.line_metrics(11.0, scale, FontRole::UiRegular);
        let show = if value.is_empty() && !focused {
            placeholder
        } else {
            value
        };
        let fg = if !enabled {
            pal.text_disabled
        } else if value.is_empty() && !focused {
            pal.text_dim
        } else {
            pal.field_text
        };
        let el = text.elide_right(show, (r.w - sc(16)).max(1), 11.0, scale, FontRole::UiRegular);
        draw_txt(
            surf,
            text,
            r.x + sc(8),
            r.y + (r.h - lh) / 2,
            &el,
            11.0,
            scale,
            FontRole::UiRegular,
            fg,
        );
        if focused {
            let cw = text.measure_width(&el, 11.0, scale, FontRole::UiRegular);
            surf.fill_rect(r.x + sc(8) + cw + 1, r.y + sc(5), b1.max(2), r.h - sc(10), pal.accent);
        }
        self.push_hit_clipped(r, clip, target, enabled);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_spinbox(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &Palette,
        scale: f32,
        r: Rect,
        clip: Rect,
        value: &str,
        enabled: bool,
        part: &str,
        key: &str,
    ) {
        let sc = |v: i32| -> i32 { (v as f32 * scale).round() as i32 };
        let b1 = (1.0 * scale).round().max(1.0) as i32;
        let rad = sc(7);
        let btn_w = sc(30);
        draw::fill_rounded_rect(
            surf,
            r.x,
            r.y,
            r.w,
            r.h,
            rad,
            if enabled { pal.field } else { pal.button_disabled },
        );
        draw::stroke_rounded_rect(
            surf,
            r.x,
            r.y,
            r.w,
            r.h,
            rad,
            b1,
            if enabled { pal.field_border } else { pal.line },
        );

        let dn_r = Rect::new(r.x + sc(2), r.y + sc(2), btn_w, r.h - sc(4));
        let up_r = Rect::new(r.x + r.w - btn_w - sc(2), r.y + sc(2), btn_w, r.h - sc(4));
        let dn_t = HitTarget::PropSpinDec(part.into(), key.into());
        let up_t = HitTarget::PropSpinInc(part.into(), key.into());

        for (br, sym, tgt) in [(dn_r, "−", dn_t), (up_r, "+", up_t)] {
            let hov = enabled && self.hover.as_ref() == Some(&tgt);
            draw::fill_rounded_rect(
                surf,
                br.x,
                br.y,
                br.w,
                br.h,
                sc(5),
                if hov { pal.button_hover } else { pal.button },
            );
            let sw = text.measure_width(sym, 12.0, scale, FontRole::UiBold);
            let (_, _, slh) = text.line_metrics(12.0, scale, FontRole::UiBold);
            draw_txt(
                surf,
                text,
                br.x + (br.w - sw) / 2,
                br.y + (br.h - slh) / 2,
                sym,
                12.0,
                scale,
                FontRole::UiBold,
                if enabled { pal.text } else { pal.text_disabled },
            );
            self.push_hit_clipped(br, clip, tgt, enabled);
        }

        let (_, _, lh) = text.line_metrics(11.5, scale, FontRole::UiBold);
        let vw = text.measure_width(value, 11.5, scale, FontRole::UiBold);
        draw_txt(
            surf,
            text,
            r.x + (r.w - vw) / 2,
            r.y + (r.h - lh) / 2,
            value,
            11.5,
            scale,
            FontRole::UiBold,
            if enabled { pal.field_text } else { pal.text_disabled },
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_colour_editor(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &Palette,
        scale: f32,
        clip: Rect,
        y0: i32,
        part: &str,
        key: &str,
        hex_val: &str,
        enabled: bool,
    ) -> i32 {
        let sc = |v: i32| -> i32 { (v as f32 * scale).round() as i32 };
        let b1 = (1.0 * scale).round().max(1.0) as i32;
        let sw_sz = sc(48);
        let total_w = clip.w;

        if y0 >= clip.y && y0 + sw_sz <= clip.y + clip.h {
            // Rounded Color Swatch
            draw::fill_rounded_rect(surf, clip.x, y0, sw_sz, sw_sz, sc(8), hex(hex_val));
            draw::stroke_rounded_rect(surf, clip.x, y0, sw_sz, sw_sz, sc(8), b1, pal.border);

            let rx = clip.x + sw_sz + sc(10);
            let rw = (total_w - sw_sz - sc(10)).max(sc(60));
            let hex_r = Rect::new(rx, y0, rw, sc(22));
            let focused = self.active_field == ActiveField::PropHex(part.into(), key.into());
            let disp = if focused {
                self.field_buf.clone()
            } else {
                hex_val.to_string()
            };
            self.draw_text_field(
                surf,
                text,
                pal,
                scale,
                hex_r,
                &disp,
                "#rrggbb",
                enabled,
                focused,
                HitTarget::PropHexField(part.into(), key.into()),
            );

            let eye_r = Rect::new(rx, y0 + sc(26), rw, sc(22));
            self.draw_pill_button_clipped(
                surf,
                text,
                pal,
                scale,
                eye_r,
                clip,
                "Eyedropper",
                PillStyle::Secondary,
                enabled,
                HitTarget::PropEyedropper(part.into(), key.into()),
            );
        }

        let (h_deg, s_pct, l_pct) = hex_to_hsl(hex_val);
        let sliders: [(&str, char, f32, f32, bool); 3] = [
            ("Hue", 'h', h_deg, 359.0, enabled),
            ("Saturation", 's', s_pct, 100.0, enabled),
            ("Lightness", 'l', l_pct, 100.0, enabled),
        ];
        let mut sy = y0 + sw_sz + sc(8);
        let lbl_w = sc(70);
        let (_, _, lh) = text.line_metrics(10.5, scale, FontRole::UiRegular);
        for (lbl, ch, val, max_v, sl_en) in sliders {
            let sr = Rect::new(clip.x + lbl_w, sy, (total_w - lbl_w - sc(2)).max(sc(60)), sc(18));
            if sr.y >= clip.y && sr.y + sr.h <= clip.y + clip.h {
                draw_txt(
                    surf,
                    text,
                    clip.x,
                    sy + (sc(18) - lh) / 2,
                    lbl,
                    10.5,
                    scale,
                    FontRole::UiRegular,
                    if sl_en { pal.text_dim } else { pal.text_disabled },
                );
                let track_h = sc(6);
                let track_y = sr.y + (sr.h - track_h) / 2;
                draw::fill_hsl_slider_track(
                    surf,
                    sr.x,
                    track_y,
                    sr.w,
                    track_h,
                    ch,
                    h_deg,
                    s_pct,
                    l_pct,
                    sl_en,
                    pal.line,
                );
                if sl_en {
                    // Hairline outline: the white end of "Lightness" (and pale saturation
                    // ends) otherwise dissolves into the Light-mode panel.
                    draw::stroke_rounded_rect(
                        surf,
                        sr.x,
                        track_y,
                        sr.w,
                        track_h,
                        track_h / 2,
                        scale.round().max(1.0) as i32,
                        pal.border,
                    );
                }
                let frac = (val / max_v).clamp(0.0, 1.0);
                let kr = sc(6) as f32;
                let kx = sr.x as f32 + kr + (sr.w as f32 - kr * 2.0).max(0.0) * frac;
                let ky = sr.y as f32 + sr.h as f32 * 0.5;
                draw::fill_circle(
                    surf,
                    kx,
                    ky,
                    kr,
                    if sl_en { (255, 255, 255) } else { pal.text_disabled },
                );
                draw::stroke_circle(
                    surf,
                    kx,
                    ky,
                    kr,
                    (1.5 * scale).max(1.5),
                    if sl_en { pal.accent } else { pal.border },
                );
                self.push_hit_clipped(
                    sr,
                    clip,
                    HitTarget::PropSlider(part.into(), key.into(), ch),
                    sl_en,
                );
            }
            sy += sc(22);
        }

        (sy - y0) + sc(8)
    }
}

/// Render a rich, rounded miniature desktop preview inside a Theme Gallery card.
/// Uses strict 90° sharp corners for the miniature 3×3 NFUA taskbar Start emblem!
fn draw_theme_card_mockup(surf: &mut ShmSurface, r: Rect, card: &VisualThemeCard, scale: f32) {
    let sc = |v: i32| -> i32 { (v as f32 * scale).round() as i32 };
    let b1 = (1.0 * scale).round().max(1.0) as i32;
    let bg0 = hex(card.bg);
    let bg1 = hex(card.bg2);
    let win_c = hex(card.win);
    let bar_c = hex(card.bar);
    let acc = hex(card.accent);
    let fg = hex(card.fg);
    let is_light_win = (win_c.0 as u32 + win_c.1 as u32 + win_c.2 as u32) > 420;

    // 1. Diagonal gradient wallpaper inside rounded preview frame
    draw::fill_rounded_gradient_diag(surf, r.x, r.y, r.w, r.h, sc(6), bg0, bg1);

    // 2. Subtle secondary background window (depth)
    let back_w = (r.w * 46 / 100).max(sc(40));
    let back_h = (r.h * 52 / 100).max(sc(26));
    let back_x = r.x + sc(10);
    let back_y = r.y + sc(10);
    let back_col = draw::mix_rgb(win_c, bg0, 0.35);
    draw::fill_rounded_rect(surf, back_x, back_y, back_w, back_h, sc(3), back_col);
    surf.fill_rect(back_x, back_y, back_w, sc(5), draw::mix_rgb(bar_c, win_c, 0.4));

    // 3. Active foreground window with titlebar, controls, sidebar & accent highlight
    let fw = (r.w * 64 / 100).max(sc(64));
    let fh = (r.h * 60 / 100).max(sc(34));
    let fx = r.x + (r.w - fw) / 2 + sc(8);
    let fy = r.y + sc(15);
    let tb_h = sc(9);
    // Subtle drop shadow
    draw::fill_rounded_rect_alpha(surf, fx + sc(2), fy + sc(3), fw, fh, sc(4), (0, 0, 0), 75);
    // Window body
    draw::fill_rounded_rect(surf, fx, fy, fw, fh, sc(4), win_c);
    // Titlebar
    let tb_col = if card.title == "Accent Bar" {
        acc
    } else if is_light_win {
        draw::mix_rgb(win_c, (0xd0, 0xd8, 0xe4), 0.5)
    } else {
        draw::mix_rgb(win_c, (0x08, 0x0a, 0x0e), 0.45)
    };
    draw::fill_rounded_rect(surf, fx, fy, fw, tb_h, sc(3), tb_col);
    surf.fill_rect(fx, fy + tb_h - sc(3), fw, sc(3), tb_col);
    // Mini window close/max/min dots on titlebar right
    let dot_y = fy + tb_h / 2;
    for k in 0..3 {
        let dot_c = if k == 0 {
            (0xe8, 0x45, 0x45)
        } else {
            draw::mix_rgb(fg, tb_col, 0.4)
        };
        draw::fill_circle(
            surf,
            (fx + fw - sc(6) - k * sc(6)) as f32,
            dot_y as f32,
            (1.6 * scale).max(1.5),
            dot_c,
        );
    }
    // Mini sidebar + accent card inside window
    let sb_w = (fw * 28 / 100).max(sc(14));
    let sb_col = if is_light_win {
        draw::mix_rgb(win_c, (0xde, 0xe4, 0xef), 0.7)
    } else {
        draw::mix_rgb(win_c, (0x0c, 0x0e, 0x12), 0.3)
    };
    surf.fill_rect(fx + sc(1), fy + tb_h, sb_w, (fh - tb_h - sc(2)).max(2), sb_col);
    // Content lines & accent pill inside foreground window
    let cx = fx + sb_w + sc(6);
    let cw = (fw - sb_w - sc(12)).max(sc(12));
    draw::fill_rounded_rect(surf, cx, fy + tb_h + sc(5), (cw * 58 / 100).max(sc(10)), sc(4), sc(2), acc);
    let line_c = draw::mix_rgb(fg, win_c, 0.55);
    surf.fill_rect(cx, fy + tb_h + sc(13), (cw * 85 / 100).max(sc(8)), sc(3), line_c);
    surf.fill_rect(cx, fy + tb_h + sc(19), (cw * 68 / 100).max(sc(8)), sc(3), line_c);
    // Window frame border
    let frame_bd = if card.title == "High Contrast" {
        (255, 255, 255)
    } else if card.title == "Accent Bar" {
        acc
    } else {
        draw::mix_rgb(fg, win_c, 0.72)
    };
    draw::stroke_rounded_rect(surf, fx, fy, fw, fh, sc(4), b1, frame_bd);

    // 4. Bottom Taskbar with strict 90° sharp-cornered 3×3 NFUA Start emblem
    let bar_h = sc(14);
    let bar_y = r.y + r.h - bar_h;
    surf.fill_rect(r.x, bar_y, r.w, bar_h, bar_c);
    surf.fill_rect(r.x, bar_y, r.w, b1, draw::mix_rgb(fg, bar_c, 0.78));

    let logo_sz = sc(9);
    let ic_sz = sc(6);
    let ic_gap = sc(5);
    let group_w = logo_sz + sc(6) + 3 * (ic_sz + ic_gap);
    let start_x = if card.center {
        r.x + (r.w - group_w) / 2
    } else {
        r.x + sc(6)
    };
    // NFUA 3×3 Logo Rule #1: strict 90° sharp corners (no rounding!)
    let variant = if card.title == "High Contrast" {
        "mono"
    } else {
        "esports"
    };
    draw::draw_nfua_3x3_variant(
        surf,
        start_x,
        bar_y + (bar_h - logo_sz) / 2,
        logo_sz,
        variant,
        fg,
    );
    let mut bx = start_x + logo_sz + sc(7);
    for k in 0..3 {
        let by = bar_y + (bar_h - ic_sz) / 2;
        if k == 0 {
            // Active pinned app indicator
            surf.fill_rect(bx - sc(1), by, ic_sz + sc(2), ic_sz, draw::mix_rgb(bar_c, fg, 0.25));
            surf.fill_rect(bx - sc(1), bar_y + bar_h - sc(2), ic_sz + sc(2), sc(2), acc);
        } else {
            surf.fill_rect(bx, by, ic_sz, ic_sz, draw::mix_rgb(fg, bar_c, 0.35));
        }
        bx += ic_sz + ic_gap;
    }
    // Mini clock tick on right of taskbar
    surf.fill_rect(r.x + r.w - sc(18), bar_y + sc(5), sc(12), sc(3), draw::mix_rgb(fg, bar_c, 0.35));

    // Crisp outer border around mockup viewport
    draw::stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, sc(6), b1, draw::mix_rgb(fg, bg0, 0.8));
}

fn draw_count_badge(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    row_r: Rect,
    count: usize,
    selected: bool,
) {
    let sc = |v: i32| -> i32 { (v as f32 * scale).round() as i32 };
    let cs = count.to_string();
    let tw = text.measure_width(&cs, 9.5, scale, FontRole::UiBold);
    let (_, _, lh) = text.line_metrics(9.5, scale, FontRole::UiBold);
    let bw = (tw + sc(12)).max(sc(22));
    let bh = sc(17);
    let bx = row_r.x + row_r.w - bw - sc(6);
    let by = row_r.y + (row_r.h - bh) / 2;
    draw::fill_pill(
        surf,
        bx,
        by,
        bw,
        bh,
        if selected { pal.accent } else { pal.chip_bg },
    );
    draw_txt(
        surf,
        text,
        bx + (bw - tw) / 2,
        by + (bh - lh) / 2,
        &cs,
        9.5,
        scale,
        FontRole::UiBold,
        if selected { pal.accent_ink } else { pal.text_dim },
    );
}

fn preset_accent_rgb(data: &Value, fallback: Rgb) -> Rgb {
    if let Some(s) = data
        .get("parts")
        .and_then(|p| p.get("accent"))
        .and_then(|a| a.get("accent"))
        .and_then(Value::as_str)
    {
        return hex(s);
    }
    if let Some(s) = data
        .get("parts")
        .and_then(|p| p.get("frames"))
        .and_then(|f| f.get("accent_color"))
        .and_then(Value::as_str)
    {
        return hex(s);
    }
    if let Some(m) = data
        .get("parts")
        .and_then(|p| p.get("mode"))
        .and_then(|m| m.get("apps"))
        .and_then(Value::as_str)
    {
        if m == "light" {
            return (0x00, 0x67, 0xc0);
        }
    }
    fallback
}

/// Convert a preset's JSON parts into clean, human-readable visual summary chips (zero raw truncation!).
fn extract_summary_chips(data: &Value) -> Vec<SummaryChip> {
    let mut chips = Vec::new();
    let Some(parts) = data.get("parts").and_then(Value::as_object) else {
        return chips;
    };

    // 1. Mode chip
    if let Some(mode) = parts.get("mode").and_then(Value::as_object) {
        let apps = mode.get("apps").and_then(Value::as_str).unwrap_or("dark");
        let shell = mode.get("shell").and_then(Value::as_str).unwrap_or(apps);
        let lbl = if apps == shell {
            format!("Mode: {}", capitalize(apps))
        } else {
            format!("Apps: {} · Shell: {}", capitalize(apps), capitalize(shell))
        };
        chips.push(SummaryChip {
            label: lbl,
            swatch: Some(if apps == "light" {
                (0xf2, 0xf4, 0xf8)
            } else {
                (0x18, 0x1a, 0x1f)
            }),
        });
    }

    // 2. Accent chip
    if let Some(acc) = parts.get("accent").and_then(Value::as_object) {
        match acc.get("accent").and_then(Value::as_str) {
            Some(h) => chips.push(SummaryChip {
                label: format!("Accent: {}", h.to_ascii_uppercase()),
                swatch: Some(hex(h)),
            }),
            None => chips.push(SummaryChip {
                label: "Accent: Default Blue".into(),
                swatch: Some(hex("#0078d7")),
            }),
        }
    } else if let Some(ac) = parts
        .get("frames")
        .and_then(|f| f.get("accent_color"))
        .and_then(Value::as_str)
    {
        chips.push(SummaryChip {
            label: format!("Accent: {}", ac.to_ascii_uppercase()),
            swatch: Some(hex(ac)),
        });
    }

    // 3. Taskbar chip
    if let Some(tb) = parts.get("taskbar").and_then(Value::as_object) {
        let mut bits = Vec::new();
        if let Some(st) = tb.get("style").and_then(Value::as_str) {
            bits.push(capitalize(st));
        }
        if let Some(al) = tb.get("alignment").and_then(Value::as_str) {
            if al != "left" || bits.is_empty() {
                bits.push(capitalize(al));
            }
        }
        if tb.get("accent").and_then(Value::as_bool) == Some(true) {
            bits.push("Accent tint".into());
        }
        if let Some(edge) = tb.get("edge").and_then(Value::as_str) {
            if edge != "bottom" {
                bits.push(capitalize(edge));
            }
        }
        let lbl = if bits.is_empty() {
            "Taskbar: Custom".into()
        } else {
            format!("Bar: {}", bits.join(" · "))
        };
        chips.push(SummaryChip {
            label: lbl,
            swatch: None,
        });
    }

    // 4. Icon look packs
    if let Some(look) = parts.get("iconlook").and_then(Value::as_object) {
        for (fid, val) in look {
            if let Some(v) = val.as_str() {
                let short_k = match fid.as_str() {
                    "apps" => "Apps",
                    "folders" => "Folders",
                    "startcats" => "Menu",
                    "settings" => "Settings",
                    "startbutton" => "Start",
                    other => other,
                };
                chips.push(SummaryChip {
                    label: format!("{short_k}: {}", capitalize(v)),
                    swatch: None,
                });
            }
        }
    }

    // 5. Icons count (clean summary — NEVER "0 icons (every icon bac...")
    if let Some(ic) = parts.get("icons").and_then(Value::as_object) {
        let lbl = if ic.is_empty() {
            "Icons: Default".into()
        } else {
            format!("Icons: {} custom", ic.len())
        };
        chips.push(SummaryChip {
            label: lbl,
            swatch: None,
        });
    }

    // 6. Frames highlight
    if let Some(fr) = parts.get("frames").and_then(Value::as_object) {
        if fr.get("accent_border").and_then(Value::as_bool) == Some(true) {
            chips.push(SummaryChip {
                label: "Frames: Accent border".into(),
                swatch: None,
            });
        } else if !fr.is_empty() {
            chips.push(SummaryChip {
                label: "Frames: Custom".into(),
                swatch: None,
            });
        }
    }

    // 7. Fonts
    if let Some(ft) = parts.get("fonts").and_then(Value::as_object) {
        let any_set = ft.values().any(|v| !v.is_null());
        chips.push(SummaryChip {
            label: if any_set {
                "Fonts: Custom".into()
            } else {
                "Fonts: Default".into()
            },
            swatch: None,
        });
    }

    // 8. Wallpaper
    if let Some(wp) = parts.get("wallpaper").and_then(Value::as_object) {
        let sw = wp.get("color").and_then(Value::as_str).map(hex);
        let mode = wp.get("mode").and_then(Value::as_str).unwrap_or("color");
        chips.push(SummaryChip {
            label: format!("Wallpaper: {}", capitalize(mode)),
            swatch: sw,
        });
    }

    chips
}

fn capitalize(s: &str) -> String {
    let mut chs = s.chars();
    match chs.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chs.as_str(),
        None => String::new(),
    }
}

fn friendly_part_value(v: &Value) -> String {
    if v.is_null() {
        return "Default".into();
    }
    presets::show_value(v)
}

pub fn draw_wrapped_text(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    max_lines: i32,
    s: &str,
    px: f32,
    scale: f32,
    role: FontRole,
    col: Rgb,
) -> i32 {
    if s.is_empty() || max_w <= 8 {
        return 0;
    }
    let (_, _, lh) = text.line_metrics(px, scale, role);
    let step = lh.max((px * scale).round() as i32);
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    for word in s.split_whitespace() {
        let cand = if cur.is_empty() {
            word.to_string()
        } else {
            format!("{cur} {word}")
        };
        if text.measure_width(&cand, px, scale, role) <= max_w || cur.is_empty() {
            cur = cand;
        } else {
            lines.push(cur);
            cur = word.to_string();
            if lines.len() as i32 >= max_lines - 1 {
                break;
            }
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    let drawn = lines.len().min(max_lines as usize);
    for (i, line) in lines.into_iter().take(drawn).enumerate() {
        let el = text.elide_right(&line, max_w, px, scale, role);
        draw_txt(surf, text, x, y + (i as i32) * step, &el, px, scale, role, col);
    }
    drawn as i32
}

fn tint_pixmap(mut pix: IconPixmap, col: Rgb) -> IconPixmap {
    for px in pix.rgba.chunks_exact_mut(4) {
        px[0] = col.0;
        px[1] = col.1;
        px[2] = col.2;
    }
    pix
}

fn resolve_slot_pixmap(
    slot: &catalog::Slot,
    choices: &BTreeMap<String, ChoiceEntry>,
    icons: &mut IconLoader,
    size_px: u32,
    tint_color: Rgb,
) -> Option<IconPixmap> {
    let r = slot.resolve(Some(size_px), None, choices);
    if let Some(p) = &r.path {
        let key = p.to_string_lossy().to_string();
        if let Some(pix) = icons.load(&key, size_px).cloned() {
            return Some(if r.tint {
                tint_pixmap(pix, tint_color)
            } else {
                pix
            });
        }
    }
    if r.kind == "theme" {
        if let Some(name) = &r.name {
            if let Some(pix) = icons.load(name, size_px).cloned() {
                return Some(if r.tint {
                    tint_pixmap(pix, tint_color)
                } else {
                    pix
                });
            }
        }
    }
    if slot.id.ends_with(".app") {
        let app_key = format!("nfua-{}", slot.app);
        if let Some(pix) = icons.load(&app_key, size_px).cloned() {
            return Some(pix);
        }
    }
    None
}

fn draw_fallback_symbol(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    sz: i32,
    slot: &catalog::Slot,
    fg: Rgb,
    faint: Rgb,
) {
    if slot.id == "symbol.admin-shield" || slot.id == "studio.app" {
        surf.draw_nfua_logo_3x3(x, y, sz);
        return;
    }
    let m = (sz / 6).max(2);
    draw::stroke_rounded_rect(surf, x + m, y + m, (sz - 2 * m).max(2), (sz - 2 * m).max(2), 3, 1, faint);
    let inner = (sz / 3).max(4);
    draw::fill_rounded_rect(surf, x + (sz - inner) / 2, y + (sz - inner) / 2, inner, inner, 2, fg);
}

pub fn theme_card_preset(card: &VisualThemeCard) -> Value {
    if let Some(raw) = card.parts_json {
        let parts: Value = serde_json::from_str(raw).unwrap_or_else(|_| json!({}));
        json!({
            "format": presets::FORMAT,
            "kind": presets::KIND,
            "name": card.title,
            "author": "NFUA OS",
            "parts": parts,
        })
    } else {
        presets::builtin_default()
    }
}

/// Width of a row of pills with text widths `widths`, horizontal padding `pad` (both sides
/// together) and `gap` between pills.
pub(crate) fn pill_row_width(widths: &[i32], pad: i32, gap: i32) -> i32 {
    let n = widths.len() as i32;
    widths.iter().sum::<i32>() + pad * n + gap * (n - 1).max(0)
}
