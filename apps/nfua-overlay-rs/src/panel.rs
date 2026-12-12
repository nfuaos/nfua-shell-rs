//! Hyper-Minimal 3-Big-Tile `Alt+Shift+Z` NFUA Overlay Dock:
//! - Tile 1: Instant Replay (emerald active rim + 1-click `Save (Alt+F10)` micro-button when ON)
//! - Tile 2: Record (crimson active rim + pulsing dot & live `MM:SS` timer when recording)
//! - Tile 3: Perf HUD (electric cyan active rim, 1-click cycle `Off -> Minimal -> Full`)
//! - Right Utility Rail (44-48 lpx wide): Mic, Clips Folder, Settings, Close (`Esc`) with tooltips.
//!
//! Compact top-center obsidian strip (~552 x 156 lpx) with zero settings clutter, keyboard
//! navigation (`Tab`/Arrows/`Return`/`Esc`), and zero focus rectangle until keyboard used.

use std::collections::HashMap;

use nfua_common_rs::i18n;
use nfua_common_rs::modern_ui::{
    fill_rounded_rect, fill_rounded_rect_alpha, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use serde_json::{json, Value};

use crate::draw;
use crate::gpu::GpuStats;
use crate::icons::OverlayIcons;
use crate::replay::{self, Availability};
use crate::settings::{self, BenchSettings, OverlaySettings};
use crate::theme::{self, Palette, Rgb};

pub const PANEL_LOGICAL_W: f32 = 552.0;
pub const PANEL_LOGICAL_H: f32 = 156.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Drawer {
    Replay,
    Record,
    FpsCap,
    Hud,
    Clips,
}

impl Drawer {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Replay => "replay",
            Self::Record => "record",
            Self::FpsCap => "fps_cap",
            Self::Hud => "hud",
            Self::Clips => "clips",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "replay" => Some(Self::Replay),
            "record" => Some(Self::Record),
            "fps_cap" => Some(Self::FpsCap),
            "hud" => Some(Self::Hud),
            "clips" => Some(Self::Clips),
            _ => None,
        }
    }

    pub fn opener_key(self) -> &'static str {
        match self {
            Self::Replay => "replay_toggle",
            Self::Record => "record_toggle",
            Self::FpsCap => "settings",
            Self::Hud => "hud_cycle",
            Self::Clips => "folder",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HitRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl HitRect {
    pub fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && px < self.y + self.h
    }
}

/// Live capture daemon status snapshot (either queried from `nfua-overlay` socket or local dry-run state).
#[derive(Debug, Clone, Default)]
pub struct CaptureState {
    pub replay: bool,
    pub waiting: bool,
    pub capturing: bool,
    pub recording: bool,
    pub record_seconds: i64,
    pub ring_seconds: i64,
    pub ring_bytes: u64,
    pub backend: String,
    pub mic_muted: bool,
    pub mic_open: bool,
    pub busy: bool,
    pub last_saved: Option<String>,
    pub last_error: Option<String>,
    /// Length of the buffer that is running (0 = unknown, use the setting).
    pub buffer_seconds: i64,
    pub recorder_pid: Option<u32>,
}

/// High-level action returned when a tile, rail icon, key, or IPC trigger is activated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PanelAction {
    None,
    ClosePanel,
    ToggleReplay,
    SaveReplay(Option<i64>),
    SetReplaySeconds(i64),
    InstallRecorder,
    ToggleRecord,
    ToggleMic,
    ToggleHotkeys,
    Screenshot,
    OpenSettings(Option<String>),
    OpenBenchmarks,
    OpenHudPreview,
    OpenLastClip,
    OpenFolder,
    CycleHud,
    ToggleHud,
    ToggleBench,
    HudPreset(String),
    SetHudMode(String),
    SetHudBackdrop(String),
    ApplyFpsCap(i32),
    ToggleFpsCap,
    CycleVsync,
    SetVsync(String),
    SetHudOpacity(i64),
    SetHudScale(i64),
    SetMicGain(i64),
}

pub const READONLY_GATED: &[&str] = &[
    "replay_toggle",
    "replay_install",
    "s30",
    "s60",
    "s120",
    "s300",
    "sall",
    "record_toggle",
    "hud_cycle",
    "toggle_hud",
    "hud_off",
    "hud_minimal",
    "hud_full",
    "hud_backdrop_transparent",
    "hud_backdrop_card",
    "fps_cap",
    "fps_cap_0",
    "fps_cap_auto",
    "fps_cap_60",
    "fps_cap_120",
    "fps_cap_141",
    "fps_cap_144",
    "fps_cap_160",
    "fps_cap_240",
    "vsync",
    "vsync_game",
    "vsync_off",
    "vsync_on",
    "p_minimal",
    "p_pro",
    "p_detailed",
    "p_custom",
    "bench",
    "mic",
    "hotkeys_toggle",
    "shot",
    "hud_scale_80",
    "hud_scale_100",
    "hud_scale_125",
];

pub const LEAVES: &[&str] = &["replay_install", "folder", "settings", "shot", "open"];

const RAIL_KEYS: &[&str] = &["shot", "mic", "folder", "settings", "close"];

pub struct PanelState {
    pub cfg: OverlaySettings,
    pub cap: CaptureState,
    pub bench_cfg: BenchSettings,
    pub bench_running: bool,
    pub hud_visible: bool,
    pub gpu: Option<GpuStats>,
    pub monitor_hz: f32,
    pub fps_spin_val: i32,
    pub open_drawer: Option<Drawer>,
    pub focus_key: String,
    pub kbd_focus: bool,
    pub hover_key: Option<String>,
    pub pressed_key: Option<String>,
    pub readonly: Option<String>,
    pub grabbed: bool,
    pub mouse_grabbed: bool,
    pub last_clip: Option<String>,
    pub recorder: Availability,
    pub hits: Vec<(String, HitRect)>,
    pub spin_up_rect: Option<HitRect>,
    pub spin_down_rect: Option<HitRect>,
    pub opacity_slider_rect: Option<HitRect>,
    pub mic_gain_slider_rect: Option<HitRect>,
    pub active_drag_slider: Option<&'static str>,
    pub win_x: i32,
    pub win_y: i32,
    pub win_w: u32,
    pub win_h: u32,
}

impl PanelState {
    pub fn new(cfg: OverlaySettings, readonly: Option<String>, monitor_hz: f32) -> Self {
        let bench_cfg = BenchSettings::load();
        let auto_cap = ((monitor_hz.round() as i32) - 3).max(1);
        let spin = if bench_cfg.fps_limit > 0 {
            bench_cfg.fps_limit
        } else {
            auto_cap
        };
        let cap = CaptureState {
            mic_muted: settings::mic_muted(),
            ..CaptureState::default()
        };
        let last_clip = settings::last_clip_on_disk();
        Self {
            cfg,
            cap,
            bench_cfg,
            bench_running: false,
            hud_visible: false,
            gpu: None,
            monitor_hz,
            fps_spin_val: spin,
            open_drawer: None,
            focus_key: "replay_toggle".to_string(),
            kbd_focus: false,
            hover_key: None,
            pressed_key: None,
            readonly,
            grabbed: false,
            mouse_grabbed: false,
            last_clip,
            recorder: replay::availability(),
            hits: Vec::new(),
            spin_up_rect: None,
            spin_down_rect: None,
            opacity_slider_rect: None,
            mic_gain_slider_rect: None,
            active_drag_slider: None,
            win_x: 0,
            win_y: 0,
            win_w: 1104,
            win_h: 312,
        }
    }

    pub fn auto_fps_cap(&self) -> i32 {
        ((self.monitor_hz.round() as i32) - 3).max(1)
    }

    pub fn mic_on(&self) -> bool {
        !self.cap.mic_muted && self.cfg.mic
    }

    pub fn has_clip(&self) -> bool {
        self.last_clip.is_some() || self.cap.last_saved.is_some()
    }

    /// Current MangoHud display mode: `"off"`, `"minimal"`, or `"full"`.
    pub fn hud_mode(&self) -> &'static str {
        settings::hud_mode_of(&self.cfg)
    }

    pub fn gpu_text(&self) -> String {
        if let Some(ref g) = self.gpu {
            g.compact_text()
        } else {
            "\u{2014}".to_string()
        }
    }

    pub fn status_text(&self) -> String {
        let mut parts = Vec::new();
        if self.cap.replay && self.cap.waiting {
            parts.push(i18n::tr("Replay armed (starts in game)").to_string());
        } else if self.cap.replay {
            let secs = if self.cap.buffer_seconds > 0 {
                self.cap.buffer_seconds
            } else {
                self.cfg.replay_seconds
            };
            if i18n::current_locale() == "en" {
                parts.push(format!("Replay: On \u{00b7} {secs}s"));
            } else {
                parts.push(format!(
                    "{}: {} \u{00b7} {secs}{}",
                    i18n::tr("Instant Replay"),
                    i18n::tr("On"),
                    i18n::tr("s")
                ));
            }
        } else if self.replay_unavailable() {
            let prefix = if i18n::current_locale() == "en" {
                "Replay"
            } else {
                i18n::tr("Instant Replay")
            };
            parts.push(format!("{prefix}: {}", self.recorder.hint()));
        } else {
            parts.push(i18n::tr("Replay: Off").to_string());
        }
        if self.cap.recording {
            let rec_lbl = if i18n::current_locale() == "en" {
                "Rec"
            } else {
                i18n::tr("Record")
            };
            parts.push(format!(
                "{rec_lbl} {}",
                format_timer_mmss(self.cap.record_seconds)
            ));
        }
        parts.push(
            i18n::tr(match self.hud_mode() {
                "minimal" => "HUD: Minimal",
                "full" => "HUD: Full",
                _ => "HUD: Off",
            })
            .to_string(),
        );
        parts.join("  \u{00b7}  ")
    }

    pub fn note_text(&self, is_visible: bool) -> String {
        let mut notes = Vec::new();
        if let Some(ref r) = self.readonly {
            notes.push(r.clone());
        }
        if let Some(ref e) = self.cap.last_error {
            if !e.is_empty() {
                notes.push(e.clone());
            }
        }
        let _ = is_visible;
        notes.join("\n")
    }

    /// The recorder is missing and no replay runs (an external daemon may have its own).
    pub fn replay_unavailable(&self) -> bool {
        !self.cap.replay && !self.recorder.is_ready()
    }

    /// Live state on the Instant Replay tile: `On · 60s`, `Off`, `Armed`, or `Not installed`.
    pub fn replay_card_text(&self) -> String {
        if self.replay_unavailable() {
            i18n::tr("Not installed").to_string()
        } else if !self.cap.replay {
            i18n::tr("Off").to_string()
        } else if self.cap.waiting {
            i18n::tr("Armed").to_string()
        } else {
            let secs = if self.cap.buffer_seconds > 0 {
                self.cap.buffer_seconds
            } else {
                self.cfg.replay_seconds
            };
            format!("{} \u{00b7} {secs}{}", i18n::tr("On"), i18n::tr("s"))
        }
    }

    pub fn is_enabled(&self, key: &str) -> bool {
        if self.readonly.is_some() && READONLY_GATED.contains(&key) {
            return false;
        }
        match key {
            "s30" => self.cap.replay && self.cap.capturing && 30 <= self.cfg.replay_seconds,
            "s60" => self.cap.replay && self.cap.capturing && 60 <= self.cfg.replay_seconds,
            "s120" => self.cap.replay && self.cap.capturing && 120 <= self.cfg.replay_seconds,
            "s300" => self.cap.replay && self.cap.capturing && 300 <= self.cfg.replay_seconds,
            "sall" => self.cap.replay && self.cap.capturing && !self.cap.busy,
            "open" => self.has_clip(),
            _ => true,
        }
    }

    fn tile1_key(&self) -> &'static str {
        if self.replay_unavailable() {
            "replay_install"
        } else {
            "replay_toggle"
        }
    }

    pub fn nav_order(&self) -> Vec<&'static str> {
        let mut order = vec![self.tile1_key()];
        if self.cap.replay {
            order.push("sall");
        }
        order.push("record_toggle");
        order.push("hud_cycle");
        order.extend_from_slice(RAIL_KEYS);
        order
    }

    pub fn select_key(&mut self, key: &str) {
        let order = self.nav_order();
        if order.contains(&key) {
            self.focus_key = key.to_string();
        } else if let Some(&first) = order.first() {
            self.focus_key = first.to_string();
        }
    }

    pub fn clear_kbd_focus(&mut self) {
        self.kbd_focus = false;
    }

    pub fn set_drawer(&mut self, next: Option<Drawer>) {
        // The minimal 3-tile dock keeps deep settings in settings_win.rs (no drawers on Alt+Shift+Z).
        self.open_drawer = next;
    }

    pub fn handle_key_name(&mut self, name: &str) -> PanelAction {
        if name == "Escape" {
            return PanelAction::ClosePanel;
        }
        let order = self.nav_order();
        if !order.contains(&self.focus_key.as_str()) {
            self.focus_key = order[0].to_string();
        }
        match name {
            "Tab" => {
                let idx = order
                    .iter()
                    .position(|&k| k == self.focus_key)
                    .unwrap_or(0);
                self.focus_key = order[(idx + 1) % order.len()].to_string();
                self.kbd_focus = true;
                PanelAction::None
            }
            "Right" => {
                let next = if RAIL_KEYS.contains(&self.focus_key.as_str()) {
                    self.tile1_key()
                } else {
                    let idx = order
                        .iter()
                        .position(|&k| k == self.focus_key)
                        .unwrap_or(0);
                    order[(idx + 1) % order.len()]
                };
                self.focus_key = next.to_string();
                self.kbd_focus = true;
                PanelAction::None
            }
            "Left" => {
                let next = if RAIL_KEYS.contains(&self.focus_key.as_str()) {
                    "hud_cycle"
                } else {
                    let idx = order
                        .iter()
                        .position(|&k| k == self.focus_key)
                        .unwrap_or(0);
                    order[(idx + order.len() - 1) % order.len()]
                };
                self.focus_key = next.to_string();
                self.kbd_focus = true;
                PanelAction::None
            }
            "Up" | "Down" => {
                let down = name == "Down";
                if let Some(ri) = RAIL_KEYS.iter().position(|&k| k == self.focus_key) {
                    let step = if down { 1 } else { RAIL_KEYS.len() - 1 };
                    self.focus_key = RAIL_KEYS[(ri + step) % RAIL_KEYS.len()].to_string();
                } else if self.cap.replay && matches!(self.focus_key.as_str(), "replay_toggle" | "sall")
                {
                    self.focus_key = if self.focus_key == "replay_toggle" {
                        "sall"
                    } else {
                        "replay_toggle"
                    }
                    .to_string();
                } else {
                    self.focus_key = if down { "mic" } else { "close" }.to_string();
                }
                self.kbd_focus = true;
                PanelAction::None
            }
            "Return" | "KP_Enter" | "space" => {
                let k = self.focus_key.clone();
                self.press(&k)
            }
            _ => PanelAction::None,
        }
    }

    pub fn press(&mut self, key: &str) -> PanelAction {
        if key == "close" {
            return PanelAction::ClosePanel;
        }
        if !self.is_enabled(key) {
            return PanelAction::None;
        }
        if self.readonly.is_some() && READONLY_GATED.contains(&key) {
            return PanelAction::None;
        }
        if let Some((_, secs)) = replay::PANEL_LENGTHS.iter().find(|(k, _)| *k == key) {
            return PanelAction::SetReplaySeconds(*secs);
        }
        match key {
            "replay_install" => PanelAction::InstallRecorder,
            "replay_settings" => PanelAction::OpenSettings(Some("capture".to_string())),
            "settings" => PanelAction::OpenSettings(None),
            "record_settings" => PanelAction::OpenSettings(Some("recording".to_string())),
            "hud_customise" => PanelAction::OpenSettings(Some("hud".to_string())),
            "hud_preview" => PanelAction::OpenHudPreview,
            "results" => PanelAction::OpenBenchmarks,
            "folder" => PanelAction::OpenFolder,
            "open" => PanelAction::OpenLastClip,
            "shot" => PanelAction::Screenshot,
            "hud_cycle" => PanelAction::CycleHud,
            "toggle_hud" => PanelAction::CycleHud,
            "hud_off" => PanelAction::SetHudMode("off".into()),
            "hud_minimal" => PanelAction::SetHudMode("minimal".into()),
            "hud_full" => PanelAction::SetHudMode("full".into()),
            "hud_backdrop_transparent" => PanelAction::SetHudBackdrop("transparent".into()),
            "hud_backdrop_card" => PanelAction::SetHudBackdrop("card".into()),
            "hud_scale_80" => PanelAction::SetHudScale(80),
            "hud_scale_100" => PanelAction::SetHudScale(100),
            "hud_scale_125" => PanelAction::SetHudScale(125),
            "p_minimal" => PanelAction::HudPreset("minimal".into()),
            "p_pro" => PanelAction::HudPreset("pro".into()),
            "p_detailed" => PanelAction::HudPreset("detailed".into()),
            "p_custom" => PanelAction::HudPreset("custom".into()),
            "fps_cap" => PanelAction::ToggleFpsCap,
            "fps_cap_0" => PanelAction::ApplyFpsCap(0),
            "fps_cap_auto" => PanelAction::ApplyFpsCap(self.auto_fps_cap()),
            "fps_cap_60" => PanelAction::ApplyFpsCap(60),
            "fps_cap_120" => PanelAction::ApplyFpsCap(120),
            "fps_cap_141" => PanelAction::ApplyFpsCap(141),
            "fps_cap_144" => PanelAction::ApplyFpsCap(144),
            "fps_cap_160" => PanelAction::ApplyFpsCap(160),
            "fps_cap_240" => PanelAction::ApplyFpsCap(240),
            "fps_cap_apply" | "fps_cap_spin" => PanelAction::ApplyFpsCap(self.fps_spin_val),
            "vsync" => PanelAction::CycleVsync,
            "vsync_game" => PanelAction::SetVsync("game".into()),
            "vsync_off" => PanelAction::SetVsync("off".into()),
            "vsync_on" => PanelAction::SetVsync("on".into()),
            "s30" => PanelAction::SaveReplay(Some(30)),
            "s60" => PanelAction::SaveReplay(Some(60)),
            "s120" => PanelAction::SaveReplay(Some(120)),
            "s300" => PanelAction::SaveReplay(Some(300)),
            "sall" => PanelAction::SaveReplay(None),
            "replay_toggle" => PanelAction::ToggleReplay,
            "record_toggle" => PanelAction::ToggleRecord,
            "mic" => PanelAction::ToggleMic,
            "hotkeys_toggle" => PanelAction::ToggleHotkeys,
            "bench" => PanelAction::ToggleBench,
            _ => PanelAction::None,
        }
    }

    pub fn hit_test(&self, px: i32, py: i32) -> Option<String> {
        for (k, r) in self.hits.iter().rev() {
            if r.contains(px, py) {
                return Some(k.clone());
            }
        }
        None
    }

    /// Compute exact panel dimensions `(width, height)` in physical pixels at `scale`.
    pub fn compute_size(&self, scale: f32, is_visible: bool) -> (u32, u32) {
        let s = |v: f32| (v * scale).round() as i32;
        let pw = s(PANEL_LOGICAL_W);
        let has_note = !self.note_text(is_visible).is_empty();
        let note_h = if has_note { s(6.0) + s(24.0) } else { 0 };
        let ph = s(PANEL_LOGICAL_H) + note_h;
        (pw as u32, ph as u32)
    }

    /// Compute panel position on active screen rectangle `(sx, sy, sw, sh)`.
    pub fn compute_position(
        &self,
        scr: (i32, i32, i32, i32),
        size: (i32, i32),
        scale: f32,
    ) -> (i32, i32) {
        let (scr_x, scr_y, scr_w, scr_h) = scr;
        let (pw, ph) = size;
        let m = (12.0 * scale).round() as i32;
        match self.cfg.panel_corner.as_str() {
            "left" => (scr_x + m, scr_y + (scr_h - ph) / 2),
            "right" => (scr_x + scr_w - pw - m, scr_y + (scr_h - ph) / 2),
            _ => (scr_x + (scr_w - pw) / 2, scr_y + m),
        }
    }

    /// Render the hyper-minimal 3-Big-Tile `Alt+Shift+Z` Esports Overlay Dock and update hit rects.
    ///
    /// When `backdrop` contains pre-blurred underlying BGRA pixels matching `(pw, ph)`, composites
    /// frosted dark-obsidian glass (`0.82` chassis / `0.80–0.86` tiles) with opaque neon rims & icons;
    /// otherwise falls back cleanly to solid obsidian `#090c12`.
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons: &mut OverlayIcons,
        pal: &Palette,
        backdrop: Option<&[u8]>,
        scale: f32,
        is_visible: bool,
    ) {
        let s = |v: f32| (v * scale).round() as i32;
        let sf = |v: f32| v * scale;
        let pw = surf.width() as i32;
        let ph = surf.height() as i32;
        let bw = s(1.0).max(1);
        let active_bw = s(2.0).max(2);
        let tok = &pal.tok;
        let raw_bg = backdrop.filter(|b| b.len() == surf.pixels().len());
        let frosted = raw_bg.is_some();

        self.hits.clear();
        self.spin_up_rect = None;
        self.spin_down_rect = None;
        self.opacity_slider_rect = None;
        self.mic_gain_slider_rect = None;

        // Frosted dark obsidian glass (`rgba(9, 12, 18, 0.82)` chassis / `rgba(14, 18, 26, 0.80+)` tiles)
        let dock_bg: Rgb = if tok.is_light { tok.canvas } else { (9, 12, 18) };
        let dock_bdr: Rgb = if tok.is_light {
            tok.border_strong
        } else {
            (36, 44, 60)
        };
        let tile_base: Rgb = if tok.is_light { tok.card } else { (14, 18, 26) };
        let tile_idle_bdr: Rgb = if tok.is_light {
            tok.border
        } else {
            (36, 44, 62)
        };
        let tile_hover_bg: Rgb = if tok.is_light { tok.hover } else { (22, 28, 40) };
        let idle_icon_col: Rgb = if tok.is_light { tok.text } else { (248, 250, 252) };

        let emerald: Rgb = (34, 197, 94);
        let crimson: Rgb = (239, 68, 68);
        let cyan: Rgb = (56, 189, 248);
        let amber: Rgb = (245, 158, 11);

        let r_win = ModernTokens::radius_px(tok.r_window, pw, ph, scale);
        if let Some(bg_px) = raw_bg {
            surf.pixels_mut().copy_from_slice(bg_px);
            let chassis_alpha = if tok.is_light { 0.84 } else { 0.82 };
            draw::fill_frosted_rounded_rect(
                surf,
                Some(bg_px),
                0,
                0,
                pw,
                ph,
                r_win,
                dock_bg,
                chassis_alpha,
            );
            let rim_col = if tok.is_light {
                tok.border_strong
            } else {
                (190, 210, 240)
            };
            draw::stroke_rounded_rect_alpha(
                surf,
                0,
                0,
                pw,
                ph,
                r_win,
                bw,
                rim_col,
                if tok.is_light { 0.55 } else { 0.20 },
            );
        } else {
            surf.clear(dock_bg);
            draw::draw_armor_card(
                surf, 0, 0, pw, ph, r_win, dock_bg, dock_bdr, bw, false, tok.is_light,
            );
        }

        let pad_x = s(8.0);
        let pad_y = s(9.0);
        let tile_w = s(154.0);
        let tile_h = s(138.0);
        let tile_gap = s(8.0);
        let rail_gap = s(12.0);
        let rail_w = s(46.0);
        let r_tile = ModernTokens::radius_px(tok.r_tile, tile_w, tile_h, scale);

        let tiles_x0 = pad_x;
        let t1_x = tiles_x0;
        let t2_x = t1_x + tile_w + tile_gap;
        let t3_x = t2_x + tile_w + tile_gap;
        let sep_x = t3_x + tile_w + s(6.0);
        let rail_x = t3_x + tile_w + rail_gap;

        // -----------------------------------------------------------------
        // Tile 1: Instant Replay (emerald active rim + Save micro-button)
        // -----------------------------------------------------------------
        {
            let unavail = self.replay_unavailable();
            let key = if unavail {
                "replay_install"
            } else {
                "replay_toggle"
            };
            let en = self.is_enabled(key);
            let hov = self.hover_key.as_deref() == Some(key) && en;
            let prs = self.pressed_key.as_deref() == Some(key) && en;
            let sel = self.kbd_focus && self.focus_key == key;
            let active = self.cap.replay;
            let accent = if self.cap.waiting { amber } else { emerald };

            let base_bg = tile_fill(tile_base, tile_hover_bg, accent, active, hov, tok.is_light);
            let bg = if prs { mix_rgb(base_bg, accent, 0.24) } else { base_bg };
            let tile_alpha = if !frosted {
                1.0
            } else if tok.is_light {
                0.84
            } else if active || hov || prs {
                0.86
            } else {
                0.80
            };
            let eff_bg = draw::region_bright_bg(
                raw_bg,
                surf.width(),
                surf.height(),
                t1_x,
                pad_y,
                tile_w,
                tile_h,
                bg,
                tile_alpha,
            );
            draw_hero_tile_shell(
                surf,
                raw_bg,
                HitRect {
                    x: t1_x,
                    y: pad_y,
                    w: tile_w,
                    h: tile_h,
                },
                r_tile,
                bg,
                tile_alpha,
                tile_idle_bdr,
                tok.accent,
                accent,
                active,
                hov,
                sel,
                bw,
                active_bw,
                scale,
            );

            let title_col = if !en {
                pal.text_disabled
            } else if tok.is_light {
                tok.text
            } else {
                (255, 255, 255)
            };
            let instant_title = i18n::tr("Instant Replay");
            draw_tile_title(
                surf,
                text,
                HitRect {
                    x: t1_x,
                    y: pad_y,
                    w: tile_w,
                    h: tile_h,
                },
                instant_title,
                title_col,
                scale,
            );

            let icon_col = if !en {
                pal.text_disabled
            } else if active {
                accent
            } else {
                idle_icon_col
            };
            let sub_text = self.replay_card_text();
            let sub_col = if !en {
                pal.text_disabled
            } else if active {
                theme::ensure_aa_fg(accent, eff_bg)
            } else if unavail {
                theme::ensure_aa_fg(amber, eff_bg)
            } else {
                theme::ensure_aa_fg(mix_rgb(tok.muted, (236, 240, 248), 0.65), eff_bg)
            };

            if active {
                // Compact layout with status + sleek 1-click Save (Alt+F10) pill
                let ic_sz = s(40.0);
                if let Some(ic) = icons.get("hero_replay", ic_sz as u32, icon_col) {
                    surf.blit_icon(
                        t1_x + (tile_w - ic.w as i32) / 2,
                        pad_y + s(29.0) + (ic_sz - ic.h as i32) / 2,
                        ic,
                    );
                }
                draw::draw_text_centered_fit(
                    surf,
                    text,
                    t1_x + s(6.0),
                    pad_y + s(73.0),
                    tile_w - s(12.0),
                    s(18.0),
                    &sub_text,
                    9.5,
                    7.5,
                    scale,
                    FontRole::UiBold,
                    sub_col,
                );
            } else {
                let ic_sz = s(46.0);
                if let Some(ic) = icons.get("hero_replay", ic_sz as u32, icon_col) {
                    surf.blit_icon(
                        t1_x + (tile_w - ic.w as i32) / 2,
                        pad_y + s(37.0) + (ic_sz - ic.h as i32) / 2,
                        ic,
                    );
                }
                draw::draw_text_centered_fit(
                    surf,
                    text,
                    t1_x + s(6.0),
                    pad_y + s(103.0),
                    tile_w - s(12.0),
                    s(22.0),
                    &sub_text,
                    10.0,
                    7.5,
                    scale,
                    FontRole::UiBold,
                    sub_col,
                );
            }

            // Register main tile hit BEFORE optional Save micro-button so Save wins inside its rect.
            self.hits.push((
                key.to_string(),
                HitRect {
                    x: t1_x,
                    y: pad_y,
                    w: tile_w,
                    h: tile_h,
                },
            ));

            if active {
                let save_hk = self.cfg.key_for("save_replay");
                let save_lbl = if save_hk.is_empty() {
                    i18n::tr("Save Clip").to_string()
                } else {
                    format!("{} ({save_hk})", i18n::tr("Save"))
                };
                let measured_btn = text.measure_width(&save_lbl, 8.5, scale, FontRole::UiBold) + s(16.0);
                let btn_w = measured_btn.clamp(s(128.0), (tile_w - s(12.0)).max(s(128.0)));
                let btn_h = s(24.0);
                let btn_x = t1_x + (tile_w - btn_w) / 2;
                let btn_y = pad_y + tile_h - s(12.0) - btn_h;
                let s_en = self.is_enabled("sall");
                let s_hov = self.hover_key.as_deref() == Some("sall") && s_en;
                let s_prs = self.pressed_key.as_deref() == Some("sall") && s_en;
                let s_sel = self.kbd_focus && self.focus_key == "sall";

                let s_fill_alpha = if !frosted {
                    1.0
                } else if s_prs {
                    0.92
                } else if s_hov {
                    0.86
                } else {
                    0.80
                };
                let s_bg = if s_prs {
                    mix_rgb(bg, accent, 0.48)
                } else if s_hov {
                    mix_rgb(bg, accent, 0.34)
                } else {
                    mix_rgb(bg, accent, 0.22)
                };
                let s_bdr = if s_sel || s_prs {
                    tok.text
                } else if s_hov {
                    accent
                } else {
                    mix_rgb(bg, accent, 0.72)
                };
                let s_eff = mix_rgb(eff_bg, accent, 0.25);
                let s_fg = if s_en {
                    if tok.is_light {
                        theme::ensure_aa_fg(tok.text, s_eff)
                    } else {
                        (236, 253, 245)
                    }
                } else {
                    pal.text_disabled
                };
                fill_rounded_rect_alpha(
                    surf,
                    btn_x,
                    btn_y,
                    btn_w,
                    btn_h,
                    btn_h / 2,
                    s_bg,
                    s_fill_alpha,
                );
                stroke_rounded_rect(
                    surf,
                    btn_x,
                    btn_y,
                    btn_w,
                    btn_h,
                    btn_h / 2,
                    if s_sel { active_bw } else { bw },
                    s_bdr,
                );
                draw::draw_text_centered_fit(
                    surf,
                    text,
                    btn_x + s(4.0),
                    btn_y,
                    btn_w - s(8.0),
                    btn_h,
                    &save_lbl,
                    8.5,
                    7.0,
                    scale,
                    FontRole::UiBold,
                    s_fg,
                );
                self.hits.push((
                    "sall".to_string(),
                    HitRect {
                        x: btn_x,
                        y: btn_y,
                        w: btn_w,
                        h: btn_h,
                    },
                ));
            }
        }

        // -----------------------------------------------------------------
        // Tile 2: Record (crimson active rim + pulsing dot & live timer)
        // -----------------------------------------------------------------
        {
            let key = "record_toggle";
            let en = self.is_enabled(key);
            let hov = self.hover_key.as_deref() == Some(key) && en;
            let prs = self.pressed_key.as_deref() == Some(key) && en;
            let sel = self.kbd_focus && self.focus_key == key;
            let active = self.cap.recording;

            let base_bg = tile_fill(tile_base, tile_hover_bg, crimson, active, hov, tok.is_light);
            let bg = if prs { mix_rgb(base_bg, crimson, 0.24) } else { base_bg };
            let tile_alpha = if !frosted {
                1.0
            } else if tok.is_light {
                0.84
            } else if active || hov || prs {
                0.86
            } else {
                0.80
            };
            let eff_bg = draw::region_bright_bg(
                raw_bg,
                surf.width(),
                surf.height(),
                t2_x,
                pad_y,
                tile_w,
                tile_h,
                bg,
                tile_alpha,
            );
            draw_hero_tile_shell(
                surf,
                raw_bg,
                HitRect {
                    x: t2_x,
                    y: pad_y,
                    w: tile_w,
                    h: tile_h,
                },
                r_tile,
                bg,
                tile_alpha,
                tile_idle_bdr,
                tok.accent,
                crimson,
                active,
                hov,
                sel,
                bw,
                active_bw,
                scale,
            );

            let title_col = if !en {
                pal.text_disabled
            } else if tok.is_light {
                tok.text
            } else {
                (255, 255, 255)
            };
            let rec_title = i18n::tr("Record");
            draw_tile_title(
                surf,
                text,
                HitRect {
                    x: t2_x,
                    y: pad_y,
                    w: tile_w,
                    h: tile_h,
                },
                rec_title,
                title_col,
                scale,
            );

            let icon_col = if !en {
                pal.text_disabled
            } else if active {
                crimson
            } else {
                idle_icon_col
            };
            let ic_sz = s(46.0);
            if let Some(ic) = icons.get("hero_record", ic_sz as u32, icon_col) {
                surf.blit_icon(
                    t2_x + (tile_w - ic.w as i32) / 2,
                    pad_y + s(37.0) + (ic_sz - ic.h as i32) / 2,
                    ic,
                );
            }

            if active {
                let timer_str = format_timer_mmss(self.cap.record_seconds);
                let pulse_hi = self.cap.record_seconds % 2 == 0;
                let dot_r = sf(if pulse_hi { 3.8 } else { 3.0 }).max(2.5);
                let dot_col = if pulse_hi {
                    crimson
                } else {
                    mix_rgb(crimson, (255, 255, 255), 0.35)
                };
                let fg = theme::ensure_aa_fg(crimson, eff_bg);
                let tw = text.measure_width(&timer_str, 10.5, scale, FontRole::UiBold);
                let dot_d = (dot_r * 2.0).round() as i32;
                let gap_d = s(6.0);
                let grp_w = dot_d + gap_d + tw;
                let gx = t2_x + (tile_w - grp_w) / 2;
                let st_y = pad_y + s(103.0);
                let st_h = s(22.0);
                if pulse_hi {
                    draw::fill_circle(
                        surf,
                        gx as f32 + dot_r,
                        st_y as f32 + st_h as f32 * 0.5,
                        dot_r + sf(1.8),
                        mix_rgb(eff_bg, crimson, 0.45),
                    );
                }
                draw::fill_circle(
                    surf,
                    gx as f32 + dot_r,
                    st_y as f32 + st_h as f32 * 0.5,
                    dot_r,
                    dot_col,
                );
                let (ta, td, _) = text.line_metrics(10.5, scale, FontRole::UiBold);
                surf.draw_text(
                    text,
                    gx + dot_d + gap_d,
                    st_y + (st_h - (ta + td)) / 2 + ta,
                    t2_x + tile_w - s(6.0),
                    &timer_str,
                    10.5,
                    scale,
                    FontRole::UiBold,
                    fg,
                );
            } else {
                let fg = if en {
                    theme::ensure_aa_fg(mix_rgb(tok.muted, (236, 240, 248), 0.65), eff_bg)
                } else {
                    pal.text_disabled
                };
                let not_rec_lbl = i18n::tr("Not recording");
                draw::draw_text_centered_fit(
                    surf,
                    text,
                    t2_x + s(6.0),
                    pad_y + s(103.0),
                    tile_w - s(12.0),
                    s(22.0),
                    not_rec_lbl,
                    10.0,
                    7.5,
                    scale,
                    FontRole::UiBold,
                    fg,
                );
            }

            self.hits.push((
                key.to_string(),
                HitRect {
                    x: t2_x,
                    y: pad_y,
                    w: tile_w,
                    h: tile_h,
                },
            ));
        }

        // -----------------------------------------------------------------
        // Tile 3: Perf HUD (electric cyan active rim, Off / Minimal / Full)
        // -----------------------------------------------------------------
        {
            let key = "hud_cycle";
            let en = self.is_enabled(key);
            let hov = self.hover_key.as_deref() == Some(key) && en;
            let prs = self.pressed_key.as_deref() == Some(key) && en;
            let sel = self.kbd_focus && self.focus_key == key;
            let mode = self.hud_mode();
            let active = mode != "off";

            let base_bg = tile_fill(tile_base, tile_hover_bg, cyan, active, hov, tok.is_light);
            let bg = if prs { mix_rgb(base_bg, cyan, 0.24) } else { base_bg };
            let tile_alpha = if !frosted {
                1.0
            } else if tok.is_light {
                0.84
            } else if active || hov || prs {
                0.86
            } else {
                0.80
            };
            let eff_bg = draw::region_bright_bg(
                raw_bg,
                surf.width(),
                surf.height(),
                t3_x,
                pad_y,
                tile_w,
                tile_h,
                bg,
                tile_alpha,
            );
            draw_hero_tile_shell(
                surf,
                raw_bg,
                HitRect {
                    x: t3_x,
                    y: pad_y,
                    w: tile_w,
                    h: tile_h,
                },
                r_tile,
                bg,
                tile_alpha,
                tile_idle_bdr,
                tok.accent,
                cyan,
                active,
                hov,
                sel,
                bw,
                active_bw,
                scale,
            );

            let title_col = if !en {
                pal.text_disabled
            } else if tok.is_light {
                tok.text
            } else {
                (255, 255, 255)
            };
            let hud_title = i18n::tr("Perf HUD");
            draw_tile_title(
                surf,
                text,
                HitRect {
                    x: t3_x,
                    y: pad_y,
                    w: tile_w,
                    h: tile_h,
                },
                hud_title,
                title_col,
                scale,
            );

            let icon_col = if !en {
                pal.text_disabled
            } else if active {
                cyan
            } else {
                idle_icon_col
            };
            let ic_sz = s(46.0);
            if let Some(ic) = icons.get("hero_hud", ic_sz as u32, icon_col) {
                surf.blit_icon(
                    t3_x + (tile_w - ic.w as i32) / 2,
                    pad_y + s(37.0) + (ic_sz - ic.h as i32) / 2,
                    ic,
                );
            }

            let status_lbl = i18n::tr(match mode {
                "minimal" => "Minimal",
                "full" => "Full",
                _ => "Off",
            });
            let sub_col = if !en {
                pal.text_disabled
            } else if active {
                theme::ensure_aa_fg(cyan, eff_bg)
            } else {
                theme::ensure_aa_fg(mix_rgb(tok.muted, (236, 240, 248), 0.65), eff_bg)
            };
            draw::draw_text_centered_fit(
                surf,
                text,
                t3_x + s(6.0),
                pad_y + s(103.0),
                tile_w - s(12.0),
                s(22.0),
                status_lbl,
                10.0,
                7.5,
                scale,
                FontRole::UiBold,
                sub_col,
            );

            self.hits.push((
                key.to_string(),
                HitRect {
                    x: t3_x,
                    y: pad_y,
                    w: tile_w,
                    h: tile_h,
                },
            ));
        }

        // Subtle vertical divider between Hero Tiles and Utility Rail
        if frosted {
            fill_rounded_rect_alpha(
                surf,
                sep_x,
                pad_y + s(10.0),
                bw,
                tile_h - s(20.0),
                0,
                if tok.is_light { tok.border } else { (185, 205, 235) },
                if tok.is_light { 0.45 } else { 0.18 },
            );
        } else {
            surf.fill_rect(
                sep_x,
                pad_y + s(10.0),
                bw,
                tile_h - s(20.0),
                tile_idle_bdr,
            );
        }

        // -----------------------------------------------------------------
        // Compact Vertical Utility Rail (5 stacked icon buttons + tooltips)
        // -----------------------------------------------------------------
        let btn_h = s(24.0);
        let btn_gap = s(4.5);
        let r_rail = ModernTokens::radius_px(7, rail_w, btn_h, scale);
        let mic_live = self.mic_on();

        let rail_specs: [(&str, &str, Rgb, bool); 5] = [
            ("shot", "shot", idle_icon_col, false),
            (
                "mic",
                if mic_live { "mic" } else { "mic_off" },
                if mic_live { emerald } else { idle_icon_col },
                mic_live,
            ),
            ("folder", "folder", idle_icon_col, false),
            ("settings", "settings", idle_icon_col, false),
            ("close", "close", idle_icon_col, false),
        ];

        let mut hovered_rail: Option<(&'static str, HitRect)> = None;
        for (idx, &(key, icon_name, icon_tint, tint_active)) in rail_specs.iter().enumerate() {
            let by = pad_y + (idx as i32) * (btn_h + btn_gap);
            let rect = HitRect {
                x: rail_x,
                y: by,
                w: rail_w,
                h: btn_h,
            };
            let en = self.is_enabled(key);
            let hov = self.hover_key.as_deref() == Some(key) && en;
            let prs = self.pressed_key.as_deref() == Some(key) && en;
            let sel = self.kbd_focus && self.focus_key == key;

            let (bg, bdr, ic_col, cur_bw) = if key == "close" && (hov || prs) {
                let (cbg, cfg) = theme::solid_pill_pair(if prs {
                    mix_rgb(crimson, (0, 0, 0), 0.18)
                } else {
                    crimson
                });
                (cbg, cbg, cfg, if prs { active_bw } else { bw })
            } else if tint_active && en {
                let tbg = mix_rgb(
                    tile_base,
                    icon_tint,
                    if prs { 0.34 } else if hov { 0.24 } else { 0.14 },
                );
                let tbdr = if sel || prs {
                    tok.accent
                } else if hov {
                    icon_tint
                } else {
                    mix_rgb(tile_idle_bdr, icon_tint, 0.50)
                };
                (
                    tbg,
                    tbdr,
                    theme::ensure_aa_fg(icon_tint, tbg),
                    if sel || prs { active_bw } else { bw },
                )
            } else {
                let b_bg = if prs {
                    mix_rgb(tile_base, tok.accent, 0.26)
                } else if hov {
                    tile_hover_bg
                } else {
                    tile_base
                };
                let b_bdr = if sel || hov || prs {
                    tok.accent
                } else {
                    tile_idle_bdr
                };
                let b_ic = if !en {
                    pal.text_disabled
                } else if hov || prs {
                    tok.text
                } else {
                    icon_tint
                };
                (b_bg, b_bdr, b_ic, if sel || prs { active_bw } else { bw })
            };

            let r_alpha = if !frosted {
                1.0
            } else if key == "close" && (hov || prs) {
                0.94
            } else if prs {
                0.90
            } else if tint_active && en {
                0.84
            } else if hov {
                0.86
            } else {
                0.80
            };
            draw::fill_frosted_rounded_rect(
                surf,
                raw_bg,
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                r_rail,
                bg,
                r_alpha,
            );
            if frosted && !sel && !hov && !prs && !tint_active {
                draw::stroke_rounded_rect_alpha(
                    surf,
                    rect.x,
                    rect.y,
                    rect.w,
                    rect.h,
                    r_rail,
                    cur_bw,
                    if tok.is_light { tok.border } else { (175, 195, 228) },
                    if tok.is_light { 0.45 } else { 0.16 },
                );
            } else {
                stroke_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, r_rail, cur_bw, bdr);
            }

            if let Some(ic) = icons.get(icon_name, s(14.0) as u32, ic_col) {
                surf.blit_icon(
                    rect.x + (rect.w - ic.w as i32) / 2,
                    rect.y + (rect.h - ic.h as i32) / 2,
                    ic,
                );
            }

            if hov {
                hovered_rail = Some((
                    match key {
                        "shot" => "shot",
                        "mic" => "mic",
                        "folder" => "folder",
                        "settings" => "settings",
                        _ => "close",
                    },
                    rect,
                ));
            }

            self.hits.push((key.to_string(), rect));
        }

        // Hover tooltip pill floated cleanly beside the hovered rail button
        if let Some((rkey, rrect)) = hovered_rail {
            let tip = match rkey {
                "shot" => {
                    let hk = self.cfg.key_for("screenshot");
                    let lbl = i18n::tr("Screenshot");
                    if hk.is_empty() {
                        lbl.to_string()
                    } else {
                        format!("{lbl} ({hk})")
                    }
                }
                "mic" => {
                    let hk = self.cfg.key_for("mic");
                    let state_lbl = i18n::tr(if mic_live { "Mic: Live" } else { "Mic: Muted" });
                    if hk.is_empty() {
                        state_lbl.to_string()
                    } else {
                        format!("{state_lbl} ({hk})")
                    }
                }
                "folder" => i18n::tr("Clips Folder").to_string(),
                "settings" => i18n::tr("Settings").to_string(),
                _ => i18n::tr("Close (Esc)").to_string(),
            };
            let tip_h = s(24.0);
            let tip_tw = text.measure_width(&tip, 9.0, scale, FontRole::UiBold);
            let max_tip_w = (rrect.x - pad_x - s(8.0)).max(s(80.0));
            let tip_w = (tip_tw + s(16.0)).min(max_tip_w);
            let tip_x = (rrect.x - s(8.0) - tip_w).max(pad_x);
            let tip_y = rrect.y + (rrect.h - tip_h) / 2;
            let tip_bg = if tok.is_light { tok.sidebar } else { (19, 25, 36) };
            let tip_bdr = if rkey == "close" { crimson } else { tok.border_strong };
            let r_tip = ModernTokens::radius_px(6, tip_w, tip_h, scale);
            fill_rounded_rect(surf, tip_x, tip_y, tip_w, tip_h, r_tip, tip_bg);
            stroke_rounded_rect(surf, tip_x, tip_y, tip_w, tip_h, r_tip, bw, tip_bdr);
            draw::draw_text_centered_fit(
                surf,
                text,
                tip_x + s(4.0),
                tip_y,
                tip_w - s(8.0),
                tip_h,
                &tip,
                9.0,
                7.5,
                scale,
                FontRole::UiBold,
                tok.text,
            );
        }

        // Optional error / read-only notice ONLY when non-empty
        let note = self.note_text(is_visible);
        if !note.is_empty() {
            let ny = pad_y + tile_h + s(6.0);
            let nh = s(24.0);
            let nw = pw - pad_x * 2;
            let r_n = ModernTokens::radius_px(8, nw, nh, scale);
            let n_bg = mix_rgb(tile_base, tok.danger, if tok.is_light { 0.08 } else { 0.14 });
            let n_fg = theme::ensure_aa_fg(tok.danger, n_bg);
            draw::fill_frosted_rounded_rect(
                surf,
                raw_bg,
                pad_x,
                ny,
                nw,
                nh,
                r_n,
                n_bg,
                if frosted { 0.78 } else { 1.0 },
            );
            stroke_rounded_rect(surf, pad_x, ny, nw, nh, r_n, bw, tok.danger);
            let first_line = note.lines().next().unwrap_or("");
            let (na, nd, _) = text.line_metrics(9.0, scale, FontRole::UiBold);
            let dot_r = sf(2.8).max(2.0);
            draw::fill_circle(
                surf,
                (pad_x + s(9.0)) as f32 + dot_r,
                ny as f32 + nh as f32 * 0.5,
                dot_r,
                n_fg,
            );
            draw::draw_text_fit(
                surf,
                text,
                pad_x + s(20.0),
                ny + (nh - (na + nd)) / 2 + na,
                pad_x + nw - s(8.0),
                first_line,
                9.0,
                scale,
                FontRole::UiBold,
                n_fg,
            );
        }
    }

    /// Export `STATE` JSON matching the NFUA Overlay IPC contract.
    pub fn state_json(
        &self,
        is_visible: bool,
        splash_json: Value,
        dot_json: Value,
        hud_open: bool,
    ) -> Value {
        let mut tile_geo: HashMap<String, Vec<i32>> = HashMap::new();
        for (k, r) in &self.hits {
            tile_geo.insert(
                k.clone(),
                vec![self.win_x + r.x, self.win_y + r.y, r.w, r.h],
            );
        }
        let hover: Vec<String> = self.hover_key.iter().cloned().collect();
        json!({
            "open": is_visible,
            "grabbed": self.grabbed,
            "mouse_grabbed": self.mouse_grabbed,
            "focus": self.focus_key,
            "drawer": self.open_drawer.map(Drawer::as_str),
            "fps_limit": self.bench_cfg.fps_limit,
            "fps_spin": self.fps_spin_val,
            "vsync": self.bench_cfg.vsync,
            "hud_mode": self.hud_mode(),
            "hud_preset": self.cfg.hud_preset,
            "hud_start": self.cfg.hud_start,
            "hud_backdrop": self.cfg.hud_backdrop,
            "hotkeys_enabled": self.cfg.hotkeys_enabled,
            "hud_open": hud_open,
            "replay": self.cap.replay,
            "recording": self.cap.recording,
            "record_seconds": self.cap.record_seconds,
            "mic_muted": self.cap.mic_muted,
            "tile_geometry": tile_geo,
            "hover": hover,
            "geometry": [self.win_x, self.win_y, self.win_w, self.win_h],
            "status": self.status_text(),
            "stats": self.gpu_text(),
            "note": self.note_text(is_visible),
            "splash": splash_json,
            "dot": dot_json,
        })
    }
}

fn format_timer_mmss(sec: i64) -> String {
    let sec = sec.max(0);
    if sec < 3600 {
        format!("{:02}:{:02}", sec / 60, sec % 60)
    } else {
        format!("{}:{:02}:{:02}", sec / 3600, (sec / 60) % 60, sec % 60)
    }
}

fn tile_fill(
    base: Rgb,
    hover: Rgb,
    accent: Rgb,
    active: bool,
    hovered: bool,
    is_light: bool,
) -> Rgb {
    if active {
        let t = if hovered {
            if is_light { 0.14 } else { 0.15 }
        } else {
            0.08
        };
        mix_rgb(base, accent, t)
    } else if hovered {
        hover
    } else {
        base
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_hero_tile_shell(
    surf: &mut ShmSurface,
    raw_bg: Option<&[u8]>,
    tile: HitRect,
    r: i32,
    bg: Rgb,
    alpha: f32,
    idle_bdr: Rgb,
    focus_accent: Rgb,
    active_accent: Rgb,
    active: bool,
    hovered: bool,
    selected: bool,
    bw: i32,
    active_bw: i32,
    scale: f32,
) {
    let halo_pad = (2.0 * scale).round() as i32;
    if active {
        draw::stroke_rounded_rect_alpha(
            surf,
            tile.x - halo_pad,
            tile.y - halo_pad,
            tile.w + halo_pad * 2,
            tile.h + halo_pad * 2,
            r + halo_pad,
            halo_pad.max(1),
            active_accent,
            if raw_bg.is_some() { 0.34 } else { 0.28 },
        );
    }

    draw::fill_frosted_rounded_rect(surf, raw_bg, tile.x, tile.y, tile.w, tile.h, r, bg, alpha);

    if active {
        let b = if selected {
            mix_rgb(active_accent, (255, 255, 255), 0.35)
        } else {
            active_accent
        };
        stroke_rounded_rect(surf, tile.x, tile.y, tile.w, tile.h, r, active_bw, b);
    } else if selected {
        stroke_rounded_rect(surf, tile.x, tile.y, tile.w, tile.h, r, active_bw, focus_accent);
    } else if hovered {
        let b = mix_rgb(idle_bdr, focus_accent, 0.72);
        stroke_rounded_rect(surf, tile.x, tile.y, tile.w, tile.h, r, bw, b);
    } else if raw_bg.is_some() {
        draw::stroke_rounded_rect_alpha(
            surf,
            tile.x,
            tile.y,
            tile.w,
            tile.h,
            r,
            bw,
            (175, 195, 228),
            0.18,
        );
    } else {
        stroke_rounded_rect(surf, tile.x, tile.y, tile.w, tile.h, r, bw, idle_bdr);
    }
}

fn draw_tile_title(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    tile: HitRect,
    title: &str,
    col: Rgb,
    scale: f32,
) {
    let s = |v: f32| (v * scale).round() as i32;
    draw::draw_text_centered_fit(
        surf,
        text,
        tile.x + s(6.0),
        tile.y + s(10.0),
        tile.w - s(12.0),
        s(18.0),
        title,
        11.0,
        8.0,
        scale,
        FontRole::UiBold,
        col,
    );
}
