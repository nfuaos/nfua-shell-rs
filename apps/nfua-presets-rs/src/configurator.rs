//! 1:1 native X11 "Start button & wheel" Configurator window (`nfua-presets-rs`).
//!
//! - Exact 1:1 Dark + Light palettes matching `nfua_common.theme.named` & `nfua_presets/ui/*.py`.
//! - Zero-flicker MIT-SHM rendering (`window_geom::create_zero_flicker_window` + `ShmSurface`).
//! - Drift-free `WindowGeomStore::for_app("presets")` save/restore (`"configurator"` key).
//! - HiDPI themed Xcursors (`CursorManager`), discrete wheel coalescing (`WheelCoalescer`),
//!   native X11 clipboard (`ClipboardManager`), F1 About + Unsaved-Changes modal (`dialogs`),
//!   and native dropdown/context menus (`show_context_menu_with_expose`).

use std::f32::consts::PI;
use std::time::{Duration, Instant};

use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::context_menu::{show_context_menu_with_expose, MenuItem, MenuMark};
use nfua_common_rs::dialogs::{self, AboutInfo, UnsavedChoice};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    PhysicalKeys, ShmSurface, XK_DELETE, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN,
    XK_RIGHT, XK_TAB, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore, ZeroFlickerWindow};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ButtonPressEvent, ButtonReleaseEvent, ClientMessageEvent, ConnectionExt, EventMask, KeyButMask,
    KeyPressEvent, MotionNotifyEvent,
};
use x11rb::rust_connection::RustConnection;

use crate::model::{
    self, Ctx, FpsCap, GlowSpec, LogoPattern, LogoPatternsData, Preset, PresetSettings,
    ProgramRule, ANIMS, BYS, EFFECTS_KEY, ICONS, LAYER_ORDER, LOW_CONTRASTS, LOW_CONTRAST_KEY,
    MAX_PRESETS, MIN_PRESETS, NOT_GPU, NOT_YET, NO_RULES, PRIVACY_KEY, QUICK_COLOURS, VERSION,
    WHENS,
};
use crate::wheel_render::{
    draw_circle, draw_logo_cell, draw_pattern_thumb, draw_rounded_box, draw_start_button_preview,
    index_for_angle, mix_rgb, render_wheel_into_surface, HoverTarget, WheelRenderOpts, OUTER_BOUND,
    R_IN, R_OUT,
};

pub const TITLE: &str = "Start button & wheel";
pub const DEFAULT_W_LOGICAL: f32 = 1140.0;
/// Tall enough that the whole Start button tab (effects, logo designer and the
/// "Program rules" card) fits without scrolling; see `start_tab_content_h_logical`.
pub const DEFAULT_H_LOGICAL: f32 = 890.0;
const MIN_W_LOGICAL: f32 = 880.0;
const MIN_H_LOGICAL: f32 = 580.0;
const PT_TO_PX: f32 = 96.0 / 72.0;
const UI_LPX: f32 = 9.0 * PT_TO_PX;
const TITLE_LPX: f32 = 9.3 * PT_TO_PX;
const SMALL_LPX: f32 = 8.4 * PT_TO_PX;

// Window chrome around the tab pane (logical px): outer pad, tab strip, footer.
const CHROME_PAD_LOGICAL: f32 = 10.0;
const CHROME_TAB_H_LOGICAL: f32 = 25.0;
const CHROME_FOOTER_H_LOGICAL: f32 = 32.0;
const CHROME_FOOTER_GAP_LOGICAL: f32 = 8.0;
// Start tab: pane inner padding (top / bottom) and the three cards.
const START_PAD_TOP_LOGICAL: f32 = 12.0;
const START_PAD_BOT_LOGICAL: f32 = 4.0;
const START_CARD1_H_LOGICAL: f32 = 58.0;
const START_CARD2_H_LOGICAL: f32 = 508.0;
const START_LAYERS_EXTRA_H_LOGICAL: f32 = 140.0;
const START_CARD3_H_LOGICAL: f32 = 188.0;
const START_CARD_GAP_LOGICAL: f32 = 10.0;
const START_TAIL_LOGICAL: f32 = 8.0;

/// Full scrollable height of the Start button tab's cards (logical px).
#[cfg(test)]
pub fn start_tab_content_h_logical(layers_expanded: bool) -> f32 {
    START_CARD1_H_LOGICAL
        + START_CARD_GAP_LOGICAL
        + START_CARD2_H_LOGICAL
        + if layers_expanded { START_LAYERS_EXTRA_H_LOGICAL } else { 0.0 }
        + START_CARD_GAP_LOGICAL
        + START_CARD3_H_LOGICAL
        + START_TAIL_LOGICAL
}

/// Visible height of the Start tab's scroll view for a window `win_h` logical px tall.
#[cfg(test)]
pub fn start_tab_view_h_logical(win_h: f32) -> f32 {
    let pane_h = (win_h
        - (CHROME_PAD_LOGICAL + CHROME_TAB_H_LOGICAL)
        - CHROME_FOOTER_H_LOGICAL
        - CHROME_FOOTER_GAP_LOGICAL
        - CHROME_PAD_LOGICAL)
        .max(200.0);
    (pane_h - START_PAD_TOP_LOGICAL - START_PAD_BOT_LOGICAL).max(100.0)
}

/// Top and bottom of the "Program rules" card in scroll content coordinates (logical px).
#[cfg(test)]
pub fn start_rules_card_span_logical(layers_expanded: bool) -> (f32, f32) {
    let top = start_tab_content_h_logical(layers_expanded) - START_TAIL_LOGICAL - START_CARD3_H_LOGICAL;
    (top, top + START_CARD3_H_LOGICAL)
}

const XK_BACKSPACE: u32 = 0xff08;
const XK_F1: u32 = 0xffbe;
const XK_KP_ENTER: u32 = 0xff8d;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigTab {
    Wheel,
    Start,
}

impl ConfigTab {
    pub fn from_str_opt(s: &str) -> Self {
        if s.eq_ignore_ascii_case("start") {
            Self::Start
        } else {
            Self::Wheel
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Wheel => "wheel",
            Self::Start => "start",
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Palette {
    light: bool,
    window: (u8, u8, u8),
    pane: (u8, u8, u8),
    text: (u8, u8, u8),
    dim_text: (u8, u8, u8),
    border: (u8, u8, u8),
    card_border: (u8, u8, u8),
    hover: (u8, u8, u8),
    selection: (u8, u8, u8),
    accent: (u8, u8, u8),
    accent_bg: (u8, u8, u8),
    accent_text: (u8, u8, u8),
    disabled: (u8, u8, u8),
    btn_bg: (u8, u8, u8),
    btn_hover: (u8, u8, u8),
    btn_border: (u8, u8, u8),
    input_bg: (u8, u8, u8),
    tab_inactive: (u8, u8, u8),
    check_bg: (u8, u8, u8),
    check_border: (u8, u8, u8),
}

impl Palette {
    fn from_mode(light: bool, accent_hex: &str) -> Self {
        let accent = model::parse_rgb(accent_hex);
        if light {
            Self {
                light: true,
                window: (0xf0, 0xf0, 0xf0),
                pane: (0xff, 0xff, 0xff),
                text: (0x00, 0x00, 0x00),
                dim_text: (0x57, 0x57, 0x57),
                border: (0xad, 0xad, 0xad),
                card_border: (0xd8, 0xd8, 0xd8),
                hover: (0xe5, 0xf3, 0xff),
                selection: (0xcc, 0xe8, 0xff),
                accent,
                accent_bg: (0x00, 0x67, 0xc0),
                accent_text: (0xff, 0xff, 0xff),
                disabled: (0x6d, 0x6d, 0x6d),
                btn_bg: (0xe1, 0xe1, 0xe1),
                btn_hover: (0xe5, 0xf1, 0xfb),
                btn_border: (0xad, 0xad, 0xad),
                input_bg: (0xff, 0xff, 0xff),
                tab_inactive: (0xe3, 0xe3, 0xe3),
                check_bg: (0xff, 0xff, 0xff),
                check_border: (0x33, 0x33, 0x33),
            }
        } else {
            Self {
                light: false,
                window: (0x20, 0x20, 0x20),
                pane: (0x19, 0x19, 0x19),
                text: (0xff, 0xff, 0xff),
                dim_text: (0xa6, 0xa6, 0xa6),
                border: (0x53, 0x53, 0x53),
                card_border: (0x32, 0x32, 0x32),
                hover: (0x4d, 0x4d, 0x4d),
                selection: (0x77, 0x77, 0x77),
                accent,
                accent_bg: accent,
                accent_text: (0xff, 0xff, 0xff),
                disabled: (0x6d, 0x6d, 0x6d),
                btn_bg: (0x33, 0x33, 0x33),
                btn_hover: (0x3d, 0x3d, 0x3d),
                btn_border: (0x85, 0x85, 0x85),
                input_bg: (0x24, 0x24, 0x24),
                tab_inactive: (0x2b, 0x2b, 0x2b),
                check_bg: (0x1a, 0x1a, 0x1a),
                check_border: (0xc8, 0xc8, 0xc8),
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Rect {
    fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }
    fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusField {
    None,
    PresetName,
    PatternName,
    RuleProgram,
    FilterInput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HitId {
    Tab(ConfigTab),
    // Footer
    BtnDefaults,
    BtnApply,
    BtnSave,
    BtnClose,
    // Filter
    FilterInput,
    FilterClear,
    // Wheel tab
    PresetRow(usize),
    PresetAdd,
    PresetRemove,
    PresetUp,
    PresetDown,
    InputPresetName,
    BtnColour,
    ComboIcon,
    BtnPicture,
    BtnUseIcon,
    ChkShowText,
    ChkRestore,
    ComboCompositor,
    ComboGameMode,
    ComboGameModeCpu,
    ComboFpsCap,
    SpinFpsCapUp,
    SpinFpsCapDown,
    SpinFpsCapBody,
    ComboVsync,
    ComboGpuWatts,
    SpinGpuWattsUp,
    SpinGpuWattsDown,
    SpinGpuWattsBody,
    ComboPowerPlan,
    SegPrevDark,
    SegPrevLight,
    WheelPreviewArea,
    // Start tab
    ChkEffects,
    ChkPrivacy,
    PatternRow(usize),
    PatNew,
    PatDup,
    PatDel,
    InputPatternName,
    LogoTile(usize),
    BrushMode(usize),    // 0=Menu, 1=Base, 2=Ink, 3=Accent, 4=Off
    BrushQuick(usize),   // 0..7
    BrushCustom,
    ComboOffTiles,
    ComboLowContrast,
    ChkGlow,
    ComboGlowCol,
    SpinGlowStrUp,
    SpinGlowStrDown,
    SpinGlowStrBody,
    SpinGlowSizeUp,
    SpinGlowSizeDown,
    SpinGlowSizeBody,
    ComboAnim,
    SpinPeriodUp,
    SpinPeriodDown,
    SpinPeriodBody,
    SegStyleClassic,
    SegStyleModern,
    ToggleLayers,
    RuleRow(usize),
    RuleAdd,
    RuleDel,
    RuleUp,
    RuleDown,
    ChkRuleEnabled,
    ComboRuleBy,
    InputRuleProgram,
    BtnRunningProgs,
    ComboRuleWhen,
    ComboRulePattern,
}

#[derive(Debug, Clone, Copy)]
struct HitBox {
    rect: Rect,
    id: HitId,
    cursor: CursorKind,
    enabled: bool,
}

pub enum ConfigAction {
    None,
    Closed,
    ApplyPreset(Preset),
}

pub struct Configurator {
    pub win: ZeroFlickerWindow,
    pub surface: ShmSurface,
    pub geom_store: Option<WindowGeomStore>,
    pub w: u32,
    pub h: u32,
    pub scale: f32,
    pub tab: ConfigTab,
    pub quiet_close: bool,
    pub paints: u64,
    pub light_theme: bool,
    pub accent_hex: String,

    // Shared context
    pub ctx: Ctx,
    pub hz: Option<u32>,
    pub vrr: bool,
    pub automation_gate: Option<&'static str>,

    // Wheel tab state
    pub items: Vec<Preset>,
    pub saved_items: Vec<Preset>,
    pub cur_preset: usize,
    pub active_id: Option<String>,
    pub preview_light: bool,
    pub wheel_hover: HoverTarget,
    pub fps_cap_spin: u32,
    pub gpu_watts_spin: u32,

    // Start button tab state
    pub logo_data: LogoPatternsData,
    pub saved_logo_data: LogoPatternsData,
    pub cur_pat_id: String,
    pub cur_rule: Option<usize>,
    pub effects: bool,
    pub privacy: bool,
    pub low_contrast: String,
    pub saved_switches: (bool, bool, String),
    pub active_brush: Option<String>, // None = Menu
    pub bar_style: String,            // "classic" | "modern"
    pub layers_expanded: bool,
    pub start_scroll_y: i32,
    pub start_max_scroll: i32,
    start_sb: Option<VScrollbar>,
    start_sb_drag: Option<i32>,
    start_sb_hover: bool,
    pub anim_phase: f32,
    pub last_anim_tick: Instant,

    // Search/filter (Ctrl+F)
    pub filter_open: bool,
    pub filter_text: String,

    // UI interaction state
    pub status_text: String,
    focus: FocusField,
    caret: usize,
    hover_hit: Option<HitId>,
    hits: Vec<HitBox>,
    wheel_preview_rect: Rect,
    cursors: CursorManager,
    wheel_coalescer: WheelCoalescer,
    clipboard: Option<ClipboardManager>,
    pub needs_repaint: bool,
}

impl Configurator {
    pub fn open(
        conn: &RustConnection,
        screen_num: usize,
        text: &mut Option<TextEngine>,
        icons: &mut IconLoader,
        scale: f32,
        tab: ConfigTab,
        theme_setting: &str,
    ) -> Result<Self, String> {
        let geom_store = WindowGeomStore::for_app(model::ID).ok();
        let def_w = (DEFAULT_W_LOGICAL * scale).round() as u32;
        let def_h = (DEFAULT_H_LOGICAL * scale).round() as u32;
        let min_w = (MIN_W_LOGICAL * scale).round() as u32;
        let min_h = (MIN_H_LOGICAL * scale).round() as u32;
        let screen = &conn.setup().roots[screen_num];
        let def_x = ((screen.width_in_pixels as i32 - def_w as i32) / 2).max(0);
        let def_y = ((screen.height_in_pixels as i32 - def_h as i32) / 2).max(0);
        let saved = geom_store
            .as_ref()
            .and_then(|s| s.load("configurator", scale))
            .unwrap_or_else(|| SavedGeom::new(def_x, def_y, def_w, def_h, false, scale));
        let (x, y, w, h) = window_geom::clamp_to_workarea(
            conn,
            screen_num,
            saved.x,
            saved.y,
            saved.w,
            saved.h,
            min_w,
            min_h,
        );
        let mask = EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW
            | EventMask::FOCUS_CHANGE;
        let win = window_geom::create_zero_flicker_window(
            conn, screen_num, x, y, w, h, min_w, min_h, None, mask,
        )?;
        window_geom::set_window_title(conn, win.window, TITLE);
        window_geom::set_wm_class(conn, win.window, model::APP, model::APP);

        let snap_theme = theme::current_theme();
        let light_theme = match theme_setting {
            "light" => true,
            "dark" => false,
            _ => snap_theme.apps_mode == ThemeMode::Light,
        };
        let accent_hex = snap_theme.accent.clone();

        let mut ctx = Ctx::new();
        let hz = ctx.refresh();
        let vrr = ctx.vrr_active();
        let automation_gate = model::gate(Some(&ctx.env));

        let (items, load_err) = model::load_presets();
        let saved_items = items.clone();
        let state = model::read_state();
        let active_id = state.get("active").and_then(Value::as_str).map(String::from);

        let (logo_data, logo_err) = model::load_logo_patterns();
        let saved_logo_data = logo_data.clone();
        let cur_pat_id = logo_data
            .builtins
            .first()
            .map(|p| p.id.clone())
            .unwrap_or_else(|| "builtin:base".into());
        let cur_rule = if logo_data.rules.is_empty() {
            None
        } else {
            Some(0)
        };
        let effects = model::taskbar_get_bool(&ctx, EFFECTS_KEY, true);
        let privacy = model::taskbar_get_bool(&ctx, PRIVACY_KEY, false);
        let lc_raw = model::taskbar_get_str(&ctx, LOW_CONTRAST_KEY, "outline");
        let low_contrast = if LOW_CONTRASTS.contains(&lc_raw.as_str()) {
            lc_raw
        } else {
            "outline".into()
        };

        let mut surface = ShmSurface::new(conn);
        surface.ensure_size(conn, w, h);

        let mut cfg = Self {
            win,
            surface,
            geom_store,
            w,
            h,
            scale,
            tab,
            quiet_close: false,
            paints: 0,
            light_theme,
            accent_hex,
            ctx,
            hz,
            vrr,
            automation_gate,
            items,
            saved_items,
            cur_preset: 0,
            active_id,
            preview_light: light_theme,
            wheel_hover: HoverTarget::None,
            fps_cap_spin: 120,
            gpu_watts_spin: 200,
            logo_data,
            saved_logo_data,
            cur_pat_id,
            cur_rule,
            effects,
            privacy,
            low_contrast: low_contrast.clone(),
            saved_switches: (effects, privacy, low_contrast),
            active_brush: None,
            bar_style: "classic".into(),
            layers_expanded: false,
            start_scroll_y: 0,
            start_max_scroll: 0,
            start_sb: None,
            start_sb_drag: None,
            start_sb_hover: false,
            anim_phase: 0.0,
            last_anim_tick: Instant::now(),
            filter_open: false,
            filter_text: String::new(),
            status_text: load_err.or(logo_err).unwrap_or_default(),
            focus: FocusField::None,
            caret: 0,
            hover_hit: None,
            hits: Vec::new(),
            wheel_preview_rect: Rect::default(),
            cursors: CursorManager::new(conn, screen_num, scale),
            wheel_coalescer: WheelCoalescer::new(),
            clipboard: ClipboardManager::new(conn).ok(),
            needs_repaint: true,
        };
        cfg.sync_spinboxes_from_current();
        // Pre-paint before map_window for zero-flash startup!
        cfg.paint(conn, text, icons);
        let _ = conn.map_window(win.window);
        let _ = cfg.surface.present(conn, win.window, win.gc, win.depth);
        let _ = conn.flush();
        Ok(cfg)
    }

    pub fn update_theme(&mut self, theme_setting: &str) {
        let snap = theme::current_theme();
        self.light_theme = match theme_setting {
            "light" => true,
            "dark" => false,
            _ => snap.apps_mode == ThemeMode::Light,
        };
        self.accent_hex = snap.accent;
        self.needs_repaint = true;
    }

    pub fn show_tab(&mut self, tab: ConfigTab) {
        if self.tab != tab {
            self.tab = tab;
            self.focus = FocusField::None;
            self.needs_repaint = true;
        }
    }

    pub fn wheel_dirty(&self) -> bool {
        self.items != self.saved_items
    }

    pub fn start_dirty(&self) -> bool {
        self.logo_data != self.saved_logo_data
            || (self.effects, self.privacy, self.low_contrast.clone()) != self.saved_switches
    }

    pub fn any_dirty(&self) -> bool {
        self.wheel_dirty() || self.start_dirty()
    }

    pub fn is_animated(&self) -> bool {
        if self.tab != ConfigTab::Start {
            return false;
        }
        if let Some(p) = self.current_pattern() {
            return p.glow.is_some() && p.anim != "none";
        }
        false
    }

    pub fn tick_animation(&mut self) -> bool {
        if !self.is_animated() {
            return false;
        }
        let now = Instant::now();
        let dt_ms = now.duration_since(self.last_anim_tick).as_secs_f32() * 1000.0;
        if dt_ms < 35.0 {
            return false;
        }
        self.last_anim_tick = now;
        let period = self
            .current_pattern()
            .map(|p| p.period_ms.max(600) as f32)
            .unwrap_or(2400.0);
        self.anim_phase = (self.anim_phase + dt_ms / period) % 1.0;
        self.needs_repaint = true;
        true
    }

    fn glow_scale(&self) -> f32 {
        let Some(p) = self.current_pattern() else {
            return 1.0;
        };
        if p.glow.is_none() || p.anim == "none" {
            return 1.0;
        }
        let wave = 0.5 - 0.5 * (2.0 * PI * self.anim_phase).cos();
        if p.anim == "pulse" {
            0.20 + 0.80 * wave
        } else {
            0.45 + 0.55 * wave
        }
    }

    fn sync_spinboxes_from_current(&mut self) {
        if let Some(p) = self.items.get(self.cur_preset) {
            if let Some(FpsCap::Fixed(n)) = p.settings.fps_cap {
                if n > 0 {
                    self.fps_cap_spin = n.clamp(1, 1000);
                }
            }
            if let Some(w) = p.settings.gpu_watts {
                self.gpu_watts_spin = w.clamp(30, 1000);
            }
        }
    }

    fn update_dirty_status(&mut self) {
        let dirty = match self.tab {
            ConfigTab::Wheel => self.wheel_dirty(),
            ConfigTab::Start => self.start_dirty(),
        };
        self.status_text = if dirty {
            "Changed: not saved yet.".into()
        } else {
            String::new()
        };
    }

    fn all_patterns(&self) -> Vec<&LogoPattern> {
        let mut out: Vec<&LogoPattern> = self.logo_data.builtins.iter().collect();
        out.extend(self.logo_data.patterns.iter());
        out
    }

    fn current_pattern(&self) -> Option<&LogoPattern> {
        self.logo_data
            .patterns
            .iter()
            .find(|p| p.id == self.cur_pat_id)
            .or_else(|| {
                self.logo_data
                    .builtins
                    .iter()
                    .find(|p| p.id == self.cur_pat_id)
            })
            .or_else(|| self.logo_data.builtins.first())
    }

    fn current_pattern_mut(&mut self) -> Option<&mut LogoPattern> {
        let id = self.cur_pat_id.clone();
        self.logo_data.patterns.iter_mut().find(|p| p.id == id)
    }

    fn is_current_pattern_builtin(&self) -> bool {
        self.logo_data.builtins.iter().any(|p| p.id == self.cur_pat_id)
    }

    fn pattern_name_by_id(&self, pid: &str) -> String {
        self.logo_data
            .patterns
            .iter()
            .chain(self.logo_data.builtins.iter())
            .find(|p| p.id == pid)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| pid.to_string())
    }

    pub fn save_geometry(&self, conn: &RustConnection) {
        if let Some(ref store) = self.geom_store {
            if let Some((ox, oy, ow, oh)) =
                window_geom::query_outer_geometry(conn, self.win.root, self.win.window)
            {
                let max = window_geom::is_maximized(conn, self.win.window);
                let _ = store.save("configurator", SavedGeom::new(ox, oy, ow, oh, max, self.scale));
            }
        }
    }

    pub fn destroy(mut self, conn: &RustConnection) {
        self.save_geometry(conn);
        self.cursors.release(conn);
        self.surface.release(conn);
        let _ = conn.destroy_window(self.win.window);
        let _ = conn.free_gc(self.win.gc);
        let _ = conn.flush();
    }

    pub fn status_json(&self) -> Value {
        let mut glow_map = serde_json::Map::new();
        for p in &self.items {
            glow_map.insert(
                p.id.clone(),
                model::glow_colour(p)
                    .map(Value::String)
                    .unwrap_or(Value::Null),
            );
        }
        json!({
            "visible": true,
            "title": TITLE,
            "tab": self.tab.as_str(),
            "presets": self.items.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            "current": self.cur_preset,
            "changed": self.wheel_dirty(),
            "status": self.status_text,
            "glow": glow_map,
            "paints": self.paints,
            "start": {
                "patterns": self.all_patterns().iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
                "current": self.cur_pat_id,
                "rules": self.logo_data.rules.len(),
                "effects": self.effects,
                "privacy": self.privacy,
                "low_contrast": self.low_contrast,
                "changed": self.start_dirty(),
            }
        })
    }

    // -----------------------------------------------------------------------
    // Save / Actions
    // -----------------------------------------------------------------------

    pub fn save_wheel(&mut self) -> bool {
        match model::save_presets(&self.items) {
            Ok(clean) => {
                self.items = clean;
                self.saved_items = self.items.clone();
                self.status_text = "Saved.".into();
                self.needs_repaint = true;
                true
            }
            Err(e) => {
                self.status_text = format!("Not saved: {e}");
                self.needs_repaint = true;
                false
            }
        }
    }

    pub fn save_start(&mut self) -> bool {
        if let Err(e) = model::save_logo_patterns(&self.logo_data) {
            self.status_text = format!("Not saved: {e}");
            self.needs_repaint = true;
            return false;
        }
        self.saved_logo_data = self.logo_data.clone();
        let mut notes = Vec::new();
        if self.effects != self.saved_switches.0 {
            let (ok, d) = model::taskbar_set_setting(&self.ctx, EFFECTS_KEY, &json!(self.effects));
            if !ok {
                notes.push(format!("{EFFECTS_KEY} not set ({d})"));
            }
        }
        if self.privacy != self.saved_switches.1 {
            let (ok, d) = model::taskbar_set_setting(&self.ctx, PRIVACY_KEY, &json!(self.privacy));
            if !ok {
                notes.push(format!("{PRIVACY_KEY} not set ({d})"));
            }
        }
        if self.low_contrast != self.saved_switches.2 {
            let (ok, d) =
                model::taskbar_set_setting(&self.ctx, LOW_CONTRAST_KEY, &json!(self.low_contrast));
            if !ok {
                notes.push(format!("{LOW_CONTRAST_KEY} not set ({d})"));
            }
        }
        if !notes.is_empty() {
            self.status_text = format!("Saved the patterns; {}.", notes.join("; "));
            self.needs_repaint = true;
            return false;
        }
        self.saved_switches = (self.effects, self.privacy, self.low_contrast.clone());
        self.status_text = "Saved.".into();
        self.needs_repaint = true;
        true
    }

    fn save_active(&mut self) -> bool {
        match self.tab {
            ConfigTab::Wheel => self.save_wheel(),
            ConfigTab::Start => self.save_start(),
        }
    }

    pub fn try_close(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        text: &mut Option<TextEngine>,
        icons: &mut IconLoader,
    ) -> bool {
        if !self.any_dirty() || self.quiet_close {
            return true;
        }
        let Some(eng) = text.as_mut() else {
            return true;
        };
        let mut dirty_names = Vec::new();
        if self.wheel_dirty() {
            dirty_names.push("the wheel");
        }
        if self.start_dirty() {
            dirty_names.push("the Start button");
        }
        let doc_label = dirty_names.join(" and ");
        let choice = dialogs::show_unsaved_changes_dialog(
            conn,
            screen_num,
            self.win.window,
            eng,
            self.scale,
            self.light_theme,
            &doc_label,
            &mut || {
                let _ = self
                    .surface
                    .present(conn, self.win.window, self.win.gc, self.win.depth);
                let _ = conn.flush();
            },
        );
        match choice {
            UnsavedChoice::Cancel => {
                self.paint(conn, text, icons);
                false
            }
            UnsavedChoice::DontSave => true,
            UnsavedChoice::Save => {
                if self.wheel_dirty() && !self.save_wheel() {
                    self.tab = ConfigTab::Wheel;
                    self.paint(conn, text, icons);
                    return false;
                }
                if self.start_dirty() && !self.save_start() {
                    self.tab = ConfigTab::Start;
                    self.paint(conn, text, icons);
                    return false;
                }
                true
            }
        }
    }

    fn show_about(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        text: &mut Option<TextEngine>,
        icons: &mut IconLoader,
    ) {
        if let Some(eng) = text.as_mut() {
            dialogs::show_about_dialog(
                conn,
                screen_num,
                self.win.window,
                eng,
                self.scale,
                self.light_theme,
                &AboutInfo {
                    app_name: model::DISPLAY_NAME,
                    version: VERSION,
                    summary: "Split Arc Blades radial preset wheel and Start button designer.",
                    bullets: &[
                        "Instant middle-click preset wheel with 2 to 6 customizable blades",
                        "Atomic snapshot & restore for Proton, MangoHud, compositor & power plans",
                        "3×3 Start button logo designer with per-program rules and live previews",
                    ],
                    shortcuts: &[
                        ("1–6", "Pick preset on wheel"),
                        ("Esc", "Close wheel or dialog"),
                        ("Ctrl+S", "Save active tab"),
                        ("Ctrl+F", "Filter presets or patterns"),
                        ("F1", "About Performance Presets"),
                    ],
                    footer: "NFUA OS",
                },
                &mut || {
                    let _ = self
                        .surface
                        .present(conn, self.win.window, self.win.gc, self.win.depth);
                    let _ = conn.flush();
                },
            );
        }
        self.paint(conn, text, icons);
    }

    // -----------------------------------------------------------------------
    // Event Handling
    // -----------------------------------------------------------------------

    pub fn handle_configure(&mut self, conn: &RustConnection, w: u32, h: u32) {
        if w > 0 && h > 0 && (w != self.w || h != self.h) {
            self.w = w;
            self.h = h;
            self.surface.ensure_size(conn, w, h);
            self.needs_repaint = true;
        }
    }

    pub fn handle_client_message(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        ev: &ClientMessageEvent,
        text: &mut Option<TextEngine>,
        icons: &mut IconLoader,
    ) -> ConfigAction {
        if ev.type_ == self.win.wm_protocols && ev.data.as_data32()[0] == self.win.wm_delete_window
        {
            if self.try_close(conn, screen_num, text, icons) {
                return ConfigAction::Closed;
            }
        }
        ConfigAction::None
    }

    pub fn handle_selection_request(
        &mut self,
        conn: &RustConnection,
        req: &x11rb::protocol::xproto::SelectionRequestEvent,
    ) {
        if let Some(ref clip) = self.clipboard {
            clip.handle_selection_request(conn, req);
        }
    }

    pub fn handle_selection_clear(&mut self, ev: &x11rb::protocol::xproto::SelectionClearEvent) {
        if let Some(ref mut clip) = self.clipboard {
            clip.handle_selection_clear(ev);
        }
    }

    fn hit_at(&self, px: i32, py: i32) -> Option<HitBox> {
        for hb in self.hits.iter().rev() {
            if hb.rect.contains(px, py) {
                return Some(*hb);
            }
        }
        None
    }

    fn wheel_preview_slice_at(&self, px: i32, py: i32) -> Option<usize> {
        let r = self.wheel_preview_rect;
        if !r.contains(px, py) || self.items.is_empty() {
            return None;
        }
        let cx = r.x as f32 + r.w as f32 * 0.5;
        let cy = r.y as f32 + r.h as f32 * 0.5;
        let dx = px as f32 - cx;
        let dy = py as f32 - cy;
        let dist = (dx * dx + dy * dy).sqrt();
        let sc = r.w as f32 / (2.0 * OUTER_BOUND);
        if dist < R_IN * sc || dist > R_OUT * sc {
            return None;
        }
        let ang = (-dy).atan2(dx).to_degrees().rem_euclid(360.0);
        let order = model::wheel_order(&self.items);
        Some(index_for_angle(order.len(), ang))
    }

    pub fn handle_motion(&mut self, conn: &RustConnection, ev: &MotionNotifyEvent) {
        let px = ev.event_x as i32;
        let py = ev.event_y as i32;
        if let (Some(grab), Some(sb)) = (self.start_sb_drag, self.start_sb) {
            let ns = sb.drag_scroll(py, grab);
            if ns != self.start_scroll_y {
                self.start_scroll_y = ns;
                self.needs_repaint = true;
            }
            return;
        }
        let next_sb_hov = self.tab == ConfigTab::Start
            && self.start_sb.is_some_and(|sb| sb.hit_track(px, py));
        if next_sb_hov != self.start_sb_hover {
            self.start_sb_hover = next_sb_hov;
            self.needs_repaint = true;
        }
        let hb = if next_sb_hov { None } else { self.hit_at(px, py) };
        let new_id = hb.filter(|b| b.enabled).map(|b| b.id);
        let mut cursor = hb
            .filter(|b| b.enabled)
            .map(|b| b.cursor)
            .unwrap_or(CursorKind::Arrow);

        if self.tab == ConfigTab::Wheel {
            let new_wh = match self.wheel_preview_slice_at(px, py) {
                Some(idx) => {
                    cursor = CursorKind::Pointer;
                    HoverTarget::Slice(idx)
                }
                None => HoverTarget::None,
            };
            if new_wh != self.wheel_hover {
                self.wheel_hover = new_wh;
                self.needs_repaint = true;
            }
        }
        if new_id != self.hover_hit {
            self.hover_hit = new_id;
            self.needs_repaint = true;
        }
        self.cursors.set(conn, self.win.window, cursor);
    }

    pub fn handle_button_release(&mut self, ev: &ButtonReleaseEvent) {
        if ev.detail == 1 && self.start_sb_drag.take().is_some() {
            let px = ev.event_x as i32;
            let py = ev.event_y as i32;
            self.start_sb_hover = self.tab == ConfigTab::Start
                && self.start_sb.is_some_and(|sb| sb.hit_track(px, py));
            self.needs_repaint = true;
        }
    }

    pub fn handle_leave(&mut self, conn: &RustConnection) {
        let mut ch = false;
        if self.hover_hit.is_some() || self.wheel_hover != HoverTarget::None {
            self.hover_hit = None;
            self.wheel_hover = HoverTarget::None;
            ch = true;
        }
        if self.start_sb_drag.is_none() && self.start_sb_hover {
            self.start_sb_hover = false;
            ch = true;
        }
        if ch {
            self.needs_repaint = true;
        }
        self.cursors.set(conn, self.win.window, CursorKind::Arrow);
    }

    fn popup_menu(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        text: &mut Option<TextEngine>,
        icons: &mut IconLoader,
        items: &[MenuItem],
        root_x: i32,
        root_y: i32,
    ) -> Option<String> {
        let eng = text.as_mut()?;
        let res = show_context_menu_with_expose(
            conn,
            screen_num,
            eng,
            icons,
            items,
            root_x,
            root_y,
            self.scale,
            None,
            Some(self.light_theme),
            Some(&mut || {
                let _ = self
                    .surface
                    .present(conn, self.win.window, self.win.gc, self.win.depth);
                let _ = conn.flush();
            }),
        );
        self.needs_repaint = true;
        res
    }

    fn rect_bottom_left_root(&self, conn: &RustConnection, r: Rect) -> (i32, i32) {
        if let Ok(ck) = conn.translate_coordinates(
            self.win.window,
            self.win.root,
            r.x as i16,
            (r.y + r.h) as i16,
        ) {
            if let Ok(rep) = ck.reply() {
                return (rep.dst_x as i32, rep.dst_y as i32);
            }
        }
        (r.x, r.y + r.h)
    }

    fn active_text_mut(&mut self) -> Option<(&mut String, usize)> {
        match self.focus {
            FocusField::PresetName => self.items.get_mut(self.cur_preset).map(|p| (&mut p.name, 32)),
            FocusField::PatternName => {
                if self.is_current_pattern_builtin() {
                    None
                } else {
                    self.current_pattern_mut().map(|p| (&mut p.name, 60))
                }
            }
            FocusField::RuleProgram => self
                .cur_rule
                .and_then(|i| self.logo_data.rules.get_mut(i))
                .map(|r| (&mut r.value, 256)),
            FocusField::FilterInput => Some((&mut self.filter_text, 64)),
            FocusField::None => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn handle_button_press(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        ev: &ButtonPressEvent,
        text: &mut Option<TextEngine>,
        icons: &mut IconLoader,
    ) -> ConfigAction {
        let px = ev.event_x as i32;
        let py = ev.event_y as i32;

        // Wheel events (Buttons 4/5/6/7) via WheelCoalescer
        if let Some(dir) = WheelCoalescer::dir_from_button(ev.detail) {
            // Spin boxes step once per physical notch; the page scrolls on every event.
            let delta = dir;
            if let Some(hb) = self.hit_at(px, py) {
                let is_spin = matches!(
                    hb.id,
                    HitId::SpinFpsCapBody
                        | HitId::SpinFpsCapUp
                        | HitId::SpinFpsCapDown
                        | HitId::SpinGpuWattsBody
                        | HitId::SpinGpuWattsUp
                        | HitId::SpinGpuWattsDown
                        | HitId::SpinGlowStrBody
                        | HitId::SpinGlowStrUp
                        | HitId::SpinGlowStrDown
                        | HitId::SpinGlowSizeBody
                        | HitId::SpinGlowSizeUp
                        | HitId::SpinGlowSizeDown
                        | HitId::SpinPeriodBody
                        | HitId::SpinPeriodUp
                        | HitId::SpinPeriodDown
                );
                if hb.enabled {
                    if is_spin && !self.wheel_coalescer.accept(dir, ev.time) {
                        return ConfigAction::None;
                    }
                    match hb.id {
                        HitId::SpinFpsCapBody | HitId::SpinFpsCapUp | HitId::SpinFpsCapDown => {
                            self.step_fps_cap(delta * 5);
                            return ConfigAction::None;
                        }
                        HitId::SpinGpuWattsBody | HitId::SpinGpuWattsUp | HitId::SpinGpuWattsDown => {
                            self.step_gpu_watts(delta * 5);
                            return ConfigAction::None;
                        }
                        HitId::SpinGlowStrBody | HitId::SpinGlowStrUp | HitId::SpinGlowStrDown => {
                            self.step_glow_strength(delta * 5);
                            return ConfigAction::None;
                        }
                        HitId::SpinGlowSizeBody | HitId::SpinGlowSizeUp | HitId::SpinGlowSizeDown => {
                            self.step_glow_size(delta * 5);
                            return ConfigAction::None;
                        }
                        HitId::SpinPeriodBody | HitId::SpinPeriodUp | HitId::SpinPeriodDown => {
                            self.step_period(delta * 100);
                            return ConfigAction::None;
                        }
                        _ => {}
                    }
                }
            }
            if self.tab == ConfigTab::Start && self.start_max_scroll > 0 {
                let step = (18.0 * self.scale).round() as i32;
                self.start_scroll_y = (self.start_scroll_y - delta * step).clamp(0, self.start_max_scroll);
                self.needs_repaint = true;
            }
            return ConfigAction::None;
        }

        // Right click context menus
        if ev.detail == 3 {
            let rx = ev.root_x as i32;
            let ry = ev.root_y as i32;
            if let Some(hb) = self.hit_at(px, py) {
                match hb.id {
                    HitId::LogoTile(idx) if hb.enabled => {
                        self.open_tile_menu(conn, screen_num, text, icons, idx, rx, ry);
                        return ConfigAction::None;
                    }
                    HitId::PresetRow(idx) => {
                        if idx < self.items.len() {
                            self.cur_preset = idx;
                            self.sync_spinboxes_from_current();
                            let can_del = self.items.len() > MIN_PRESETS;
                            let can_up = idx > 0;
                            let can_down = idx + 1 < self.items.len();
                            let can_apply = self.automation_gate.is_none();
                            let menu = vec![
                                MenuItem::action("apply", "Apply now").with_enabled(can_apply),
                                MenuItem::Separator,
                                MenuItem::action("up", "Move Up").with_enabled(can_up),
                                MenuItem::action("down", "Move Down").with_enabled(can_down),
                                MenuItem::Separator,
                                MenuItem::action("remove", "Remove")
                                    .with_enabled(can_del)
                                    .with_danger(),
                            ];
                            if let Some(act) =
                                self.popup_menu(conn, screen_num, text, icons, &menu, rx, ry)
                            {
                                match act.as_str() {
                                    "apply" => return self.trigger_apply_now(),
                                    "up" => self.move_preset(-1),
                                    "down" => self.move_preset(1),
                                    "remove" => self.remove_preset(),
                                    _ => {}
                                }
                            }
                        }
                        return ConfigAction::None;
                    }
                    HitId::InputPresetName
                    | HitId::InputPatternName
                    | HitId::InputRuleProgram
                    | HitId::FilterInput => {
                        self.focus = match hb.id {
                            HitId::InputPresetName => FocusField::PresetName,
                            HitId::InputPatternName => FocusField::PatternName,
                            HitId::InputRuleProgram => FocusField::RuleProgram,
                            _ => FocusField::FilterInput,
                        };
                        let menu = vec![
                            MenuItem::action("cut", "Cut").with_shortcut("Ctrl+X"),
                            MenuItem::action("copy", "Copy").with_shortcut("Ctrl+C"),
                            MenuItem::action("paste", "Paste").with_shortcut("Ctrl+V"),
                            MenuItem::Separator,
                            MenuItem::action("clear", "Clear"),
                        ];
                        if let Some(act) =
                            self.popup_menu(conn, screen_num, text, icons, &menu, rx, ry)
                        {
                            self.run_text_edit_cmd(conn, &act);
                        }
                        return ConfigAction::None;
                    }
                    _ => {}
                }
            }
            return ConfigAction::None;
        }

        if ev.detail != 1 {
            return ConfigAction::None;
        }

        if self.tab == ConfigTab::Start {
            if let Some(sb) = self.start_sb {
                if let Some((grab, jump)) = sb.on_press(px, py) {
                    self.start_sb_drag = Some(grab);
                    self.start_sb_hover = true;
                    if let Some(ns) = jump {
                        self.start_scroll_y = ns;
                    }
                    self.needs_repaint = true;
                    return ConfigAction::None;
                }
            }
        }

        let Some(hb) = self.hit_at(px, py) else {
            self.focus = FocusField::None;
            self.needs_repaint = true;
            return ConfigAction::None;
        };
        if !hb.enabled {
            return ConfigAction::None;
        }

        // Clear text focus unless clicking a text input
        if !matches!(
            hb.id,
            HitId::InputPresetName
                | HitId::InputPatternName
                | HitId::InputRuleProgram
                | HitId::FilterInput
        ) {
            self.focus = FocusField::None;
        }

        match hb.id {
            HitId::Tab(t) => self.show_tab(t),
            HitId::BtnDefaults => {
                self.items = model::default_presets();
                self.cur_preset = 0;
                self.sync_spinboxes_from_current();
                self.update_dirty_status();
                self.needs_repaint = true;
            }
            HitId::BtnApply => return self.trigger_apply_now(),
            HitId::BtnSave => {
                self.save_active();
            }
            HitId::BtnClose => {
                if self.try_close(conn, screen_num, text, icons) {
                    return ConfigAction::Closed;
                }
            }
            HitId::FilterInput => {
                self.focus = FocusField::FilterInput;
                self.caret = self.filter_text.chars().count();
                self.needs_repaint = true;
            }
            HitId::FilterClear => {
                self.filter_text.clear();
                self.filter_open = false;
                self.focus = FocusField::None;
                self.needs_repaint = true;
            }
            // Wheel tab
            HitId::PresetRow(i) => {
                if i < self.items.len() {
                    self.cur_preset = i;
                    self.sync_spinboxes_from_current();
                    self.needs_repaint = true;
                }
            }
            HitId::PresetAdd => self.add_preset(),
            HitId::PresetRemove => self.remove_preset(),
            HitId::PresetUp => self.move_preset(-1),
            HitId::PresetDown => self.move_preset(1),
            HitId::InputPresetName => {
                self.focus = FocusField::PresetName;
                self.caret = self
                    .items
                    .get(self.cur_preset)
                    .map(|p| p.name.chars().count())
                    .unwrap_or(0);
                self.needs_repaint = true;
            }
            HitId::BtnColour => {
                let (rx, ry) = self.rect_bottom_left_root(conn, hb.rect);
                let cur_col = self
                    .items
                    .get(self.cur_preset)
                    .map(|p| p.colour.clone())
                    .unwrap_or_else(|| "#ff374b".into());
                let presets_cols = [
                    ("Crimson Red (#ff374b)", "#ff374b"),
                    ("Electric Violet (#a855f7)", "#a855f7"),
                    ("Pure White / Slate (#ffffff)", "#ffffff"),
                    ("Sky Blue (#38bdf8)", "#38bdf8"),
                    ("Emerald Green (#16c60c)", "#16c60c"),
                    ("Amber Orange (#ff7a00)", "#ff7a00"),
                    ("Gold Yellow (#f59e0b)", "#f59e0b"),
                    ("Teal Cyan (#14b8a6)", "#14b8a6"),
                    ("Royal Blue (#0078d7)", "#0078d7"),
                    ("Soft Purple (#8764b8)", "#8764b8"),
                    ("Rose Pink (#ec4899)", "#ec4899"),
                ];
                let menu: Vec<MenuItem> = presets_cols
                    .iter()
                    .map(|&(label, hex)| {
                        MenuItem::action(hex, label).with_mark(if cur_col.eq_ignore_ascii_case(hex) {
                            MenuMark::Radio
                        } else {
                            MenuMark::None
                        })
                    })
                    .collect();
                if let Some(hex) = self.popup_menu(conn, screen_num, text, icons, &menu, rx, ry) {
                    if let Some(p) = self.items.get_mut(self.cur_preset) {
                        p.colour = hex;
                    }
                    self.update_dirty_status();
                }
            }
            HitId::ComboIcon => {
                let (rx, ry) = self.rect_bottom_left_root(conn, hb.rect);
                let cur_ic = self
                    .items
                    .get(self.cur_preset)
                    .map(|p| p.icon.clone())
                    .unwrap_or_default();
                let menu: Vec<MenuItem> = ICONS
                    .iter()
                    .map(|&slot| {
                        MenuItem::action(slot, model::icon_title(slot)).with_mark(if cur_ic == slot {
                            MenuMark::Radio
                        } else {
                            MenuMark::None
                        })
                    })
                    .collect();
                if let Some(slot) = self.popup_menu(conn, screen_num, text, icons, &menu, rx, ry) {
                    if let Some(p) = self.items.get_mut(self.cur_preset) {
                        p.icon = slot;
                    }
                    self.update_dirty_status();
                }
            }
            HitId::BtnPicture => {
                // Offer Pictures directory image picker via menu (zero external dialog freeze)
                let (rx, ry) = self.rect_bottom_left_root(conn, hb.rect);
                let pic_dir = nfua_common_rs::paths::home_dir().join("Pictures");
                let mut menu = Vec::new();
                if let Ok(rd) = std::fs::read_dir(&pic_dir) {
                    let mut files: Vec<_> = rd
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| {
                            p.is_file()
                                && p.extension()
                                    .and_then(|s| s.to_str())
                                    .is_some_and(|ext| {
                                        matches!(
                                            ext.to_ascii_lowercase().as_str(),
                                            "png" | "svg" | "jpg" | "jpeg"
                                        )
                                    })
                        })
                        .collect();
                    files.sort();
                    for f in files.into_iter().take(12) {
                        let lbl = f.file_name().and_then(|s| s.to_str()).unwrap_or("image");
                        menu.push(MenuItem::action(f.to_string_lossy().to_string(), lbl));
                    }
                }
                if menu.is_empty() {
                    menu.push(
                        MenuItem::action("none", "No pictures in ~/Pictures").with_enabled(false),
                    );
                }
                if let Some(path) = self.popup_menu(conn, screen_num, text, icons, &menu, rx, ry) {
                    if path != "none" {
                        if let Some(p) = self.items.get_mut(self.cur_preset) {
                            p.icon_file = Some(path);
                        }
                        self.update_dirty_status();
                    }
                }
            }
            HitId::BtnUseIcon => {
                if let Some(p) = self.items.get_mut(self.cur_preset) {
                    p.icon_file = None;
                }
                self.update_dirty_status();
                self.needs_repaint = true;
            }
            HitId::ChkShowText => {
                if let Some(p) = self.items.get_mut(self.cur_preset) {
                    p.show_text = !p.show_text;
                }
                self.update_dirty_status();
                self.needs_repaint = true;
            }
            HitId::ChkRestore => {
                if let Some(p) = self.items.get_mut(self.cur_preset) {
                    p.restore = !p.restore;
                }
                self.update_dirty_status();
                self.needs_repaint = true;
            }
            HitId::ComboCompositor => {
                let (rx, ry) = self.rect_bottom_left_root(conn, hb.rect);
                let cur = self.items.get(self.cur_preset).and_then(|p| p.settings.compositor);
                let menu = vec![
                    MenuItem::action("none", "Leave as is")
                        .with_mark(if cur.is_none() { MenuMark::Radio } else { MenuMark::None }),
                    MenuItem::action("true", "On (costs frames in games)")
                        .with_mark(if cur == Some(true) { MenuMark::Radio } else { MenuMark::None }),
                    MenuItem::action("false", "Off")
                        .with_mark(if cur == Some(false) { MenuMark::Radio } else { MenuMark::None }),
                ];
                if let Some(v) = self.popup_menu(conn, screen_num, text, icons, &menu, rx, ry) {
                    if let Some(p) = self.items.get_mut(self.cur_preset) {
                        p.settings.compositor = match v.as_str() {
                            "true" => Some(true),
                            "false" => Some(false),
                            _ => None,
                        };
                    }
                    self.update_dirty_status();
                }
            }
            HitId::ComboGameMode => {
                let (rx, ry) = self.rect_bottom_left_root(conn, hb.rect);
                let cur = self.items.get(self.cur_preset).and_then(|p| p.settings.gamemode);
                let menu = vec![
                    MenuItem::action("none", "Leave as is")
                        .with_mark(if cur.is_none() { MenuMark::Radio } else { MenuMark::None }),
                    MenuItem::action("true", "On")
                        .with_mark(if cur == Some(true) { MenuMark::Radio } else { MenuMark::None }),
                    MenuItem::action("false", "Off")
                        .with_mark(if cur == Some(false) { MenuMark::Radio } else { MenuMark::None }),
                ];
                if let Some(v) = self.popup_menu(conn, screen_num, text, icons, &menu, rx, ry) {
                    if let Some(p) = self.items.get_mut(self.cur_preset) {
                        p.settings.gamemode = match v.as_str() {
                            "true" => Some(true),
                            "false" => Some(false),
                            _ => None,
                        };
                    }
                    self.update_dirty_status();
                }
            }
            HitId::ComboGameModeCpu => {
                let (rx, ry) = self.rect_bottom_left_root(conn, hb.rect);
                let cur = self
                    .items
                    .get(self.cur_preset)
                    .and_then(|p| p.settings.gamemode_cpu.clone());
                let opts = [
                    ("none", "Leave as is"),
                    ("auto", "Automatic split"),
                    ("manual", "Your CPU map (manual)"),
                    ("off", "No split"),
                ];
                let menu: Vec<MenuItem> = opts
                    .iter()
                    .map(|&(k, lbl)| {
                        let sel = (k == "none" && cur.is_none()) || cur.as_deref() == Some(k);
                        MenuItem::action(k, lbl)
                            .with_mark(if sel { MenuMark::Radio } else { MenuMark::None })
                    })
                    .collect();
                if let Some(v) = self.popup_menu(conn, screen_num, text, icons, &menu, rx, ry) {
                    if let Some(p) = self.items.get_mut(self.cur_preset) {
                        p.settings.gamemode_cpu = if v == "none" { None } else { Some(v) };
                    }
                    self.update_dirty_status();
                }
            }
            HitId::ComboFpsCap => {
                let (rx, ry) = self.rect_bottom_left_root(conn, hb.rect);
                let cur = self
                    .items
                    .get(self.cur_preset)
                    .and_then(|p| p.settings.fps_cap.clone());
                let menu = vec![
                    MenuItem::action("none", "Leave as is")
                        .with_mark(if cur.is_none() { MenuMark::Radio } else { MenuMark::None }),
                    MenuItem::action("0", "No cap").with_mark(if cur == Some(FpsCap::Fixed(0)) {
                        MenuMark::Radio
                    } else {
                        MenuMark::None
                    }),
                    MenuItem::action("auto", "Refresh rate - 3")
                        .with_mark(if cur == Some(FpsCap::Auto) { MenuMark::Radio } else { MenuMark::None }),
                    MenuItem::action("fixed", "Fixed").with_mark(
                        if matches!(cur, Some(FpsCap::Fixed(n)) if n > 0) {
                            MenuMark::Radio
                        } else {
                            MenuMark::None
                        },
                    ),
                ];
                if let Some(v) = self.popup_menu(conn, screen_num, text, icons, &menu, rx, ry) {
                    let spin = self.fps_cap_spin.max(1);
                    if let Some(p) = self.items.get_mut(self.cur_preset) {
                        p.settings.fps_cap = match v.as_str() {
                            "0" => Some(FpsCap::Fixed(0)),
                            "auto" => Some(FpsCap::Auto),
                            "fixed" => Some(FpsCap::Fixed(spin)),
                            _ => None,
                        };
                    }
                    self.update_dirty_status();
                }
            }
            HitId::SpinFpsCapUp => self.step_fps_cap(5),
            HitId::SpinFpsCapDown => self.step_fps_cap(-5),
            HitId::SpinFpsCapBody => {}
            HitId::ComboVsync => {
                let (rx, ry) = self.rect_bottom_left_root(conn, hb.rect);
                let cur = self.items.get(self.cur_preset).and_then(|p| p.settings.vsync);
                let menu = vec![
                    MenuItem::action("none", "Leave as is")
                        .with_mark(if cur.is_none() { MenuMark::Radio } else { MenuMark::None }),
                    MenuItem::action("true", "On")
                        .with_mark(if cur == Some(true) { MenuMark::Radio } else { MenuMark::None }),
                    MenuItem::action("false", "Off")
                        .with_mark(if cur == Some(false) { MenuMark::Radio } else { MenuMark::None }),
                ];
                if let Some(v) = self.popup_menu(conn, screen_num, text, icons, &menu, rx, ry) {
                    if let Some(p) = self.items.get_mut(self.cur_preset) {
                        p.settings.vsync = match v.as_str() {
                            "true" => Some(true),
                            "false" => Some(false),
                            _ => None,
                        };
                    }
                    self.update_dirty_status();
                }
            }
            HitId::ComboGpuWatts => {
                let (rx, ry) = self.rect_bottom_left_root(conn, hb.rect);
                let cur = self.items.get(self.cur_preset).and_then(|p| p.settings.gpu_watts);
                let menu = vec![
                    MenuItem::action("none", "Leave as is")
                        .with_mark(if cur.is_none() { MenuMark::Radio } else { MenuMark::None }),
                    MenuItem::action("set", "Set to")
                        .with_mark(if cur.is_some() { MenuMark::Radio } else { MenuMark::None }),
                ];
                if let Some(v) = self.popup_menu(conn, screen_num, text, icons, &menu, rx, ry) {
                    let w = self.gpu_watts_spin.clamp(30, 1000);
                    if let Some(p) = self.items.get_mut(self.cur_preset) {
                        p.settings.gpu_watts = if v == "set" { Some(w) } else { None };
                    }
                    self.update_dirty_status();
                }
            }
            HitId::SpinGpuWattsUp => self.step_gpu_watts(5),
            HitId::SpinGpuWattsDown => self.step_gpu_watts(-5),
            HitId::SpinGpuWattsBody => {}
            HitId::ComboPowerPlan => {
                let (rx, ry) = self.rect_bottom_left_root(conn, hb.rect);
                let cur = self
                    .items
                    .get(self.cur_preset)
                    .and_then(|p| p.settings.power_plan.clone());
                let info = model::power_info(&self.ctx);
                let offered: Vec<String> = info
                    .as_ref()
                    .and_then(|v| v.get("offered"))
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(String::from)
                            .collect()
                    })
                    .unwrap_or_default();
                let mut menu = vec![MenuItem::action("none", "Leave as is")
                    .with_mark(if cur.is_none() { MenuMark::Radio } else { MenuMark::None })];
                for name in &offered {
                    menu.push(
                        MenuItem::action(name.clone(), model::plan_title(name)).with_mark(
                            if cur.as_deref() == Some(name.as_str()) {
                                MenuMark::Radio
                            } else {
                                MenuMark::None
                            },
                        ),
                    );
                }
                if let Some(ref want) = cur {
                    if !offered.contains(want) {
                        menu.push(
                            MenuItem::action(
                                want.clone(),
                                format!("{} (not offered on this PC)", model::plan_title(want)),
                            )
                            .with_mark(MenuMark::Radio),
                        );
                    }
                }
                if let Some(v) = self.popup_menu(conn, screen_num, text, icons, &menu, rx, ry) {
                    if let Some(p) = self.items.get_mut(self.cur_preset) {
                        p.settings.power_plan = if v == "none" { None } else { Some(v) };
                    }
                    self.update_dirty_status();
                }
            }
            HitId::SegPrevDark => {
                self.preview_light = false;
                self.needs_repaint = true;
            }
            HitId::SegPrevLight => {
                self.preview_light = true;
                self.needs_repaint = true;
            }
            HitId::WheelPreviewArea => {
                if let Some(sidx) = self.wheel_preview_slice_at(px, py) {
                    let order = model::wheel_order(&self.items);
                    if let Some(target) = order.get(sidx) {
                        if let Some(pos) = self.items.iter().position(|p| p.id == target.id) {
                            self.cur_preset = pos;
                            self.sync_spinboxes_from_current();
                            self.needs_repaint = true;
                        }
                    }
                }
            }
            // Start button tab
            HitId::ChkEffects => {
                self.effects = !self.effects;
                self.update_dirty_status();
                self.needs_repaint = true;
            }
            HitId::ChkPrivacy => {
                if !self.effects {
                    self.privacy = !self.privacy;
                    self.update_dirty_status();
                    self.needs_repaint = true;
                }
            }
            HitId::PatternRow(idx) => {
                let ids: Vec<String> = self.all_patterns().into_iter().map(|p| p.id.clone()).collect();
                if let Some(pid) = ids.get(idx) {
                    self.cur_pat_id = pid.clone();
                    self.anim_phase = 0.0;
                    self.needs_repaint = true;
                }
            }
            HitId::PatNew => self.new_pattern(None, None),
            HitId::PatDup => {
                if let Some(cur) = self.current_pattern().cloned() {
                    let nm = format!("{} copy", cur.name);
                    self.new_pattern(Some(cur), Some(nm));
                }
            }
            HitId::PatDel => self.delete_pattern(),
            HitId::InputPatternName => {
                if !self.is_current_pattern_builtin() {
                    self.focus = FocusField::PatternName;
                    self.caret = self
                        .current_pattern()
                        .map(|p| p.name.chars().count())
                        .unwrap_or(0);
                    self.needs_repaint = true;
                }
            }
            HitId::LogoTile(idx) => {
                if !self.is_current_pattern_builtin() {
                    if let Some(brush) = self.active_brush.clone() {
                        if let Some(p) = self.current_pattern_mut() {
                            p.squares[idx] = brush;
                        }
                        self.update_dirty_status();
                        self.needs_repaint = true;
                    } else {
                        let (rx, ry) = self.rect_bottom_left_root(conn, hb.rect);
                        self.open_tile_menu(conn, screen_num, text, icons, idx, rx, ry);
                    }
                }
            }
            HitId::BrushMode(m) => {
                self.active_brush = match m {
                    1 => Some("base".into()),
                    2 => Some("ink".into()),
                    3 => Some("accent".into()),
                    4 => Some("off".into()),
                    _ => None,
                };
                self.needs_repaint = true;
            }
            HitId::BrushQuick(q) => {
                if let Some(&(_, hex)) = QUICK_COLOURS.get(q) {
                    self.active_brush = Some(hex.to_string());
                    self.needs_repaint = true;
                }
            }
            HitId::BrushCustom => {
                let (rx, ry) = self.rect_bottom_left_root(conn, hb.rect);
                let cols = [
                    ("Crimson (#ff374b)", "#ff374b"),
                    ("Sky (#38bdf8)", "#38bdf8"),
                    ("Gold (#ffd60a)", "#ffd60a"),
                    ("Mint (#10b981)", "#10b981"),
                    ("Magenta (#ec4899)", "#ec4899"),
                    ("White (#ffffff)", "#ffffff"),
                    ("Slate (#48515d)", "#48515d"),
                ];
                let menu: Vec<MenuItem> = cols.iter().map(|&(l, h)| MenuItem::action(h, l)).collect();
                if let Some(hex) = self.popup_menu(conn, screen_num, text, icons, &menu, rx, ry) {
                    self.active_brush = Some(hex);
                    self.needs_repaint = true;
                }
            }
            HitId::ComboOffTiles => {
                let (rx, ry) = self.rect_bottom_left_root(conn, hb.rect);
                let cur = self
                    .current_pattern()
                    .map(|p| p.off.clone())
                    .unwrap_or_else(|| "hidden".into());
                let menu = vec![
                    MenuItem::action("hidden", "Not drawn")
                        .with_mark(if cur == "hidden" { MenuMark::Radio } else { MenuMark::None }),
                    MenuItem::action("dark", "Dark squares")
                        .with_mark(if cur == "dark" { MenuMark::Radio } else { MenuMark::None }),
                ];
                if let Some(v) = self.popup_menu(conn, screen_num, text, icons, &menu, rx, ry) {
                    if let Some(p) = self.current_pattern_mut() {
                        p.off = v;
                    }
                    self.update_dirty_status();
                }
            }
            HitId::ComboLowContrast => {
                let (rx, ry) = self.rect_bottom_left_root(conn, hb.rect);
                let opts = [
                    ("outline", "Thin outline"),
                    ("shade", "Shaded"),
                    ("as-is", "As they are"),
                ];
                let menu: Vec<MenuItem> = opts
                    .iter()
                    .map(|&(k, lbl)| {
                        MenuItem::action(k, lbl).with_mark(if self.low_contrast == k {
                            MenuMark::Radio
                        } else {
                            MenuMark::None
                        })
                    })
                    .collect();
                if let Some(v) = self.popup_menu(conn, screen_num, text, icons, &menu, rx, ry) {
                    self.low_contrast = v;
                    self.update_dirty_status();
                }
            }
            HitId::ChkGlow => {
                if let Some(p) = self.current_pattern_mut() {
                    if p.glow.is_some() {
                        p.glow = None;
                    } else {
                        p.glow = Some(GlowSpec {
                            colour: "accent".into(),
                            strength: 60,
                            size: 100,
                        });
                    }
                }
                self.update_dirty_status();
                self.needs_repaint = true;
            }
            HitId::ComboGlowCol => {
                let (rx, ry) = self.rect_bottom_left_root(conn, hb.rect);
                let cur = self
                    .current_pattern()
                    .and_then(|p| p.glow.as_ref())
                    .map(|g| g.colour.clone())
                    .unwrap_or_else(|| "accent".into());
                let mut menu = vec![MenuItem::action("accent", "Accent colour")
                    .with_mark(if cur == "accent" { MenuMark::Radio } else { MenuMark::None })];
                menu.push(MenuItem::Separator);
                for &(nm, hex) in QUICK_COLOURS {
                    menu.push(
                        MenuItem::action(hex, format!("{nm} ({hex})")).with_mark(
                            if cur.eq_ignore_ascii_case(hex) {
                                MenuMark::Radio
                            } else {
                                MenuMark::None
                            },
                        ),
                    );
                }
                if let Some(v) = self.popup_menu(conn, screen_num, text, icons, &menu, rx, ry) {
                    if let Some(p) = self.current_pattern_mut() {
                        if let Some(ref mut g) = p.glow {
                            g.colour = v;
                        }
                    }
                    self.update_dirty_status();
                }
            }
            HitId::SpinGlowStrUp => self.step_glow_strength(5),
            HitId::SpinGlowStrDown => self.step_glow_strength(-5),
            HitId::SpinGlowStrBody => {}
            HitId::SpinGlowSizeUp => self.step_glow_size(5),
            HitId::SpinGlowSizeDown => self.step_glow_size(-5),
            HitId::SpinGlowSizeBody => {}
            HitId::ComboAnim => {
                let (rx, ry) = self.rect_bottom_left_root(conn, hb.rect);
                let cur = self
                    .current_pattern()
                    .map(|p| p.anim.clone())
                    .unwrap_or_else(|| "none".into());
                let menu: Vec<MenuItem> = ANIMS
                    .iter()
                    .map(|&a| {
                        let lbl = match a {
                            "pulse" => "Pulse",
                            "breathe" => "Breathe",
                            _ => "Steady",
                        };
                        MenuItem::action(a, lbl)
                            .with_mark(if cur == a { MenuMark::Radio } else { MenuMark::None })
                    })
                    .collect();
                if let Some(v) = self.popup_menu(conn, screen_num, text, icons, &menu, rx, ry) {
                    if let Some(p) = self.current_pattern_mut() {
                        p.anim = v;
                    }
                    self.update_dirty_status();
                }
            }
            HitId::SpinPeriodUp => self.step_period(100),
            HitId::SpinPeriodDown => self.step_period(-100),
            HitId::SpinPeriodBody => {}
            HitId::SegStyleClassic => {
                self.bar_style = "classic".into();
                self.needs_repaint = true;
            }
            HitId::SegStyleModern => {
                self.bar_style = "modern".into();
                self.needs_repaint = true;
            }
            HitId::ToggleLayers => {
                self.layers_expanded = !self.layers_expanded;
                self.needs_repaint = true;
            }
            HitId::RuleRow(idx) => {
                if idx < self.logo_data.rules.len() {
                    self.cur_rule = Some(idx);
                    self.needs_repaint = true;
                }
            }
            HitId::RuleAdd => {
                let pat = if !NO_RULES.contains(&self.cur_pat_id.as_str()) {
                    self.cur_pat_id.clone()
                } else {
                    self.logo_data
                        .patterns
                        .first()
                        .map(|p| p.id.clone())
                        .unwrap_or_else(|| "builtin:base".into())
                };
                self.logo_data.rules.push(ProgramRule {
                    by: "process".into(),
                    value: "program".into(),
                    when: "running".into(),
                    pattern: pat,
                    enabled: true,
                });
                self.cur_rule = Some(self.logo_data.rules.len() - 1);
                self.update_dirty_status();
                self.needs_repaint = true;
            }
            HitId::RuleDel => {
                if let Some(i) = self.cur_rule {
                    if i < self.logo_data.rules.len() {
                        self.logo_data.rules.remove(i);
                        self.cur_rule = if self.logo_data.rules.is_empty() {
                            None
                        } else {
                            Some(i.min(self.logo_data.rules.len() - 1))
                        };
                        self.update_dirty_status();
                        self.needs_repaint = true;
                    }
                }
            }
            HitId::RuleUp => self.move_rule(-1),
            HitId::RuleDown => self.move_rule(1),
            HitId::ChkRuleEnabled => {
                if let Some(i) = self.cur_rule {
                    if let Some(r) = self.logo_data.rules.get_mut(i) {
                        r.enabled = !r.enabled;
                        self.update_dirty_status();
                        self.needs_repaint = true;
                    }
                }
            }
            HitId::ComboRuleBy => {
                let (rx, ry) = self.rect_bottom_left_root(conn, hb.rect);
                let cur = self
                    .cur_rule
                    .and_then(|i| self.logo_data.rules.get(i))
                    .map(|r| r.by.clone())
                    .unwrap_or_else(|| "process".into());
                let menu: Vec<MenuItem> = BYS
                    .iter()
                    .map(|&k| {
                        let lbl = match k {
                            "exe" => "Program file (path or name)",
                            "wm_class" => "Window class",
                            _ => "Process name",
                        };
                        MenuItem::action(k, lbl)
                            .with_mark(if cur == k { MenuMark::Radio } else { MenuMark::None })
                    })
                    .collect();
                if let Some(v) = self.popup_menu(conn, screen_num, text, icons, &menu, rx, ry) {
                    if let Some(i) = self.cur_rule {
                        if let Some(r) = self.logo_data.rules.get_mut(i) {
                            r.by = v;
                            self.update_dirty_status();
                        }
                    }
                }
            }
            HitId::InputRuleProgram => {
                if self.cur_rule.is_some() {
                    self.focus = FocusField::RuleProgram;
                    self.caret = self
                        .cur_rule
                        .and_then(|i| self.logo_data.rules.get(i))
                        .map(|r| r.value.chars().count())
                        .unwrap_or(0);
                    self.needs_repaint = true;
                }
            }
            HitId::BtnRunningProgs => {
                let (rx, ry) = self.rect_bottom_left_root(conn, hb.rect);
                let progs = model::running_programs();
                let mut menu: Vec<MenuItem> = progs
                    .into_iter()
                    .take(18)
                    .map(|n| MenuItem::action(n.clone(), n))
                    .collect();
                if menu.is_empty() {
                    menu.push(MenuItem::action("none", "No running programs").with_enabled(false));
                }
                if let Some(v) = self.popup_menu(conn, screen_num, text, icons, &menu, rx, ry) {
                    if v != "none" {
                        if let Some(i) = self.cur_rule {
                            if let Some(r) = self.logo_data.rules.get_mut(i) {
                                r.by = "process".into();
                                r.value = v;
                                self.update_dirty_status();
                            }
                        }
                    }
                }
            }
            HitId::ComboRuleWhen => {
                let (rx, ry) = self.rect_bottom_left_root(conn, hb.rect);
                let cur = self
                    .cur_rule
                    .and_then(|i| self.logo_data.rules.get(i))
                    .map(|r| r.when.clone())
                    .unwrap_or_else(|| "running".into());
                let menu: Vec<MenuItem> = WHENS
                    .iter()
                    .map(|&k| {
                        let lbl = if k == "front" { "is in front" } else { "runs" };
                        MenuItem::action(k, lbl)
                            .with_mark(if cur == k { MenuMark::Radio } else { MenuMark::None })
                    })
                    .collect();
                if let Some(v) = self.popup_menu(conn, screen_num, text, icons, &menu, rx, ry) {
                    if let Some(i) = self.cur_rule {
                        if let Some(r) = self.logo_data.rules.get_mut(i) {
                            r.when = v;
                            self.update_dirty_status();
                        }
                    }
                }
            }
            HitId::ComboRulePattern => {
                let (rx, ry) = self.rect_bottom_left_root(conn, hb.rect);
                let cur = self
                    .cur_rule
                    .and_then(|i| self.logo_data.rules.get(i))
                    .map(|r| r.pattern.clone())
                    .unwrap_or_default();
                let menu: Vec<MenuItem> = self
                    .all_patterns()
                    .into_iter()
                    .filter(|p| !NO_RULES.contains(&p.id.as_str()))
                    .map(|p| {
                        MenuItem::action(p.id.clone(), p.name.clone())
                            .with_mark(if cur == p.id { MenuMark::Radio } else { MenuMark::None })
                    })
                    .collect();
                if let Some(v) = self.popup_menu(conn, screen_num, text, icons, &menu, rx, ry) {
                    if let Some(i) = self.cur_rule {
                        if let Some(r) = self.logo_data.rules.get_mut(i) {
                            r.pattern = v;
                            self.update_dirty_status();
                        }
                    }
                }
            }
        }
        ConfigAction::None
    }

    fn open_tile_menu(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        text: &mut Option<TextEngine>,
        icons: &mut IconLoader,
        idx: usize,
        rx: i32,
        ry: i32,
    ) {
        let cur = self
            .current_pattern()
            .map(|p| p.squares[idx].clone())
            .unwrap_or_default();
        let mut menu = Vec::new();
        for &(nm, hex) in QUICK_COLOURS {
            menu.push(MenuItem::action(hex, nm).with_mark(if cur.eq_ignore_ascii_case(hex) {
                MenuMark::Radio
            } else {
                MenuMark::None
            }));
        }
        menu.push(MenuItem::Separator);
        for &(k, lbl) in &[
            ("ink", "Ink (auto light/dark)"),
            ("accent", "Accent colour"),
            ("off", "Off (transparent)"),
            ("base", "Base (inherits preset/theme)"),
        ] {
            menu.push(
                MenuItem::action(k, lbl)
                    .with_mark(if cur == k { MenuMark::Radio } else { MenuMark::None }),
            );
        }
        if let Some(v) = self.popup_menu(conn, screen_num, text, icons, &menu, rx, ry) {
            if let Some(p) = self.current_pattern_mut() {
                p.squares[idx] = v;
            }
            self.update_dirty_status();
        }
    }

    fn trigger_apply_now(&mut self) -> ConfigAction {
        if self.automation_gate.is_some() {
            return ConfigAction::None;
        }
        if self.wheel_dirty() && !self.save_wheel() {
            return ConfigAction::None;
        }
        if let Some(p) = self.items.get(self.cur_preset).cloned() {
            self.status_text = format!("Applying {}...", p.name);
            self.needs_repaint = true;
            return ConfigAction::ApplyPreset(p);
        }
        ConfigAction::None
    }

    fn add_preset(&mut self) {
        if self.items.len() >= MAX_PRESETS {
            return;
        }
        let mut n = 1usize;
        while self
            .items
            .iter()
            .any(|p| p.name.eq_ignore_ascii_case(&format!("Preset {n}")))
        {
            n += 1;
        }
        self.items.push(Preset {
            id: format!("preset-{n}"),
            name: format!("Preset {n}"),
            colour: "#8764b8".into(),
            icon: "presets.custom".into(),
            icon_file: None,
            show_text: true,
            restore: false,
            settings: PresetSettings::default(),
        });
        self.cur_preset = self.items.len() - 1;
        self.sync_spinboxes_from_current();
        self.update_dirty_status();
        self.needs_repaint = true;
    }

    fn remove_preset(&mut self) {
        if self.items.len() <= MIN_PRESETS || self.cur_preset >= self.items.len() {
            return;
        }
        self.items.remove(self.cur_preset);
        self.cur_preset = self.cur_preset.min(self.items.len() - 1);
        self.sync_spinboxes_from_current();
        self.update_dirty_status();
        self.needs_repaint = true;
    }

    fn move_preset(&mut self, step: isize) {
        let j = self.cur_preset as isize + step;
        if j < 0 || j as usize >= self.items.len() {
            return;
        }
        self.items.swap(self.cur_preset, j as usize);
        self.cur_preset = j as usize;
        self.update_dirty_status();
        self.needs_repaint = true;
    }

    fn new_pattern(&mut self, base: Option<LogoPattern>, base_name: Option<String>) {
        let mut pat = base.unwrap_or(LogoPattern {
            id: String::new(),
            name: String::new(),
            squares: std::array::from_fn(|_| "base".to_string()),
            off: "hidden".into(),
            glow: None,
            anim: "none".into(),
            period_ms: 2400,
            builtin: false,
        });
        pat.builtin = false;
        let want_name = base_name.unwrap_or_else(|| "My pattern".into());
        let existing_names: Vec<String> = self
            .all_patterns()
            .into_iter()
            .map(|p| fold_name(&p.name))
            .collect();
        let mut nm = want_name.clone();
        let mut n = 2usize;
        while existing_names.contains(&fold_name(&nm)) {
            nm = format!("{want_name} {n}");
            n += 1;
        }
        pat.name = nm.clone();
        let pid = model::new_pattern_id(&self.logo_data, &nm);
        pat.id = pid.clone();
        self.logo_data.patterns.push(pat);
        self.cur_pat_id = pid;
        self.update_dirty_status();
        self.needs_repaint = true;
    }

    fn delete_pattern(&mut self) {
        if self.is_current_pattern_builtin() {
            return;
        }
        let used = self
            .logo_data
            .rules
            .iter()
            .filter(|r| r.pattern == self.cur_pat_id)
            .count();
        if used > 0 {
            self.status_text = format!(
                "Not deleted: {used} rule(s) use this pattern; change them first."
            );
            self.needs_repaint = true;
            return;
        }
        let id = self.cur_pat_id.clone();
        self.logo_data.patterns.retain(|p| p.id != id);
        self.cur_pat_id = self
            .logo_data
            .builtins
            .first()
            .map(|p| p.id.clone())
            .unwrap_or_else(|| "builtin:base".into());
        self.update_dirty_status();
        self.needs_repaint = true;
    }

    fn move_rule(&mut self, step: isize) {
        let Some(i) = self.cur_rule else { return };
        let j = i as isize + step;
        if j < 0 || j as usize >= self.logo_data.rules.len() {
            return;
        }
        self.logo_data.rules.swap(i, j as usize);
        self.cur_rule = Some(j as usize);
        self.update_dirty_status();
        self.needs_repaint = true;
    }

    fn step_fps_cap(&mut self, delta: i32) {
        self.fps_cap_spin = (self.fps_cap_spin as i32 + delta).clamp(1, 1000) as u32;
        if let Some(p) = self.items.get_mut(self.cur_preset) {
            if matches!(p.settings.fps_cap, Some(FpsCap::Fixed(n)) if n > 0) {
                p.settings.fps_cap = Some(FpsCap::Fixed(self.fps_cap_spin));
                self.update_dirty_status();
                self.needs_repaint = true;
            }
        }
    }

    fn step_gpu_watts(&mut self, delta: i32) {
        self.gpu_watts_spin = (self.gpu_watts_spin as i32 + delta).clamp(30, 1000) as u32;
        if let Some(p) = self.items.get_mut(self.cur_preset) {
            if p.settings.gpu_watts.is_some() {
                p.settings.gpu_watts = Some(self.gpu_watts_spin);
                self.update_dirty_status();
                self.needs_repaint = true;
            }
        }
    }

    fn step_glow_strength(&mut self, delta: i32) {
        if let Some(p) = self.current_pattern_mut() {
            if let Some(ref mut g) = p.glow {
                g.strength = (g.strength as i32 + delta).clamp(0, 100) as u32;
                self.update_dirty_status();
                self.needs_repaint = true;
            }
        }
    }

    fn step_glow_size(&mut self, delta: i32) {
        if let Some(p) = self.current_pattern_mut() {
            if let Some(ref mut g) = p.glow {
                g.size = (g.size as i32 + delta).clamp(40, 100) as u32;
                self.update_dirty_status();
                self.needs_repaint = true;
            }
        }
    }

    fn step_period(&mut self, delta: i32) {
        if let Some(p) = self.current_pattern_mut() {
            if p.anim != "none" {
                p.period_ms = (p.period_ms as i32 + delta).clamp(600, 10000) as u32;
                self.update_dirty_status();
                self.needs_repaint = true;
            }
        }
    }

    fn run_text_edit_cmd(&mut self, conn: &RustConnection, cmd: &str) {
        let win = self.win.window;
        match cmd {
            "copy" => {
                if let Some((s, _)) = self.active_text_mut() {
                    let txt = s.clone();
                    if let Some(ref mut clip) = self.clipboard {
                        clip.set_text(conn, win, txt);
                    }
                }
            }
            "cut" => {
                let mut copied = None;
                if let Some((s, _)) = self.active_text_mut() {
                    copied = Some(s.clone());
                    s.clear();
                }
                if let Some(txt) = copied {
                    self.caret = 0;
                    if let Some(ref mut clip) = self.clipboard {
                        clip.set_text(conn, win, txt);
                    }
                    self.update_dirty_status();
                    self.needs_repaint = true;
                }
            }
            "paste" => {
                let pasted = self
                    .clipboard
                    .as_mut()
                    .and_then(|c| c.read_text(conn, win, false, Duration::from_millis(120)));
                if let Some(txt) = pasted {
                    let clean: String = txt.chars().filter(|c| !c.is_control()).collect();
                    let caret = self.caret;
                    if let Some((s, max_len)) = self.active_text_mut() {
                        let mut chars: Vec<char> = s.chars().collect();
                        let pos = caret.min(chars.len());
                        let room = max_len.saturating_sub(chars.len());
                        let ins: Vec<char> = clean.chars().take(room).collect();
                        let add = ins.len();
                        chars.splice(pos..pos, ins);
                        *s = chars.into_iter().collect();
                        self.caret = pos + add;
                        self.update_dirty_status();
                        self.needs_repaint = true;
                    }
                }
            }
            "clear" => {
                if let Some((s, _)) = self.active_text_mut() {
                    s.clear();
                    self.caret = 0;
                    self.update_dirty_status();
                    self.needs_repaint = true;
                }
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn handle_key_press(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        ev: &KeyPressEvent,
        phys_keys: &PhysicalKeys,
        text: &mut Option<TextEngine>,
        icons: &mut IconLoader,
    ) -> ConfigAction {
        let kc = ev.detail;
        let ctrl = ev.state.contains(KeyButMask::CONTROL);

        if phys_keys.is_keycode(kc, XK_F1) {
            self.show_about(conn, screen_num, text, icons);
            return ConfigAction::None;
        }
        if ctrl && phys_keys.is_keycode(kc, b's' as u32) {
            self.save_active();
            return ConfigAction::None;
        }
        if ctrl && phys_keys.is_keycode(kc, b'f' as u32) {
            self.filter_open = !self.filter_open;
            if self.filter_open {
                self.focus = FocusField::FilterInput;
                self.caret = self.filter_text.chars().count();
            } else {
                self.filter_text.clear();
                self.focus = FocusField::None;
            }
            self.needs_repaint = true;
            return ConfigAction::None;
        }
        if ctrl && phys_keys.is_keycode(kc, b'c' as u32) && self.focus != FocusField::None {
            self.run_text_edit_cmd(conn, "copy");
            return ConfigAction::None;
        }
        if ctrl && phys_keys.is_keycode(kc, b'x' as u32) && self.focus != FocusField::None {
            self.run_text_edit_cmd(conn, "cut");
            return ConfigAction::None;
        }
        if ctrl && phys_keys.is_keycode(kc, b'v' as u32) && self.focus != FocusField::None {
            self.run_text_edit_cmd(conn, "paste");
            return ConfigAction::None;
        }
        if ctrl && phys_keys.is_keycode(kc, XK_TAB) {
            self.show_tab(match self.tab {
                ConfigTab::Wheel => ConfigTab::Start,
                ConfigTab::Start => ConfigTab::Wheel,
            });
            return ConfigAction::None;
        }
        if phys_keys.is_keycode(kc, XK_ESCAPE) {
            if self.filter_open {
                self.filter_open = false;
                self.filter_text.clear();
                self.focus = FocusField::None;
                self.needs_repaint = true;
                return ConfigAction::None;
            }
            if self.focus != FocusField::None {
                self.focus = FocusField::None;
                self.needs_repaint = true;
                return ConfigAction::None;
            }
            if self.try_close(conn, screen_num, text, icons) {
                return ConfigAction::Closed;
            }
            return ConfigAction::None;
        }

        // Focused text editing
        if self.focus != FocusField::None {
            if phys_keys.is_keycode(kc, XK_RETURN) || phys_keys.is_keycode(kc, XK_KP_ENTER) {
                self.focus = FocusField::None;
                self.needs_repaint = true;
                return ConfigAction::None;
            }
            let cur_caret = self.caret;
            let focus = self.focus;
            if let Some((s, max_len)) = self.active_text_mut() {
                let mut chars: Vec<char> = s.chars().collect();
                let pos = cur_caret.min(chars.len());
                if phys_keys.is_keycode(kc, XK_BACKSPACE) {
                    if pos > 0 {
                        chars.remove(pos - 1);
                        *s = chars.into_iter().collect();
                        self.caret = pos - 1;
                        if focus != FocusField::FilterInput {
                            self.update_dirty_status();
                        }
                        self.needs_repaint = true;
                    }
                    return ConfigAction::None;
                }
                if phys_keys.is_keycode(kc, XK_DELETE) {
                    if pos < chars.len() {
                        chars.remove(pos);
                        *s = chars.into_iter().collect();
                        if focus != FocusField::FilterInput {
                            self.update_dirty_status();
                        }
                        self.needs_repaint = true;
                    }
                    return ConfigAction::None;
                }
                if phys_keys.is_keycode(kc, XK_LEFT) {
                    self.caret = pos.saturating_sub(1);
                    self.needs_repaint = true;
                    return ConfigAction::None;
                }
                if phys_keys.is_keycode(kc, XK_RIGHT) {
                    self.caret = (pos + 1).min(chars.len());
                    self.needs_repaint = true;
                    return ConfigAction::None;
                }
                if phys_keys.is_keycode(kc, XK_HOME) {
                    self.caret = 0;
                    self.needs_repaint = true;
                    return ConfigAction::None;
                }
                if phys_keys.is_keycode(kc, XK_END) {
                    self.caret = chars.len();
                    self.needs_repaint = true;
                    return ConfigAction::None;
                }
                if !ctrl {
                    // Active layout group (Ukrainian, accented Latin...), not just group-0 ASCII.
                    let typed = crate::typing::typed_char(conn, kc, ev.state);
                    if let Some(new_caret) = typed.and_then(|ch| insert_typed(s, pos, max_len, ch)) {
                        self.caret = new_caret;
                        if focus != FocusField::FilterInput {
                            self.update_dirty_status();
                        }
                        self.needs_repaint = true;
                    }
                }
            }
            return ConfigAction::None;
        }

        // Unfocused list navigation
        if self.tab == ConfigTab::Wheel {
            if phys_keys.is_keycode(kc, XK_UP) && self.cur_preset > 0 {
                self.cur_preset -= 1;
                self.sync_spinboxes_from_current();
                self.needs_repaint = true;
            } else if phys_keys.is_keycode(kc, XK_DOWN) && self.cur_preset + 1 < self.items.len() {
                self.cur_preset += 1;
                self.sync_spinboxes_from_current();
                self.needs_repaint = true;
            }
        }
        ConfigAction::None
    }

    // -----------------------------------------------------------------------
    // 1:1 Painting Engine
    // -----------------------------------------------------------------------

    fn px(&self, logical: f32) -> i32 {
        (logical * self.scale).round() as i32
    }

    fn push_hit(&mut self, rect: Rect, id: HitId, cursor: CursorKind, enabled: bool) {
        self.hits.push(HitBox {
            rect,
            id,
            cursor,
            enabled,
        });
    }

    pub fn paint(
        &mut self,
        conn: &RustConnection,
        text: &mut Option<TextEngine>,
        icons: &mut IconLoader,
    ) {
        self.surface.ensure_size(conn, self.w, self.h);
        self.hits.clear();
        let pal = Palette::from_mode(self.light_theme, &self.accent_hex);
        self.surface.clear(pal.window);

        let w = self.w as i32;
        let h = self.h as i32;
        let pad = self.px(CHROME_PAD_LOGICAL);
        let tab_h = self.px(CHROME_TAB_H_LOGICAL);
        let footer_h = self.px(CHROME_FOOTER_H_LOGICAL);
        let footer_gap = self.px(CHROME_FOOTER_GAP_LOGICAL);
        let pane_y = pad + tab_h;
        let pane_h = (h - pane_y - footer_h - footer_gap - pad).max(self.px(200.0));
        let pane_rect = Rect::new(pad, pane_y, (w - 2 * pad).max(self.px(400.0)), pane_h);

        // Tab pane border & background
        self.surface.fill_rect(pane_rect.x, pane_rect.y, pane_rect.w, pane_rect.h, pal.window);
        self.surface.stroke_rect(
            pane_rect.x,
            pane_rect.y,
            pane_rect.w,
            pane_rect.h,
            self.px(1.0).max(1),
            pal.border,
        );

        // Top tabs ("Wheel" | "Start button")
        let mut tx = pad;
        for (tab_kind, label) in [(ConfigTab::Wheel, "Wheel"), (ConfigTab::Start, "Start button")] {
            let tw = text
                .as_mut()
                .map(|e| e.measure_width(label, UI_LPX, self.scale, FontRole::UiRegular))
                .unwrap_or(self.px(60.0))
                + self.px(24.0);
            let active = self.tab == tab_kind;
            let tr = Rect::new(tx, pad, tw, tab_h + if active { self.px(1.0).max(1) } else { 0 });
            let bg = if active {
                pal.window
            } else if self.hover_hit == Some(HitId::Tab(tab_kind)) {
                pal.hover
            } else {
                pal.tab_inactive
            };
            self.surface.fill_rect(tr.x, tr.y, tr.w, tr.h, bg);
            let bw = self.px(1.0).max(1);
            // Left, top, right borders
            self.surface.fill_rect(tr.x, tr.y, tr.w, bw, pal.border);
            self.surface.fill_rect(tr.x, tr.y, bw, tr.h, pal.border);
            self.surface.fill_rect(tr.x + tr.w - bw, tr.y, bw, tr.h, pal.border);
            if active {
                // Erase seam into pane
                self.surface.fill_rect(tr.x + bw, pane_y, tr.w - 2 * bw, bw + 1, pal.window);
            }
            self.draw_centered_text(text, tr, label, UI_LPX, FontRole::UiRegular, pal.text);
            self.push_hit(tr, HitId::Tab(tab_kind), CursorKind::Pointer, true);
            tx += tw + self.px(2.0);
        }

        // Optional Ctrl+F filter bar inside top-right of tab strip
        if self.filter_open {
            let fw = self.px(220.0);
            let fh = self.px(22.0);
            let fx = pane_rect.x + pane_rect.w - fw;
            let fy = pad + (tab_h - fh) / 2;
            let fr = Rect::new(fx, fy, fw - self.px(24.0), fh);
            self.draw_text_input(
                text,
                pal,
                fr,
                &self.filter_text.clone(),
                "Filter...",
                self.focus == FocusField::FilterInput,
                true,
            );
            self.push_hit(fr, HitId::FilterInput, CursorKind::Text, true);
            let cr = Rect::new(fr.x + fr.w + self.px(2.0), fy, self.px(22.0), fh);
            self.draw_button(text, pal, cr, "×", false, true, self.hover_hit == Some(HitId::FilterClear));
            self.push_hit(cr, HitId::FilterClear, CursorKind::Pointer, true);
        }

        // Paint active tab body
        match self.tab {
            ConfigTab::Wheel => self.paint_wheel_tab(text, icons, pal, pane_rect),
            ConfigTab::Start => self.paint_start_tab(text, pal, pane_rect),
        }

        // Unified Footer bar
        let fy = pane_rect.y + pane_rect.h + footer_gap;
        let btn_h = self.px(26.0);
        let btn_y = fy + (footer_h - btn_h) / 2;
        let mut left_x = pad + self.px(2.0);
        if self.tab == ConfigTab::Wheel {
            let dw = self.px(122.0);
            let dr = Rect::new(left_x, btn_y, dw, btn_h);
            self.draw_button(
                text,
                pal,
                dr,
                "Reset to defaults",
                false,
                true,
                self.hover_hit == Some(HitId::BtnDefaults),
            );
            self.push_hit(dr, HitId::BtnDefaults, CursorKind::Pointer, true);
            left_x += dw + self.px(12.0);
        }

        let btn_w = self.px(88.0);
        let gap = self.px(8.0);
        let close_r = Rect::new(w - pad - btn_w, btn_y, btn_w, btn_h);
        let save_r = Rect::new(close_r.x - gap - btn_w, btn_y, btn_w, btn_h);
        self.draw_button(
            text,
            pal,
            close_r,
            "Close",
            false,
            true,
            self.hover_hit == Some(HitId::BtnClose),
        );
        self.push_hit(close_r, HitId::BtnClose, CursorKind::Pointer, true);
        self.draw_button(
            text,
            pal,
            save_r,
            "Save",
            true,
            true,
            self.hover_hit == Some(HitId::BtnSave),
        );
        self.push_hit(save_r, HitId::BtnSave, CursorKind::Pointer, true);

        let mut right_limit = save_r.x - gap;
        if self.tab == ConfigTab::Wheel {
            let apply_r = Rect::new(save_r.x - gap - btn_w, btn_y, btn_w, btn_h);
            let apply_en = self.automation_gate.is_none();
            self.draw_button(
                text,
                pal,
                apply_r,
                "Apply now",
                false,
                apply_en,
                self.hover_hit == Some(HitId::BtnApply),
            );
            self.push_hit(apply_r, HitId::BtnApply, CursorKind::Pointer, apply_en);
            right_limit = apply_r.x - gap;
        }

        if !self.status_text.is_empty() && right_limit > left_x + self.px(20.0) {
            let sr = Rect::new(left_x, btn_y, right_limit - left_x, btn_h);
            self.draw_left_text(
                text,
                sr,
                &self.status_text.clone(),
                UI_LPX,
                FontRole::UiBold,
                pal.text,
            );
        }

        let _ = self
            .surface
            .present(conn, self.win.window, self.win.gc, self.win.depth);
        let _ = conn.flush();
        self.paints += 1;
        self.needs_repaint = false;
    }

    fn paint_wheel_tab(
        &mut self,
        text: &mut Option<TextEngine>,
        icons: &mut IconLoader,
        pal: Palette,
        pane: Rect,
    ) {
        let pad = self.px(12.0);
        let col_gap = self.px(14.0);
        let snap_h = self.px(22.0);
        let top_y = pane.y + pad;
        let cols_h = (pane.h - 2 * pad - snap_h - self.px(8.0)).max(self.px(260.0));

        let left_w = self.px(280.0);
        let right_w = self.px(352.0);
        let mid_w = (pane.w - 2 * pad - left_w - right_w - 2 * col_gap).max(self.px(260.0));

        let left_card = Rect::new(pane.x + pad, top_y, left_w, cols_h);
        let mid_x = left_card.x + left_card.w + col_gap;
        let right_card = Rect::new(mid_x + mid_w + col_gap, top_y, right_w, cols_h);

        // ---- Left Card: "Wheel presets" ----
        self.draw_card(pal, left_card);
        let lpad_x = self.px(14.0);
        let lpad_y = self.px(12.0);
        self.draw_left_text(
            text,
            Rect::new(left_card.x + lpad_x, left_card.y + lpad_y, left_card.w - 2 * lpad_x, self.px(20.0)),
            "Wheel presets",
            TITLE_LPX,
            FontRole::UiBold,
            pal.text,
        );

        let btn_h = self.px(26.0);
        let list_y = left_card.y + lpad_y + self.px(28.0);
        let list_h = (left_card.h - lpad_y * 2 - self.px(28.0) - btn_h - self.px(10.0)).max(self.px(80.0));
        let list_r = Rect::new(left_card.x + lpad_x, list_y, left_card.w - 2 * lpad_x, list_h);
        draw_rounded_box(
            &mut self.surface,
            list_r.x,
            list_r.y,
            list_r.w,
            list_r.h,
            6.0 * self.scale,
            pal.window,
            Some(pal.card_border),
            1.0 * self.scale,
        );

        let filt = fold_name(self.filter_text.trim());
        let row_h = self.px(30.0);
        let mut ry = list_r.y + self.px(6.0);
        for i in 0..self.items.len() {
            let p = self.items[i].clone();
            if !filt.is_empty() && !fold_name(&p.name).contains(&filt) {
                continue;
            }
            if ry + row_h > list_r.y + list_r.h - self.px(4.0) {
                break;
            }
            let rr = Rect::new(list_r.x + self.px(6.0), ry, list_r.w - self.px(12.0), row_h);
            let sel = i == self.cur_preset;
            let hov = self.hover_hit == Some(HitId::PresetRow(i));
            if sel || hov {
                draw_rounded_box(
                    &mut self.surface,
                    rr.x,
                    rr.y,
                    rr.w,
                    rr.h,
                    4.0 * self.scale,
                    if sel { pal.selection } else { pal.hover },
                    None,
                    0.0,
                );
            }
            let sw_r = 6.0 * self.scale;
            let sw_cx = rr.x as f32 + self.px(14.0) as f32;
            let sw_cy = rr.y as f32 + rr.h as f32 * 0.5;
            // Thin outline so a white (Normal) or very pale dot stays visible on a light list.
            draw_circle(
                &mut self.surface,
                sw_cx,
                sw_cy,
                sw_r,
                model::parse_rgb(&p.colour),
                Some(pal.border),
            );
            let lbl = if self.active_id.as_deref() == Some(p.id.as_str()) {
                format!("{}  •  Active", p.name)
            } else {
                p.name.clone()
            };
            self.draw_left_text(
                text,
                Rect::new(rr.x + self.px(28.0), rr.y, rr.w - self.px(34.0), rr.h),
                &lbl,
                UI_LPX,
                FontRole::UiRegular,
                pal.text,
            );
            self.push_hit(rr, HitId::PresetRow(i), CursorKind::Pointer, true);
            ry += row_h + self.px(2.0);
        }

        // Add / Remove / Up / Down buttons
        let by = list_r.y + list_r.h + self.px(10.0);
        let bgap = self.px(4.0);
        let bw = (list_r.w - 3 * bgap) / 4;
        let can_add = self.items.len() < MAX_PRESETS;
        let can_del = self.items.len() > MIN_PRESETS;
        let can_up = self.cur_preset > 0;
        let can_down = self.cur_preset + 1 < self.items.len();
        for (idx, (lbl, hit, en)) in [
            ("Add", HitId::PresetAdd, can_add),
            ("Remove", HitId::PresetRemove, can_del),
            ("Up", HitId::PresetUp, can_up),
            ("Down", HitId::PresetDown, can_down),
        ]
        .into_iter()
        .enumerate()
        {
            let br = Rect::new(list_r.x + idx as i32 * (bw + bgap), by, bw, btn_h);
            self.draw_button(text, pal, br, lbl, false, en, self.hover_hit == Some(hit));
            self.push_hit(br, hit, CursorKind::Pointer, en);
        }

        // ---- Middle Column: Card 1 ("Preset details") + Card 2 ("What this preset sets") ----
        let cur = self
            .items
            .get(self.cur_preset)
            .cloned()
            .unwrap_or_else(|| model::default_presets().remove(0));

        let has_pic_note = cur.icon_file.is_some();
        let meta_h = self.px(if has_pic_note { 198.0 } else { 178.0 });
        let meta_card = Rect::new(mid_x, top_y, mid_w, meta_h);
        self.draw_card(pal, meta_card);
        self.draw_left_text(
            text,
            Rect::new(meta_card.x + lpad_x, meta_card.y + lpad_y, meta_card.w - 2 * lpad_x, self.px(20.0)),
            "Preset details",
            TITLE_LPX,
            FontRole::UiBold,
            pal.text,
        );

        let f_lbl_w = self.px(56.0);
        let f_x = meta_card.x + lpad_x + f_lbl_w;
        let f_w = meta_card.w - 2 * lpad_x - f_lbl_w;
        let ctrl_h = self.px(24.0);
        let mut fy = meta_card.y + lpad_y + self.px(28.0);
        let row_gap = self.px(8.0);

        // Name:
        self.draw_left_text(
            text,
            Rect::new(meta_card.x + lpad_x, fy, f_lbl_w, ctrl_h),
            "Name:",
            UI_LPX,
            FontRole::UiRegular,
            pal.text,
        );
        let name_r = Rect::new(f_x, fy, f_w, ctrl_h);
        self.draw_text_input(
            text,
            pal,
            name_r,
            &cur.name,
            "",
            self.focus == FocusField::PresetName,
            true,
        );
        self.push_hit(name_r, HitId::InputPresetName, CursorKind::Text, true);
        fy += ctrl_h + row_gap;

        // Colour:
        self.draw_left_text(
            text,
            Rect::new(meta_card.x + lpad_x, fy, f_lbl_w, ctrl_h),
            "Colour:",
            UI_LPX,
            FontRole::UiRegular,
            pal.text,
        );
        let col_r = Rect::new(f_x, fy, f_w, ctrl_h);
        self.draw_colour_button(
            text,
            pal,
            col_r,
            &cur.colour,
            self.hover_hit == Some(HitId::BtnColour),
        );
        self.push_hit(col_r, HitId::BtnColour, CursorKind::Pointer, true);
        fy += ctrl_h + row_gap;

        // Icon: [Combo] [Picture file...] [Use icon]
        self.draw_left_text(
            text,
            Rect::new(meta_card.x + lpad_x, fy, f_lbl_w, ctrl_h),
            "Icon:",
            UI_LPX,
            FontRole::UiRegular,
            pal.text,
        );
        let pic_w = self.px(96.0);
        let use_w = self.px(78.0);
        let igap = self.px(6.0);
        let ic_w = (f_w - pic_w - use_w - 2 * igap).max(self.px(70.0));
        let ic_r = Rect::new(f_x, fy, ic_w, ctrl_h);
        let pic_r = Rect::new(ic_r.x + ic_r.w + igap, fy, pic_w, ctrl_h);
        let use_r = Rect::new(pic_r.x + pic_r.w + igap, fy, use_w, ctrl_h);
        self.draw_combo(
            text,
            pal,
            ic_r,
            model::icon_title(&cur.icon),
            true,
            self.hover_hit == Some(HitId::ComboIcon),
        );
        self.push_hit(ic_r, HitId::ComboIcon, CursorKind::Pointer, true);
        self.draw_button(
            text,
            pal,
            pic_r,
            "Picture file...",
            false,
            true,
            self.hover_hit == Some(HitId::BtnPicture),
        );
        self.push_hit(pic_r, HitId::BtnPicture, CursorKind::Pointer, true);
        let use_en = cur.icon_file.is_some();
        self.draw_button(
            text,
            pal,
            use_r,
            "Use icon",
            false,
            use_en,
            self.hover_hit == Some(HitId::BtnUseIcon),
        );
        self.push_hit(use_r, HitId::BtnUseIcon, CursorKind::Pointer, use_en);
        fy += ctrl_h + self.px(6.0);

        if let Some(ref fpath) = cur.icon_file {
            let base = std::path::Path::new(fpath)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(fpath);
            let msg = format!("Picture: {base} (replaces icon)");
            self.draw_left_text(
                text,
                Rect::new(f_x, fy, f_w, self.px(16.0)),
                &msg,
                SMALL_LPX,
                FontRole::UiRegular,
                pal.dim_text,
            );
            fy += self.px(20.0);
        }

        // Checkboxes
        let chk_h = self.px(20.0);
        let chk1_r = Rect::new(f_x, fy, f_w, chk_h);
        self.draw_checkbox(
            text,
            pal,
            chk1_r,
            "Show name and summary on the wheel",
            cur.show_text,
            true,
            self.hover_hit == Some(HitId::ChkShowText),
        );
        self.push_hit(chk1_r, HitId::ChkShowText, CursorKind::Pointer, true);
        fy += chk_h + self.px(4.0);

        let chk2_r = Rect::new(f_x, fy, f_w, chk_h);
        self.draw_checkbox(
            text,
            pal,
            chk2_r,
            "Restore previous desktop settings (like Normal)",
            cur.restore,
            true,
            self.hover_hit == Some(HitId::ChkRestore),
        );
        self.push_hit(chk2_r, HitId::ChkRestore, CursorKind::Pointer, true);

        // ---- Middle Card 2: "What this preset sets" ----
        let set_y = meta_card.y + meta_card.h + self.px(12.0);
        let set_h = (cols_h - meta_h - self.px(12.0)).max(self.px(200.0));
        let set_card = Rect::new(mid_x, set_y, mid_w, set_h);
        self.draw_card(pal, set_card);
        let set_en = !cur.restore;
        self.draw_left_text(
            text,
            Rect::new(set_card.x + lpad_x, set_card.y + lpad_y, set_card.w - 2 * lpad_x, self.px(20.0)),
            "What this preset sets",
            TITLE_LPX,
            FontRole::UiBold,
            if set_en { pal.text } else { pal.dim_text },
        );

        let s_lbl_w = self.px(116.0);
        let s_x = set_card.x + lpad_x + s_lbl_w;
        let s_w = set_card.w - 2 * lpad_x - s_lbl_w;
        let mut sy = set_card.y + lpad_y + self.px(28.0);
        let max_sy = set_card.y + set_card.h - self.px(8.0);

        let comp_lbl = match cur.settings.compositor {
            None => "Leave as is",
            Some(true) => "On (costs frames in games)",
            Some(false) => "Off",
        };
        let gm_lbl = match cur.settings.gamemode {
            None => "Leave as is",
            Some(true) => "On",
            Some(false) => "Off",
        };
        let cpu_lbl = match cur.settings.gamemode_cpu.as_deref() {
            None => "Leave as is",
            Some("auto") => "Automatic split",
            Some("manual") => "Your CPU map (manual)",
            Some("off") => "No split",
            Some(o) => o,
        };
        let cap_fixed = matches!(cur.settings.fps_cap, Some(FpsCap::Fixed(n)) if n > 0);
        let cap_lbl = match cur.settings.fps_cap {
            None => "Leave as is",
            Some(FpsCap::Fixed(0)) => "No cap",
            Some(FpsCap::Auto) => "Refresh rate - 3",
            Some(FpsCap::Fixed(_)) => "Fixed",
        };
        let vs_lbl = match cur.settings.vsync {
            None => "Leave as is",
            Some(true) => "On",
            Some(false) => "Off",
        };
        let gpu_set = cur.settings.gpu_watts.is_some();
        let gpu_lbl = if gpu_set { "Set to" } else { "Leave as is" };
        let plan_lbl = match cur.settings.power_plan.as_deref() {
            None => "Leave as is".to_string(),
            Some(want) => {
                let offered: Vec<String> = model::power_info(&self.ctx)
                    .and_then(|v| v.get("offered").and_then(Value::as_array).cloned())
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(String::from)
                            .collect()
                    })
                    .unwrap_or_default();
                if offered.iter().any(|o| o == want) {
                    model::plan_title(want).to_string()
                } else {
                    format!("{} (not offered on this PC)", model::plan_title(want))
                }
            }
        };

        let gpu_en = set_en && gpu_set; // GPU helper disabled unless already set (matches Python)
        let rows: [(&str, &str, &str, HitId, bool, Option<(&str, u32, HitId, HitId, HitId)>); 7] = [
            ("compositor", "Compositor:", comp_lbl, HitId::ComboCompositor, set_en, None),
            ("gamemode", "Game Mode:", gm_lbl, HitId::ComboGameMode, set_en, None),
            ("gamemode_cpu", "Game Mode CPUs:", cpu_lbl, HitId::ComboGameModeCpu, set_en, None),
            (
                "fps_cap",
                "Frame cap:",
                cap_lbl,
                HitId::ComboFpsCap,
                set_en,
                if cap_fixed {
                    Some((
                        "FPS",
                        self.fps_cap_spin,
                        HitId::SpinFpsCapBody,
                        HitId::SpinFpsCapUp,
                        HitId::SpinFpsCapDown,
                    ))
                } else {
                    None
                },
            ),
            ("vsync", "V-Sync:", vs_lbl, HitId::ComboVsync, set_en, None),
            (
                "gpu_watts",
                "GPU power limit:",
                gpu_lbl,
                HitId::ComboGpuWatts,
                gpu_en,
                if gpu_set {
                    Some((
                        "W",
                        self.gpu_watts_spin,
                        HitId::SpinGpuWattsBody,
                        HitId::SpinGpuWattsUp,
                        HitId::SpinGpuWattsDown,
                    ))
                } else {
                    None
                },
            ),
            ("power_plan", "Power plan:", &plan_lbl, HitId::ComboPowerPlan, set_en, None),
        ];

        for (key, lbl, val_lbl, hit, en, spin) in rows {
            if sy + ctrl_h > max_sy {
                break;
            }
            self.draw_left_text(
                text,
                Rect::new(set_card.x + lpad_x, sy, s_lbl_w, ctrl_h),
                lbl,
                UI_LPX,
                FontRole::UiRegular,
                if set_en { pal.text } else { pal.dim_text },
            );
            if let Some((unit, sval, body_h, up_h, dn_h)) = spin {
                let sp_w = self.px(94.0);
                let sp_gap = self.px(6.0);
                let cr = Rect::new(s_x, sy, (s_w - sp_w - sp_gap).max(self.px(60.0)), ctrl_h);
                self.draw_combo(text, pal, cr, val_lbl, en, self.hover_hit == Some(hit));
                self.push_hit(cr, hit, CursorKind::Pointer, en);
                let sr = Rect::new(cr.x + cr.w + sp_gap, sy, sp_w, ctrl_h);
                self.draw_spinbox(
                    text,
                    pal,
                    sr,
                    &format!("{sval} {unit}"),
                    en,
                    body_h,
                    up_h,
                    dn_h,
                );
            } else {
                let cr = Rect::new(s_x, sy, s_w, ctrl_h);
                self.draw_combo(text, pal, cr, val_lbl, en, self.hover_hit == Some(hit));
                self.push_hit(cr, hit, CursorKind::Pointer, en);
            }
            sy += ctrl_h + self.px(2.0);

            // Contextual note under control (exact editor.py `_update_notes`)
            let note = self.setting_note(&cur, key);
            if !note.is_empty() && sy < max_sy {
                let used_h = self.draw_wrapped_text(
                    text,
                    Rect::new(s_x, sy, s_w, (max_sy - sy).max(0)),
                    &note,
                    SMALL_LPX,
                    FontRole::UiRegular,
                    pal.dim_text,
                    3,
                );
                sy += used_h + self.px(6.0);
            } else {
                sy += self.px(6.0);
            }
        }

        // ---- Right Column: heroCard ("Live preview" + WheelPreview + Start button glow) ----
        self.draw_card(pal, right_card);
        let rpad_x = self.px(16.0);
        let rpad_y = self.px(14.0);
        let seg_h = self.px(26.0);
        let seg_w = self.px(108.0);
        let seg_r = Rect::new(right_card.x + right_card.w - rpad_x - seg_w, right_card.y + rpad_y, seg_w, seg_h);
        self.draw_left_text(
            text,
            Rect::new(right_card.x + rpad_x, right_card.y + rpad_y, right_card.w - 2 * rpad_x - seg_w, seg_h),
            "Live preview",
            TITLE_LPX,
            FontRole::UiBold,
            pal.text,
        );
        self.draw_segbar(
            text,
            pal,
            seg_r,
            "Dark",
            "Light",
            !self.preview_light,
            HitId::SegPrevDark,
            HitId::SegPrevLight,
        );

        // 320x320 logical px interactive Split Arc Blades wheel preview
        let wp_side = self.px(320.0).min(right_card.w - 2 * rpad_x);
        let wp_x = right_card.x + (right_card.w - wp_side) / 2;
        let wp_y = seg_r.y + seg_r.h + self.px(12.0);
        self.wheel_preview_rect = Rect::new(wp_x, wp_y, wp_side, wp_side);
        let order = model::wheel_order(&self.items);
        let bg_rgb = if self.preview_light {
            (0xf0, 0xf0, 0xf0)
        } else {
            (0x20, 0x20, 0x20)
        };
        let opts = WheelRenderOpts {
            presets: &order,
            active: self.active_id.as_deref(),
            hover: self.wheel_hover,
            selected_id: Some(cur.id.as_str()),
            under_bgra: None,
            bg_rgb,
            light_preview: self.preview_light,
            hz: self.hz,
            vrr: self.vrr,
            target_side_px: wp_side as u32,
        };
        render_wheel_into_surface(&mut self.surface, wp_x, wp_y, text, icons, &opts);
        self.push_hit(
            self.wheel_preview_rect,
            HitId::WheelPreviewArea,
            CursorKind::Arrow,
            true,
        );

        let hint_y = wp_y + wp_side + self.px(10.0);
        self.draw_centered_text(
            text,
            Rect::new(right_card.x + rpad_x, hint_y, right_card.w - 2 * rpad_x, self.px(18.0)),
            "Click any blade to select it",
            SMALL_LPX,
            FontRole::UiRegular,
            pal.dim_text,
        );

        let glow_y = hint_y + self.px(24.0);
        self.draw_left_text(
            text,
            Rect::new(right_card.x + rpad_x, glow_y, right_card.w - 2 * rpad_x, self.px(20.0)),
            "Start button glow",
            TITLE_LPX,
            FontRole::UiBold,
            pal.text,
        );

        let mut gy = glow_y + self.px(24.0);
        let g_row_h = self.px(20.0);
        // Glowing presets first, then the "no glow" lines, so the legend reads top-down.
        let mut items_snap = self.items.clone();
        items_snap.sort_by_key(|p| model::glow_colour(p).is_none());
        for p in &items_snap {
            if gy + g_row_h > right_card.y + right_card.h - self.px(6.0) {
                break;
            }
            if let Some(gc) = model::glow_colour(p) {
                let sw = self.px(11.0);
                let sh = self.px(14.0);
                draw_rounded_box(
                    &mut self.surface,
                    right_card.x + rpad_x,
                    gy + (g_row_h - sh) / 2,
                    sw,
                    sh,
                    2.0 * self.scale,
                    model::parse_rgb(&gc),
                    None,
                    0.0,
                );
                self.draw_left_text(
                    text,
                    Rect::new(
                        right_card.x + rpad_x + sw + self.px(8.0),
                        gy,
                        right_card.w - 2 * rpad_x - sw - self.px(8.0),
                        g_row_h,
                    ),
                    &p.name,
                    UI_LPX,
                    FontRole::UiRegular,
                    pal.text,
                );
            } else {
                let txt = format!("{}: no glow", p.name);
                self.draw_left_text(
                    text,
                    Rect::new(right_card.x + rpad_x, gy, right_card.w - 2 * rpad_x, g_row_h),
                    &txt,
                    UI_LPX,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
            gy += g_row_h + self.px(2.0);
        }

        // ---- Snapshot note line at bottom of Wheel tab ----
        let snap_y = top_y + cols_h + self.px(8.0);
        let st = model::read_state();
        let snap_msg = if let Some(sn) = st.get("snapshot").and_then(Value::as_object) {
            let fcnt = sn
                .get("files")
                .and_then(Value::as_object)
                .map(|m| m.len())
                .unwrap_or(0);
            let cmds: Vec<&str> = sn
                .get("commands")
                .and_then(Value::as_object)
                .map(|m| m.keys().map(|k| model::setting_title(k)).collect())
                .unwrap_or_default();
            let sw = if cmds.is_empty() {
                "no switches".to_string()
            } else {
                cmds.join(", ")
            };
            format!("Saved settings for Normal: ({fcnt} file(s), {sw}).")
        } else {
            "Nothing saved for Normal yet: the first preset you apply saves the settings it changes."
                .to_string()
        };
        self.draw_left_text(
            text,
            Rect::new(pane.x + pad, snap_y, pane.w - 2 * pad, snap_h),
            &snap_msg,
            SMALL_LPX,
            FontRole::UiRegular,
            pal.dim_text,
        );
    }

    fn setting_note(&mut self, preset: &Preset, key: &str) -> String {
        if preset.restore {
            return String::new();
        }
        let val = preset.settings.get_value(key);
        let Some(v) = val else {
            if key == "gpu_watts" {
                return if !self.ctx.has_nvidia() {
                    NOT_GPU.into()
                } else if let Some(info) = model::gpu_info(&mut self.ctx) {
                    let def_part = info
                        .limits
                        .default
                        .map(|d| format!(", default {d} W"))
                        .unwrap_or_default();
                    match (info.limits.min, info.limits.max, info.limits.current) {
                        (Some(lo), Some(hi), Some(cur)) => {
                            format!("now {cur} W (range {lo}..{hi} W{def_part})")
                        }
                        (Some(lo), Some(hi), None) => format!("range {lo}..{hi} W{def_part}"),
                        (_, _, Some(cur)) => format!("now {cur} W{def_part}"),
                        _ => String::new(),
                    }
                } else {
                    NOT_YET.into()
                };
            }
            return String::new();
        };
        let pl = model::plan_setting(key, &v, &mut self.ctx);
        let mut bits = Vec::new();
        let sw = model::short_when(&pl.when);
        if !sw.is_empty() && sw != "now" {
            bits.push(sw);
        }
        bits.extend(pl.notes);
        bits.join(" · ")
    }

    fn paint_start_tab(&mut self, text: &mut Option<TextEngine>, pal: Palette, pane: Rect) {
        let pad = self.px(12.0);
        let sb_w = self.px(12.0);
        let content_w = pane.w - 2 * pad - sb_w;
        let inner_top = pane.y + self.px(START_PAD_TOP_LOGICAL);
        let inner_bot = pane.y + pane.h - self.px(START_PAD_BOT_LOGICAL);

        let card1_h = self.px(START_CARD1_H_LOGICAL);
        let card2_h = self.px(START_CARD2_H_LOGICAL)
            + if self.layers_expanded { self.px(START_LAYERS_EXTRA_H_LOGICAL) } else { 0 };
        let card3_h = self.px(START_CARD3_H_LOGICAL);
        let gap = self.px(START_CARD_GAP_LOGICAL);
        let total_h = card1_h + gap + card2_h + gap + card3_h + self.px(START_TAIL_LOGICAL);
        let view_h = (inner_bot - inner_top).max(self.px(100.0));
        self.start_max_scroll = (total_h - view_h).max(0);
        self.start_scroll_y = self.start_scroll_y.clamp(0, self.start_max_scroll);

        let cy0 = inner_top - self.start_scroll_y;
        let cx = pane.x + pad;

        // ---- Card 1: Master toggles (effectsCard) ----
        let c1 = Rect::new(cx, cy0, content_w, card1_h);
        if c1.y + c1.h > inner_top && c1.y < inner_bot {
            self.draw_card(pal, c1);
            let r1 = Rect::new(c1.x + self.px(12.0), c1.y + self.px(8.0), c1.w - self.px(24.0), self.px(20.0));
            self.draw_checkbox(
                text,
                pal,
                r1,
                "Enable Start button effects (glow, custom patterns, and activity signals)",
                self.effects,
                true,
                self.hover_hit == Some(HitId::ChkEffects),
            );
            self.push_hit(r1, HitId::ChkEffects, CursorKind::Pointer, true);

            let priv_en = !self.effects;
            let r2 = Rect::new(
                c1.x + self.px(34.0),
                c1.y + self.px(32.0),
                c1.w - self.px(46.0),
                self.px(20.0),
            );
            self.draw_checkbox(
                text,
                pal,
                r2,
                "Still show microphone and camera signals when effects are off",
                self.privacy,
                priv_en,
                self.hover_hit == Some(HitId::ChkPrivacy),
            );
            self.push_hit(r2, HitId::ChkPrivacy, CursorKind::Pointer, priv_en);
        }

        // ---- Card 2: "Patterns & button designer" ----
        let c2 = Rect::new(cx, c1.y + c1.h + gap, content_w, card2_h);
        if c2.y + c2.h > inner_top && c2.y < inner_bot {
            self.draw_card(pal, c2);
            let p_x = self.px(14.0);
            let p_y = self.px(10.0);
            self.draw_left_text(
                text,
                Rect::new(c2.x + p_x, c2.y + p_y, c2.w - 2 * p_x, self.px(20.0)),
                "Patterns & button designer",
                TITLE_LPX,
                FontRole::UiBold,
                pal.text,
            );

            let body_y = c2.y + p_y + self.px(24.0);
            let left_w = self.px(225.0);
            let right_w = self.px(248.0);
            let gap = self.px(16.0);
            let mid_w = (c2.w - 2 * p_x - left_w - right_w - 2 * gap).max(self.px(280.0));
            let lx = c2.x + p_x;
            let mx = lx + left_w + gap;
            let rx = mx + mid_w + gap;

            // Left: Patterns list
            self.draw_left_text(
                text,
                Rect::new(lx, body_y, left_w, self.px(18.0)),
                "Patterns:",
                UI_LPX,
                FontRole::UiRegular,
                pal.text,
            );
            let btn_h = self.px(26.0);
            let plist_y = body_y + self.px(22.0);
            let plist_h = (c2.h - p_y * 2 - self.px(48.0) - btn_h - self.px(8.0)).max(self.px(120.0));
            let plist_r = Rect::new(lx, plist_y, left_w, plist_h);
            draw_rounded_box(
                &mut self.surface,
                plist_r.x,
                plist_r.y,
                plist_r.w,
                plist_r.h,
                6.0 * self.scale,
                pal.window,
                Some(pal.card_border),
                1.0 * self.scale,
            );

            let all_pats: Vec<LogoPattern> = self.all_patterns().into_iter().cloned().collect();
            let filt = fold_name(self.filter_text.trim());
            let prow_h = self.px(30.0);
            let mut pry = plist_r.y + self.px(6.0);
            for (idx, pat) in all_pats.iter().enumerate() {
                if !filt.is_empty() && !fold_name(&pat.name).contains(&filt) {
                    continue;
                }
                if pry + prow_h > plist_r.y + plist_r.h - self.px(4.0) {
                    break;
                }
                let rr = Rect::new(plist_r.x + self.px(6.0), pry, plist_r.w - self.px(12.0), prow_h);
                let sel = pat.id == self.cur_pat_id;
                let hov = self.hover_hit == Some(HitId::PatternRow(idx));
                if sel || hov {
                    draw_rounded_box(
                        &mut self.surface,
                        rr.x,
                        rr.y,
                        rr.w,
                        rr.h,
                        4.0 * self.scale,
                        if sel { pal.selection } else { pal.hover },
                        None,
                        0.0,
                    );
                }
                let th_sz = self.px(20.0);
                let th_x = rr.x + self.px(6.0);
                let th_y = rr.y + (rr.h - th_sz) / 2;
                draw_pattern_thumb(
                    &mut self.surface,
                    th_x,
                    th_y,
                    th_sz,
                    pat,
                    pal.accent,
                );
                let lbl = if pat.builtin {
                    format!("{}  (built in)", pat.name)
                } else {
                    pat.name.clone()
                };
                self.draw_left_text(
                    text,
                    Rect::new(rr.x + th_sz + self.px(12.0), rr.y, rr.w - th_sz - self.px(16.0), rr.h),
                    &lbl,
                    UI_LPX,
                    FontRole::UiRegular,
                    pal.text,
                );
                self.push_hit(rr, HitId::PatternRow(idx), CursorKind::Pointer, true);
                pry += prow_h + self.px(2.0);
            }

            let pby = plist_r.y + plist_r.h + self.px(8.0);
            let pbg = self.px(4.0);
            let pbw = (left_w - 2 * pbg) / 3;
            let del_en = !self.is_current_pattern_builtin();
            for (k, (lbl, hit, en)) in [
                ("New", HitId::PatNew, true),
                ("Duplicate", HitId::PatDup, true),
                ("Delete", HitId::PatDel, del_en),
            ]
            .into_iter()
            .enumerate()
            {
                let br = Rect::new(lx + k as i32 * (pbw + pbg), pby, pbw, btn_h);
                self.draw_button(text, pal, br, lbl, false, en, self.hover_hit == Some(hit));
                self.push_hit(br, hit, CursorKind::Pointer, en);
            }

            // Middle: Designer
            let cur_pat = self
                .current_pattern()
                .cloned()
                .unwrap_or_else(|| model::builtin_patterns().remove(0));
            let editable = !cur_pat.builtin;
            let mlbl_w = self.px(110.0);
            let mfx = mx + mlbl_w;
            let mfw = (mid_w - mlbl_w).max(self.px(160.0));
            let ctrl_h = self.px(24.0);
            let mut my = body_y;

            self.draw_left_text(
                text,
                Rect::new(mx, my, mlbl_w, ctrl_h),
                "Name:",
                UI_LPX,
                FontRole::UiRegular,
                pal.text,
            );
            let pnr = Rect::new(mfx, my, mfw, ctrl_h);
            self.draw_text_input(
                text,
                pal,
                pnr,
                &cur_pat.name,
                "",
                self.focus == FocusField::PatternName,
                editable,
            );
            self.push_hit(pnr, HitId::InputPatternName, CursorKind::Text, editable);
            my += ctrl_h + self.px(4.0);

            if cur_pat.builtin {
                self.draw_left_text(
                    text,
                    Rect::new(mfx, my, mfw, self.px(16.0)),
                    "Built in: Duplicate to customize",
                    SMALL_LPX,
                    FontRole::UiRegular,
                    pal.dim_text,
                );
                my += self.px(20.0);
            } else {
                my += self.px(6.0);
            }

            // Tile painter: 3×3 grid of 48×48 logical px sharp 90° cells
            self.draw_left_text(
                text,
                Rect::new(mx, my, mlbl_w, ctrl_h),
                "Tile painter:",
                UI_LPX,
                FontRole::UiRegular,
                pal.text,
            );
            let cell_sz = self.px(48.0);
            let cell_gap = self.px(4.0);
            for i in 0..9usize {
                let r = (i / 3) as i32;
                let c = (i % 3) as i32;
                let cr = Rect::new(
                    mfx + c * (cell_sz + cell_gap),
                    my + r * (cell_sz + cell_gap),
                    cell_sz,
                    cell_sz,
                );
                draw_logo_cell(
                    &mut self.surface,
                    cr.x,
                    cr.y,
                    cell_sz,
                    &cur_pat.squares[i],
                    &cur_pat.off,
                    editable,
                    self.hover_hit == Some(HitId::LogoTile(i)),
                    pal.text,
                    pal.pane,
                    pal.accent,
                    self.scale,
                );
                self.push_hit(cr, HitId::LogoTile(i), CursorKind::Pointer, editable);
            }
            my += 3 * cell_sz + 2 * cell_gap + self.px(8.0);

            // Brush mode pills: Menu | Base | Ink | Accent | Off
            let mut bx = mfx;
            let bh = self.px(22.0);
            for (idx, (lbl, spec)) in [
                ("Menu", None),
                ("Base", Some("base")),
                ("Ink", Some("ink")),
                ("Accent", Some("accent")),
                ("Off", Some("off")),
            ]
            .into_iter()
            .enumerate()
            {
                let bw_m = text
                    .as_mut()
                    .map(|e| e.measure_width(lbl, SMALL_LPX, self.scale, FontRole::UiRegular))
                    .unwrap_or(self.px(36.0))
                    + self.px(16.0);
                let br = Rect::new(bx, my, bw_m, bh);
                let checked = self.active_brush.as_deref() == spec;
                draw_rounded_box(
                    &mut self.surface,
                    br.x,
                    br.y,
                    br.w,
                    br.h,
                    4.0 * self.scale,
                    if checked { pal.hover } else { pal.btn_bg },
                    Some(if checked { pal.accent } else { pal.border }),
                    if checked { 2.0 * self.scale } else { 1.0 * self.scale },
                );
                self.draw_centered_text(
                    text,
                    br,
                    lbl,
                    SMALL_LPX,
                    FontRole::UiRegular,
                    if editable { pal.text } else { pal.disabled },
                );
                self.push_hit(br, HitId::BrushMode(idx), CursorKind::Pointer, editable);
                bx += bw_m + self.px(4.0);
            }
            my += bh + self.px(4.0);

            // Quick color swatches + Custom...
            let mut sx = mfx;
            let sw_sz = self.px(22.0);
            for (qi, &(_nm, hex)) in QUICK_COLOURS.iter().enumerate() {
                let sr = Rect::new(sx, my, sw_sz, sw_sz);
                let checked = self.active_brush.as_deref() == Some(hex);
                draw_rounded_box(
                    &mut self.surface,
                    sr.x,
                    sr.y,
                    sr.w,
                    sr.h,
                    3.0 * self.scale,
                    pal.btn_bg,
                    Some(if checked { pal.accent } else { pal.border }),
                    if checked { 2.0 * self.scale } else { 1.0 * self.scale },
                );
                let ins = self.px(4.0);
                let raw = model::parse_rgb(hex);
                let col = if editable {
                    raw
                } else {
                    mix_rgb(pal.pane, raw, 0.4)
                };
                self.surface
                    .fill_rect(sr.x + ins, sr.y + ins, sr.w - 2 * ins, sr.h - 2 * ins, col);
                self.push_hit(sr, HitId::BrushQuick(qi), CursorKind::Pointer, editable);
                sx += sw_sz + self.px(4.0);
            }
            let cust_r = Rect::new(sx, my, self.px(68.0), sw_sz);
            self.draw_button(
                text,
                pal,
                cust_r,
                "Custom...",
                false,
                editable,
                self.hover_hit == Some(HitId::BrushCustom),
            );
            self.push_hit(cust_r, HitId::BrushCustom, CursorKind::Pointer, editable);
            my += sw_sz + self.px(8.0);

            // "Off" tiles & Low-contrast tiles
            self.draw_left_text(
                text,
                Rect::new(mx, my, mlbl_w, ctrl_h),
                "\"Off\" tiles:",
                UI_LPX,
                FontRole::UiRegular,
                pal.text,
            );
            let offr = Rect::new(mfx, my, mfw, ctrl_h);
            self.draw_combo(
                text,
                pal,
                offr,
                if cur_pat.off == "dark" { "Dark squares" } else { "Not drawn" },
                editable,
                self.hover_hit == Some(HitId::ComboOffTiles),
            );
            self.push_hit(offr, HitId::ComboOffTiles, CursorKind::Pointer, editable);
            my += ctrl_h + self.px(6.0);

            self.draw_left_text(
                text,
                Rect::new(mx, my, mlbl_w, ctrl_h),
                "Low-contrast tiles:",
                UI_LPX,
                FontRole::UiRegular,
                pal.text,
            );
            let lcr = Rect::new(mfx, my, mfw, ctrl_h);
            let lc_lbl = match self.low_contrast.as_str() {
                "shade" => "Shaded",
                "as-is" => "As they are",
                _ => "Thin outline",
            };
            self.draw_combo(
                text,
                pal,
                lcr,
                lc_lbl,
                true,
                self.hover_hit == Some(HitId::ComboLowContrast),
            );
            self.push_hit(lcr, HitId::ComboLowContrast, CursorKind::Pointer, true);
            my += ctrl_h + self.px(8.0);

            // Background glow ToggleCard
            let glow_h = self.px(116.0);
            let gcard = Rect::new(mx, my, mid_w, glow_h);
            self.draw_card(pal, gcard);
            let glow_on = cur_pat.glow.is_some();
            let gchk_r = Rect::new(gcard.x + self.px(12.0), gcard.y + self.px(8.0), gcard.w - self.px(24.0), self.px(20.0));
            self.draw_checkbox(
                text,
                pal,
                gchk_r,
                "Background glow",
                glow_on,
                editable,
                self.hover_hit == Some(HitId::ChkGlow),
            );
            self.push_hit(gchk_r, HitId::ChkGlow, CursorKind::Pointer, editable);

            let gen = editable && glow_on;
            let glbl_w = self.px(64.0);
            let gfx = gcard.x + self.px(12.0) + glbl_w;
            let gfw = gcard.w - self.px(24.0) - glbl_w;
            let mut ggy = gcard.y + self.px(32.0);
            let gch = self.px(22.0);
            let gcol_lbl = match cur_pat.glow.as_ref().map(|g| g.colour.as_str()) {
                Some("accent") | None => "Accent colour".to_string(),
                Some(hex) => format!("Own: {hex}"),
            };
            self.draw_left_text(
                text,
                Rect::new(gcard.x + self.px(12.0), ggy, glbl_w, gch),
                "Colour:",
                UI_LPX,
                FontRole::UiRegular,
                if gen { pal.text } else { pal.dim_text },
            );
            let gcol_r = Rect::new(gfx, ggy, gfw, gch);
            self.draw_combo(text, pal, gcol_r, &gcol_lbl, gen, self.hover_hit == Some(HitId::ComboGlowCol));
            self.push_hit(gcol_r, HitId::ComboGlowCol, CursorKind::Pointer, gen);
            ggy += gch + self.px(5.0);

            let gstr = cur_pat.glow.as_ref().map(|g| g.strength).unwrap_or(60);
            self.draw_left_text(
                text,
                Rect::new(gcard.x + self.px(12.0), ggy, glbl_w, gch),
                "Strength:",
                UI_LPX,
                FontRole::UiRegular,
                if gen { pal.text } else { pal.dim_text },
            );
            self.draw_spinbox(
                text,
                pal,
                Rect::new(gfx, ggy, gfw, gch),
                &format!("{gstr} %"),
                gen,
                HitId::SpinGlowStrBody,
                HitId::SpinGlowStrUp,
                HitId::SpinGlowStrDown,
            );
            ggy += gch + self.px(5.0);

            let gsize = cur_pat.glow.as_ref().map(|g| g.size).unwrap_or(100);
            self.draw_left_text(
                text,
                Rect::new(gcard.x + self.px(12.0), ggy, glbl_w, gch),
                "Size:",
                UI_LPX,
                FontRole::UiRegular,
                if gen { pal.text } else { pal.dim_text },
            );
            self.draw_spinbox(
                text,
                pal,
                Rect::new(gfx, ggy, gfw, gch),
                &format!("{gsize} % of the button"),
                gen,
                HitId::SpinGlowSizeBody,
                HitId::SpinGlowSizeUp,
                HitId::SpinGlowSizeDown,
            );
            my += glow_h + self.px(8.0);

            // Glow animation row
            self.draw_left_text(
                text,
                Rect::new(mx, my, mlbl_w, ctrl_h),
                "Glow animation:",
                UI_LPX,
                FontRole::UiRegular,
                pal.text,
            );
            let anim_lbl = match cur_pat.anim.as_str() {
                "pulse" => "Pulse",
                "breathe" => "Breathe",
                _ => "Steady",
            };
            let aw = (mfw - self.px(6.0)) / 2;
            let ar = Rect::new(mfx, my, aw, ctrl_h);
            self.draw_combo(text, pal, ar, anim_lbl, editable, self.hover_hit == Some(HitId::ComboAnim));
            self.push_hit(ar, HitId::ComboAnim, CursorKind::Pointer, editable);
            let per_en = editable && cur_pat.anim != "none";
            self.draw_spinbox(
                text,
                pal,
                Rect::new(ar.x + ar.w + self.px(6.0), my, mfw - aw - self.px(6.0), ctrl_h),
                &format!("{} ms", cur_pat.period_ms),
                per_en,
                HitId::SpinPeriodBody,
                HitId::SpinPeriodUp,
                HitId::SpinPeriodDown,
            );

            // ---- Right: Live preview heroCard (3×2 sharp 90° Start buttons) ----
            let rcard = Rect::new(rx, body_y, right_w, c2.h - p_y * 2 - self.px(28.0));
            self.draw_card(pal, rcard);
            let rpx = self.px(14.0);
            let rpy = self.px(12.0);
            let sseg_w = self.px(122.0);
            let sseg_h = self.px(24.0);
            let sseg_r = Rect::new(rcard.x + rcard.w - rpx - sseg_w, rcard.y + rpy, sseg_w, sseg_h);
            self.draw_left_text(
                text,
                Rect::new(rcard.x + rpx, rcard.y + rpy, rcard.w - 2 * rpx - sseg_w, sseg_h),
                "Live preview",
                TITLE_LPX,
                FontRole::UiBold,
                pal.text,
            );
            self.draw_segbar(
                text,
                pal,
                sseg_r,
                "Classic",
                "Modern",
                self.bar_style == "classic",
                HitId::SegStyleClassic,
                HitId::SegStyleModern,
            );

            let col_w = (rcard.w - 2 * rpx) / 3;
            let head_y = sseg_r.y + sseg_r.h + self.px(10.0);
            let dark_row_y = head_y + self.px(22.0);
            let light_row_y = dark_row_y + self.px(64.0);
            let gscale = self.glow_scale();
            for (ci, (bar, lbl)) in [("small", "Small"), ("normal", "Medium"), ("large", "Large")]
                .into_iter()
                .enumerate()
            {
                let col_x = rcard.x + rpx + ci as i32 * col_w;
                self.draw_centered_text(
                    text,
                    Rect::new(col_x, head_y, col_w, self.px(18.0)),
                    lbl,
                    SMALL_LPX,
                    FontRole::UiRegular,
                    pal.dim_text,
                );
                let (_l, bw_l, bh_l) = model::start_button_size(&self.bar_style, bar);
                let bw = self.px(bw_l as f32);
                let bh = self.px(bh_l as f32);
                let bx = col_x + (col_w - bw) / 2;
                let max_bh = self.px(56.0);
                // Dark bar button
                draw_start_button_preview(
                    &mut self.surface,
                    bx,
                    dark_row_y + (max_bh - bh) / 2,
                    &cur_pat,
                    &self.bar_style,
                    bar,
                    false,
                    self.scale,
                    gscale,
                    &self.low_contrast,
                    pal.accent,
                );
                // Light bar button
                draw_start_button_preview(
                    &mut self.surface,
                    bx,
                    light_row_y + (max_bh - bh) / 2,
                    &cur_pat,
                    &self.bar_style,
                    bar,
                    true,
                    self.scale,
                    gscale,
                    &self.low_contrast,
                    pal.accent,
                );
            }

            let info_y = light_row_y + self.px(66.0);
            let anim_txt = if cur_pat.glow.is_some() && cur_pat.anim != "none" {
                "Live animated preview"
            } else {
                // The card header already says "Live preview"; don't print it twice.
                "Static preview (no animation)"
            };
            self.draw_left_text(
                text,
                Rect::new(rcard.x + rpx, info_y, rcard.w - 2 * rpx, self.px(18.0)),
                anim_txt,
                SMALL_LPX,
                FontRole::UiRegular,
                pal.dim_text,
            );
            let lay_r = Rect::new(rcard.x + rpx, info_y + self.px(22.0), rcard.w - 2 * rpx, self.px(20.0));
            let lay_lbl = if self.layers_expanded {
                "Layer priority ▾"
            } else {
                "Layer priority ▸"
            };
            self.draw_left_text(
                text,
                lay_r,
                lay_lbl,
                SMALL_LPX,
                FontRole::UiRegular,
                if self.hover_hit == Some(HitId::ToggleLayers) {
                    pal.text
                } else {
                    pal.dim_text
                },
            );
            self.push_hit(lay_r, HitId::ToggleLayers, CursorKind::Pointer, true);
            if self.layers_expanded {
                let mut lpy = lay_r.y + lay_r.h + self.px(4.0);
                for (i, line) in LAYER_ORDER.iter().enumerate() {
                    let s = format!("{}. {line}", i + 1);
                    let used = self.draw_wrapped_text(
                        text,
                        Rect::new(rcard.x + rpx, lpy, rcard.w - 2 * rpx, self.px(32.0)),
                        &s,
                        7.8 * PT_TO_PX,
                        FontRole::UiRegular,
                        pal.dim_text,
                        2,
                    );
                    lpy += used + self.px(2.0);
                }
            }
        }

        // ---- Card 3: "Program rules (first matching rule wins)" ----
        let c3 = Rect::new(cx, c2.y + c2.h + gap, content_w, card3_h);
        if c3.y + c3.h > inner_top && c3.y < inner_bot {
            self.draw_card(pal, c3);
            let p_x = self.px(14.0);
            let p_y = self.px(10.0);
            self.draw_left_text(
                text,
                Rect::new(c3.x + p_x, c3.y + p_y, c3.w - 2 * p_x, self.px(20.0)),
                "Program rules (first matching rule wins)",
                TITLE_LPX,
                FontRole::UiBold,
                pal.text,
            );
            let rby = c3.y + p_y + self.px(24.0);
            let half_w = (c3.w - 2 * p_x - self.px(14.0)) / 2;
            let btn_h = self.px(26.0);
            let rlist_h = (c3.h - p_y * 2 - self.px(28.0) - btn_h - self.px(6.0)).max(self.px(60.0));
            let rlist_r = Rect::new(c3.x + p_x, rby, half_w, rlist_h);
            draw_rounded_box(
                &mut self.surface,
                rlist_r.x,
                rlist_r.y,
                rlist_r.w,
                rlist_r.h,
                6.0 * self.scale,
                pal.window,
                Some(pal.card_border),
                1.0 * self.scale,
            );

            let rrow_h = self.px(24.0);
            let mut rry = rlist_r.y + self.px(4.0);
            for i in 0..self.logo_data.rules.len() {
                if rry + rrow_h > rlist_r.y + rlist_r.h - self.px(4.0) {
                    break;
                }
                let r = self.logo_data.rules[i].clone();
                let rr = Rect::new(rlist_r.x + self.px(4.0), rry, rlist_r.w - self.px(8.0), rrow_h);
                let sel = self.cur_rule == Some(i);
                if sel || self.hover_hit == Some(HitId::RuleRow(i)) {
                    draw_rounded_box(
                        &mut self.surface,
                        rr.x,
                        rr.y,
                        rr.w,
                        rr.h,
                        4.0 * self.scale,
                        if sel { pal.selection } else { pal.hover },
                        None,
                        0.0,
                    );
                }
                let when_t = if r.when == "front" { "is in front" } else { "runs" };
                let pnm = self.pattern_name_by_id(&r.pattern);
                let txt = format!(
                    "{}When {} {} → {}",
                    if r.enabled { "" } else { "(off) " },
                    r.value,
                    when_t,
                    pnm
                );
                self.draw_left_text(
                    text,
                    Rect::new(rr.x + self.px(6.0), rr.y, rr.w - self.px(10.0), rr.h),
                    &txt,
                    UI_LPX,
                    FontRole::UiRegular,
                    pal.text,
                );
                self.push_hit(rr, HitId::RuleRow(i), CursorKind::Pointer, true);
                rry += rrow_h + self.px(2.0);
            }

            let rbtn_y = rlist_r.y + rlist_r.h + self.px(6.0);
            let rbg = self.px(4.0);
            let rbw = (half_w - 3 * rbg) / 4;
            let has_r = self.cur_rule.is_some();
            let can_rup = self.cur_rule.is_some_and(|i| i > 0);
            let can_rdn = self
                .cur_rule
                .is_some_and(|i| i + 1 < self.logo_data.rules.len());
            for (k, (lbl, hit, en)) in [
                ("Add rule", HitId::RuleAdd, true),
                ("Remove rule", HitId::RuleDel, has_r),
                ("Up", HitId::RuleUp, can_rup),
                ("Down", HitId::RuleDown, can_rdn),
            ]
            .into_iter()
            .enumerate()
            {
                let br = Rect::new(rlist_r.x + k as i32 * (rbw + rbg), rbtn_y, rbw, btn_h);
                self.draw_button(text, pal, br, lbl, false, en, self.hover_hit == Some(hit));
                self.push_hit(br, hit, CursorKind::Pointer, en);
            }

            // Right rule editor form
            let rfx0 = rlist_r.x + half_w + self.px(14.0);
            let rlbl_w = self.px(94.0);
            let rfx = rfx0 + rlbl_w;
            let rfw = (half_w - rlbl_w).max(self.px(120.0));
            let cur_r = self.cur_rule.and_then(|i| self.logo_data.rules.get(i)).cloned();
            let ren = cur_r.is_some();
            let mut rfy = rby;
            let rch = self.px(22.0);

            let ech_r = Rect::new(rfx, rfy, rfw, self.px(20.0));
            self.draw_checkbox(
                text,
                pal,
                ech_r,
                "This rule is on",
                cur_r.as_ref().is_some_and(|r| r.enabled),
                ren,
                self.hover_hit == Some(HitId::ChkRuleEnabled),
            );
            self.push_hit(ech_r, HitId::ChkRuleEnabled, CursorKind::Pointer, ren);
            rfy += self.px(24.0);

            self.draw_left_text(
                text,
                Rect::new(rfx0, rfy, rlbl_w, rch),
                "Match by:",
                UI_LPX,
                FontRole::UiRegular,
                if ren { pal.text } else { pal.dim_text },
            );
            let by_lbl = match cur_r.as_ref().map(|r| r.by.as_str()) {
                Some("exe") => "Program file (path or name)",
                Some("wm_class") => "Window class",
                _ => "Process name",
            };
            let by_r = Rect::new(rfx, rfy, rfw, rch);
            self.draw_combo(text, pal, by_r, by_lbl, ren, self.hover_hit == Some(HitId::ComboRuleBy));
            self.push_hit(by_r, HitId::ComboRuleBy, CursorKind::Pointer, ren);
            rfy += rch + self.px(5.0);

            self.draw_left_text(
                text,
                Rect::new(rfx0, rfy, rlbl_w, rch),
                "Program:",
                UI_LPX,
                FontRole::UiRegular,
                if ren { pal.text } else { pal.dim_text },
            );
            let run_w = self.px(128.0);
            let prg_r = Rect::new(rfx, rfy, (rfw - run_w - self.px(6.0)).max(self.px(60.0)), rch);
            self.draw_text_input(
                text,
                pal,
                prg_r,
                cur_r.as_ref().map(|r| r.value.as_str()).unwrap_or(""),
                "e.g. mygame",
                self.focus == FocusField::RuleProgram,
                ren,
            );
            self.push_hit(prg_r, HitId::InputRuleProgram, CursorKind::Text, ren);
            let run_r = Rect::new(prg_r.x + prg_r.w + self.px(6.0), rfy, run_w, rch);
            self.draw_button(
                text,
                pal,
                run_r,
                "Running programs...",
                false,
                ren,
                self.hover_hit == Some(HitId::BtnRunningProgs),
            );
            self.push_hit(run_r, HitId::BtnRunningProgs, CursorKind::Pointer, ren);
            rfy += rch + self.px(5.0);

            self.draw_left_text(
                text,
                Rect::new(rfx0, rfy, rlbl_w, rch),
                "When it:",
                UI_LPX,
                FontRole::UiRegular,
                if ren { pal.text } else { pal.dim_text },
            );
            let wh_lbl = if cur_r.as_ref().is_some_and(|r| r.when == "front") {
                "is in front"
            } else {
                "runs"
            };
            let wh_r = Rect::new(rfx, rfy, rfw, rch);
            self.draw_combo(text, pal, wh_r, wh_lbl, ren, self.hover_hit == Some(HitId::ComboRuleWhen));
            self.push_hit(wh_r, HitId::ComboRuleWhen, CursorKind::Pointer, ren);
            rfy += rch + self.px(5.0);

            self.draw_left_text(
                text,
                Rect::new(rfx0, rfy, rlbl_w, rch),
                "Show pattern:",
                UI_LPX,
                FontRole::UiRegular,
                if ren { pal.text } else { pal.dim_text },
            );
            let rp_lbl = cur_r
                .as_ref()
                .map(|r| self.pattern_name_by_id(&r.pattern))
                .unwrap_or_default();
            let rp_r = Rect::new(rfx, rfy, rfw, rch);
            self.draw_combo(text, pal, rp_r, &rp_lbl, ren, self.hover_hit == Some(HitId::ComboRulePattern));
            self.push_hit(rp_r, HitId::ComboRulePattern, CursorKind::Pointer, ren);
        }

        // Clip overhang above/below tab pane neatly
        self.surface.fill_rect(pane.x, 0, pane.w, pane.y, pal.window);
        // Re-stroke top & bottom pane borders over any scrolled clip
        let bw = self.px(1.0).max(1);
        self.surface.fill_rect(pane.x, pane.y, pane.w, bw, pal.border);
        self.surface.fill_rect(pane.x, pane.y + pane.h - bw, pane.w, bw, pal.border);
        self.surface.fill_rect(pane.x, pane.y + pane.h, pane.w, (self.h as i32 - pane.y - pane.h).max(0), pal.window);

        // Redraw active tab bar seam on top
        let tab_h = self.px(25.0);
        let pad_top = self.px(10.0);
        let mut tx = pad_top;
        for (tab_kind, label) in [(ConfigTab::Wheel, "Wheel"), (ConfigTab::Start, "Start button")] {
            let tw = text
                .as_mut()
                .map(|e| e.measure_width(label, UI_LPX, self.scale, FontRole::UiRegular))
                .unwrap_or(self.px(60.0))
                + self.px(24.0);
            let active = self.tab == tab_kind;
            let tr = Rect::new(tx, pad_top, tw, tab_h + if active { bw } else { 0 });
            self.surface.fill_rect(tr.x, tr.y, tr.w, tr.h, if active { pal.window } else { pal.tab_inactive });
            self.surface.fill_rect(tr.x, tr.y, tr.w, bw, pal.border);
            self.surface.fill_rect(tr.x, tr.y, bw, tr.h, pal.border);
            self.surface.fill_rect(tr.x + tr.w - bw, tr.y, bw, tr.h, pal.border);
            if active {
                self.surface.fill_rect(tr.x + bw, pane.y, tr.w - 2 * bw, bw + 1, pal.window);
            }
            self.draw_centered_text(text, tr, label, UI_LPX, FontRole::UiRegular, pal.text);
            tx += tw + self.px(2.0);
        }

        // Scrollbar track on right of Start tab
        let track_x = pane.x + pane.w - sb_w - self.px(2.0);
        let track_y = pane.y + self.px(2.0);
        let track_h = pane.h - self.px(4.0);
        let min_hit_w = (14.0 * self.scale).round() as i32;
        self.start_sb = VScrollbar::compute(
            track_x,
            track_y,
            sb_w,
            track_h,
            view_h,
            total_h,
            self.start_scroll_y,
            self.px(28.0),
            min_hit_w,
        );
        if let Some(sb) = self.start_sb {
            self.surface.fill_rect(
                sb.track_x,
                sb.track_y,
                sb.track_w,
                sb.track_h,
                if pal.light { (0xe4, 0xe4, 0xe4) } else { (0x17, 0x17, 0x17) },
            );
            let thumb_col = if self.start_sb_drag.is_some() {
                if pal.light { (0x60, 0x60, 0x60) } else { (0x92, 0x92, 0x92) }
            } else if self.start_sb_hover {
                if pal.light { (0x96, 0x96, 0x96) } else { (0x6e, 0x6e, 0x6e) }
            } else if pal.light {
                (0xb8, 0xb8, 0xb8)
            } else {
                (0x4d, 0x4d, 0x4d)
            };
            self.surface.fill_rect(
                sb.track_x + self.px(2.0),
                sb.thumb_y,
                (sb.track_w - self.px(4.0)).max(2),
                sb.thumb_h,
                thumb_col,
            );
        }
    }

    // -----------------------------------------------------------------------
    // Primitive Widget Drawing Helpers
    // -----------------------------------------------------------------------

    fn draw_card(&mut self, pal: Palette, r: Rect) {
        draw_rounded_box(
            &mut self.surface,
            r.x,
            r.y,
            r.w,
            r.h,
            8.0 * self.scale,
            pal.pane,
            Some(pal.card_border),
            1.0 * self.scale,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_button(
        &mut self,
        text: &mut Option<TextEngine>,
        pal: Palette,
        r: Rect,
        label: &str,
        is_default: bool,
        enabled: bool,
        hovered: bool,
    ) {
        let bg = if !enabled {
            if pal.light { (0xec, 0xec, 0xec) } else { (0x2a, 0x2a, 0x2a) }
        } else if hovered {
            pal.btn_hover
        } else {
            pal.btn_bg
        };
        let border = if is_default && enabled {
            pal.accent
        } else if !enabled {
            if pal.light { (0xc8, 0xc8, 0xc8) } else { (0x4a, 0x4a, 0x4a) }
        } else if hovered {
            if pal.light { pal.accent } else { (0xd6, 0xd6, 0xd6) }
        } else {
            pal.btn_border
        };
        let bw = if is_default && enabled {
            self.px(2.0).max(2)
        } else {
            self.px(1.0).max(1)
        };
        self.surface.fill_rect(r.x, r.y, r.w, r.h, bg);
        self.surface.stroke_rect(r.x, r.y, r.w, r.h, bw, border);
        let fg = if enabled { pal.text } else { pal.disabled };
        self.draw_centered_text(text, r, label, UI_LPX, FontRole::UiRegular, fg);
    }

    fn draw_colour_button(
        &mut self,
        text: &mut Option<TextEngine>,
        pal: Palette,
        r: Rect,
        hex: &str,
        hovered: bool,
    ) {
        let bg = if hovered { pal.btn_hover } else { pal.btn_bg };
        let border = if hovered {
            if pal.light { pal.accent } else { (0xd6, 0xd6, 0xd6) }
        } else {
            pal.btn_border
        };
        self.surface.fill_rect(r.x, r.y, r.w, r.h, bg);
        self.surface.stroke_rect(r.x, r.y, r.w, r.h, self.px(1.0).max(1), border);
        let tw = text
            .as_mut()
            .map(|e| e.measure_width(hex, UI_LPX, self.scale, FontRole::UiRegular))
            .unwrap_or(self.px(52.0));
        let sw_d = self.px(12.0);
        let gap = self.px(6.0);
        let total = sw_d + gap + tw;
        let x0 = r.x + (r.w - total) / 2;
        draw_circle(
            &mut self.surface,
            x0 as f32 + sw_d as f32 * 0.5,
            r.y as f32 + r.h as f32 * 0.5,
            sw_d as f32 * 0.5,
            model::parse_rgb(hex),
            Some(pal.border),
        );
        self.draw_left_text(
            text,
            Rect::new(x0 + sw_d + gap, r.y, tw + self.px(4.0), r.h),
            hex,
            UI_LPX,
            FontRole::UiRegular,
            pal.text,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text_input(
        &mut self,
        text: &mut Option<TextEngine>,
        pal: Palette,
        r: Rect,
        val: &str,
        placeholder: &str,
        focused: bool,
        enabled: bool,
    ) {
        let bg = if enabled {
            pal.input_bg
        } else if pal.light {
            (0xf4, 0xf4, 0xf4)
        } else {
            (0x21, 0x21, 0x21)
        };
        let border = if focused {
            pal.accent
        } else if !enabled {
            pal.card_border
        } else {
            pal.border
        };
        self.surface.fill_rect(r.x, r.y, r.w, r.h, bg);
        self.surface.stroke_rect(
            r.x,
            r.y,
            r.w,
            r.h,
            if focused { self.px(1.5).max(1) } else { self.px(1.0).max(1) },
            border,
        );
        let pad = self.px(6.0);
        let show = if val.is_empty() && !focused {
            placeholder
        } else {
            val
        };
        let fg = if !enabled {
            pal.dim_text
        } else if val.is_empty() && !focused {
            pal.dim_text
        } else {
            pal.text
        };
        self.draw_left_text(
            text,
            Rect::new(r.x + pad, r.y, (r.w - 2 * pad).max(4), r.h),
            show,
            UI_LPX,
            FontRole::UiRegular,
            fg,
        );
        if focused && enabled {
            let prefix: String = val.chars().take(self.caret).collect();
            let cw = text
                .as_mut()
                .map(|e| e.measure_width(&prefix, UI_LPX, self.scale, FontRole::UiRegular))
                .unwrap_or(0);
            let cx = (r.x + pad + cw).min(r.x + r.w - pad);
            self.surface.fill_rect(
                cx,
                r.y + self.px(4.0),
                self.px(1.0).max(1),
                r.h - self.px(8.0),
                pal.text,
            );
        }
    }

    fn draw_combo(
        &mut self,
        text: &mut Option<TextEngine>,
        pal: Palette,
        r: Rect,
        label: &str,
        enabled: bool,
        hovered: bool,
    ) {
        let bg = if !enabled {
            if pal.light { (0xec, 0xec, 0xec) } else { (0x2b, 0x2b, 0x2b) }
        } else if hovered {
            pal.btn_hover
        } else {
            pal.btn_bg
        };
        let border = if !enabled {
            pal.card_border
        } else if hovered {
            if pal.light { pal.accent } else { (0xa8, 0xa8, 0xa8) }
        } else {
            pal.border
        };
        self.surface.fill_rect(r.x, r.y, r.w, r.h, bg);
        self.surface.stroke_rect(r.x, r.y, r.w, r.h, self.px(1.0).max(1), border);
        let pad = self.px(7.0);
        let arrow_w = self.px(20.0);
        let fg = if enabled { pal.text } else { pal.dim_text };
        self.draw_left_text(
            text,
            Rect::new(r.x + pad, r.y, (r.w - pad - arrow_w).max(8), r.h),
            label,
            UI_LPX,
            FontRole::UiRegular,
            fg,
        );
        // Downward chevron arrow
        let acx = r.x + r.w - arrow_w / 2;
        let acy = r.y + r.h / 2;
        let ah = self.px(3.0).max(2);
        for row in 0..ah {
            let span = (ah - row) * 2 - 1;
            self.surface
                .fill_rect(acx - span / 2, acy - ah / 2 + row, span, 1, fg);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_spinbox(
        &mut self,
        text: &mut Option<TextEngine>,
        pal: Palette,
        r: Rect,
        label: &str,
        enabled: bool,
        body_hit: HitId,
        up_hit: HitId,
        dn_hit: HitId,
    ) {
        let bg = if enabled { pal.input_bg } else { pal.btn_bg };
        self.surface.fill_rect(r.x, r.y, r.w, r.h, bg);
        self.surface.stroke_rect(
            r.x,
            r.y,
            r.w,
            r.h,
            self.px(1.0).max(1),
            if enabled { pal.border } else { pal.card_border },
        );
        let sw = self.px(18.0);
        let fg = if enabled { pal.text } else { pal.dim_text };
        self.draw_left_text(
            text,
            Rect::new(r.x + self.px(6.0), r.y, (r.w - sw - self.px(8.0)).max(8), r.h),
            label,
            UI_LPX,
            FontRole::UiRegular,
            fg,
        );
        let sx = r.x + r.w - sw;
        let half = r.h / 2;
        let up_r = Rect::new(sx, r.y, sw, half);
        let dn_r = Rect::new(sx, r.y + half, sw, r.h - half);
        self.surface.fill_rect(
            up_r.x,
            up_r.y + 1,
            up_r.w - 1,
            up_r.h - 1,
            if enabled && self.hover_hit == Some(up_hit) {
                pal.btn_hover
            } else {
                pal.btn_bg
            },
        );
        self.surface.fill_rect(
            dn_r.x,
            dn_r.y,
            dn_r.w - 1,
            dn_r.h - 1,
            if enabled && self.hover_hit == Some(dn_hit) {
                pal.btn_hover
            } else {
                pal.btn_bg
            },
        );
        let acx = sx + sw / 2;
        let ah = self.px(2.5).max(2);
        for row in 0..ah {
            let span = row * 2 + 1;
            self.surface
                .fill_rect(acx - span / 2, up_r.y + (up_r.h - ah) / 2 + row, span, 1, fg);
        }
        for row in 0..ah {
            let span = (ah - row) * 2 - 1;
            self.surface
                .fill_rect(acx - span / 2, dn_r.y + (dn_r.h - ah) / 2 + row, span, 1, fg);
        }
        self.push_hit(Rect::new(r.x, r.y, r.w - sw, r.h), body_hit, CursorKind::Arrow, enabled);
        self.push_hit(up_r, up_hit, CursorKind::Pointer, enabled);
        self.push_hit(dn_r, dn_hit, CursorKind::Pointer, enabled);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_checkbox(
        &mut self,
        text: &mut Option<TextEngine>,
        pal: Palette,
        r: Rect,
        label: &str,
        checked: bool,
        enabled: bool,
        hovered: bool,
    ) {
        let box_sz = self.px(14.0);
        let bx = r.x;
        let by = r.y + (r.h - box_sz) / 2;
        let (fill, border) = if !enabled {
            if checked {
                (
                    if pal.light { (0xbf, 0xbf, 0xbf) } else { (0x55, 0x55, 0x55) },
                    if pal.light { (0xbf, 0xbf, 0xbf) } else { (0x55, 0x55, 0x55) },
                )
            } else {
                (
                    if pal.light { (0xf0, 0xf0, 0xf0) } else { (0x2b, 0x2b, 0x2b) },
                    if pal.light { (0xbf, 0xbf, 0xbf) } else { (0x55, 0x55, 0x55) },
                )
            }
        } else if checked {
            (pal.accent, pal.accent)
        } else {
            (
                pal.check_bg,
                if hovered {
                    if pal.light { pal.accent } else { (0xff, 0xff, 0xff) }
                } else {
                    pal.check_border
                },
            )
        };
        self.surface.fill_rect(bx, by, box_sz, box_sz, fill);
        self.surface
            .stroke_rect(bx, by, box_sz, box_sz, self.px(1.0).max(1), border);
        let fg = if enabled { pal.text } else { pal.disabled };
        self.draw_left_text(
            text,
            Rect::new(bx + box_sz + self.px(7.0), r.y, (r.w - box_sz - self.px(7.0)).max(8), r.h),
            label,
            UI_LPX,
            FontRole::UiRegular,
            fg,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_segbar(
        &mut self,
        text: &mut Option<TextEngine>,
        pal: Palette,
        r: Rect,
        left_lbl: &str,
        right_lbl: &str,
        left_active: bool,
        left_hit: HitId,
        right_hit: HitId,
    ) {
        draw_rounded_box(
            &mut self.surface,
            r.x,
            r.y,
            r.w,
            r.h,
            6.0 * self.scale,
            pal.window,
            Some(pal.card_border),
            1.0 * self.scale,
        );
        let ins = self.px(2.0);
        let gap = self.px(2.0);
        let half = (r.w - 2 * ins - gap) / 2;
        let lr = Rect::new(r.x + ins, r.y + ins, half, r.h - 2 * ins);
        let rr = Rect::new(lr.x + lr.w + gap, r.y + ins, r.w - 2 * ins - half - gap, r.h - 2 * ins);
        for (rect, lbl, active, hit) in [
            (lr, left_lbl, left_active, left_hit),
            (rr, right_lbl, !left_active, right_hit),
        ] {
            if active {
                draw_rounded_box(
                    &mut self.surface,
                    rect.x,
                    rect.y,
                    rect.w,
                    rect.h,
                    4.0 * self.scale,
                    pal.accent_bg,
                    None,
                    0.0,
                );
            } else if self.hover_hit == Some(hit) {
                draw_rounded_box(
                    &mut self.surface,
                    rect.x,
                    rect.y,
                    rect.w,
                    rect.h,
                    4.0 * self.scale,
                    pal.hover,
                    None,
                    0.0,
                );
            }
            self.draw_centered_text(
                text,
                rect,
                lbl,
                UI_LPX,
                if active {
                    FontRole::UiBold
                } else {
                    FontRole::UiRegular
                },
                if active { pal.accent_text } else { pal.dim_text },
            );
            self.push_hit(rect, hit, CursorKind::Pointer, true);
        }
    }

    fn draw_left_text(
        &mut self,
        text: &mut Option<TextEngine>,
        r: Rect,
        s: &str,
        lpx: f32,
        role: FontRole,
        rgb: (u8, u8, u8),
    ) {
        if let Some(eng) = text.as_mut() {
            let (asc, _desc, lh) = eng.line_metrics(lpx, self.scale, role);
            let elided = eng.elide_right(s, r.w.max(8), lpx, self.scale, role);
            let by = r.y + (r.h - lh) / 2 + asc;
            self.surface
                .draw_text(eng, r.x, by, r.x + r.w, &elided, lpx, self.scale, role, rgb);
        }
    }

    fn draw_centered_text(
        &mut self,
        text: &mut Option<TextEngine>,
        r: Rect,
        s: &str,
        lpx: f32,
        role: FontRole,
        rgb: (u8, u8, u8),
    ) {
        if let Some(eng) = text.as_mut() {
            let (asc, _desc, lh) = eng.line_metrics(lpx, self.scale, role);
            let elided = eng.elide_right(s, (r.w - self.px(4.0)).max(8), lpx, self.scale, role);
            let tw = eng.measure_width(&elided, lpx, self.scale, role);
            let bx = r.x + (r.w - tw) / 2;
            let by = r.y + (r.h - lh) / 2 + asc;
            self.surface
                .draw_text(eng, bx, by, r.x + r.w, &elided, lpx, self.scale, role, rgb);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_wrapped_text(
        &mut self,
        text: &mut Option<TextEngine>,
        r: Rect,
        s: &str,
        lpx: f32,
        role: FontRole,
        rgb: (u8, u8, u8),
        max_lines: usize,
    ) -> i32 {
        let Some(eng) = text.as_mut() else {
            return self.px(14.0);
        };
        let (asc, _desc, lh) = eng.line_metrics(lpx, self.scale, role);
        let mut lines: Vec<String> = Vec::new();
        let mut cur = String::new();
        for word in s.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            if eng.measure_width(&cand, lpx, self.scale, role) <= r.w || cur.is_empty() {
                cur = cand;
            } else {
                lines.push(cur);
                cur = word.to_string();
                if lines.len() >= max_lines {
                    break;
                }
            }
        }
        if !cur.is_empty() && lines.len() < max_lines {
            lines.push(cur);
        }
        let mut y = r.y;
        for (idx, line) in lines.iter().enumerate() {
            if y + lh > r.y + r.h + 2 {
                break;
            }
            let out = if idx + 1 == max_lines {
                eng.elide_right(line, r.w.max(8), lpx, self.scale, role)
            } else {
                line.clone()
            };
            self.surface
                .draw_text(eng, r.x, y + asc, r.x + r.w, &out, lpx, self.scale, role, rgb);
            y += lh;
        }
        (y - r.y).max(lh)
    }
}

/// Insert one typed character at `pos` (in chars) when the field has room; returns the new
/// caret. Lengths are counted in characters, so Cyrillic text gets the same room as Latin.
fn insert_typed(s: &mut String, pos: usize, max_len: usize, ch: char) -> Option<usize> {
    let mut chars: Vec<char> = s.chars().collect();
    if chars.len() >= max_len || ch.is_control() {
        return None;
    }
    let pos = pos.min(chars.len());
    chars.insert(pos, ch);
    *s = chars.into_iter().collect();
    Some(pos + 1)
}

/// Case-insensitive key for names and the list filter (Unicode-aware, so "Тиша" and
/// "тиша" count as the same name).
pub(crate) fn fold_name(s: &str) -> String {
    s.to_lowercase()
}

#[cfg(test)]
mod typing_regression_tests {
    use super::*;

    #[test]
    fn test_insert_typed_accepts_ukrainian_letters() {
        let mut s = String::from("Тиа");
        assert_eq!(insert_typed(&mut s, 2, 32, 'ш'), Some(3));
        assert_eq!(s, "Тиша");
        assert_eq!(insert_typed(&mut s, 99, 32, 'ї'), Some(5));
        assert_eq!(s, "Тишаї");
        assert_eq!(insert_typed(&mut s, 0, 32, 'Ґ'), Some(1));
        assert_eq!(s, "ҐТишаї");
    }

    #[test]
    fn test_insert_typed_counts_chars_not_bytes() {
        // 32 Cyrillic chars = 64 bytes: still exactly full, not over.
        let mut s: String = "ж".repeat(31);
        assert_eq!(insert_typed(&mut s, 31, 32, 'є'), Some(32));
        assert_eq!(s.chars().count(), 32);
        assert_eq!(insert_typed(&mut s, 32, 32, 'є'), None, "field is full");
        assert_eq!(insert_typed(&mut String::new(), 0, 32, '\u{7}'), None);
    }

    #[test]
    fn test_fold_name_folds_cyrillic_case() {
        assert_eq!(fold_name("Тиша ҐАНОК"), fold_name("тиша ґанок"));
        assert!(fold_name("Їжак").contains(&fold_name("ЖА")));
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    #[test]
    fn program_rules_card_fits_default_window_without_scrolling() {
        let view = start_tab_view_h_logical(DEFAULT_H_LOGICAL);
        let (_, rules_bottom) = start_rules_card_span_logical(false);
        assert!(
            rules_bottom <= view,
            "Program rules card ends at {rules_bottom} but the default view is only {view} tall"
        );
        assert!(start_tab_content_h_logical(false) <= view);
    }

    #[test]
    fn program_rules_card_reachable_by_scrolling_at_min_size_and_expanded_layers() {
        for layers in [false, true] {
            for win_h in [MIN_H_LOGICAL, DEFAULT_H_LOGICAL] {
                let view = start_tab_view_h_logical(win_h);
                let total = start_tab_content_h_logical(layers);
                let max_scroll = (total - view).max(0.0);
                let (top, bottom) = start_rules_card_span_logical(layers);
                // Scrolled to the end, the whole card sits inside the view.
                assert!(top - max_scroll >= 0.0, "layers={layers} h={win_h}");
                assert!(bottom - max_scroll <= view, "layers={layers} h={win_h}");
            }
        }
    }

    #[test]
    fn default_height_fits_a_1080p_workarea() {
        // 1920x1080 at 100 % with a 40 px taskbar.
        assert!(DEFAULT_H_LOGICAL <= 1040.0);
        assert!(DEFAULT_H_LOGICAL >= MIN_H_LOGICAL);
    }
}
