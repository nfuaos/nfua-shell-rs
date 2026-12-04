//! Flagship **C6 — Titanium Neon** (Code C Shapes) `Alt+Z` NFUA Overlay Command Center:
//! layout, rendering, hit-testing, inline command drawers, visual pill sliders,
//! keyboard navigation, and `STATE` JSON export.

use std::collections::HashMap;
use std::path::Path;

use nfua_common_rs::modern_ui::{
    draw_card, draw_toggle_switch, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use serde_json::{json, Value};

use crate::draw;
use crate::gpu::GpuStats;
use crate::icons::OverlayIcons;
use crate::replay::{self, Availability};
use crate::settings::{self, BenchSettings, OverlaySettings};
use crate::theme::{Palette, Rgb};

pub const PANEL_LOGICAL_W: f32 = 840.0;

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
            Self::Replay => "replay",
            Self::Record => "record",
            Self::FpsCap => "fps_cap_menu",
            Self::Hud => "hud",
            Self::Clips => "clips",
        }
    }

    pub fn from_opener(key: &str) -> Option<Self> {
        match key {
            "replay" => Some(Self::Replay),
            "record" => Some(Self::Record),
            "fps_cap_menu" => Some(Self::FpsCap),
            "hud" => Some(Self::Hud),
            "clips" => Some(Self::Clips),
            _ => None,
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
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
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

/// High-level action returned when a button/key/slider is activated in the panel.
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
    Screenshot,
    OpenSettings(Option<String>),
    OpenBenchmarks,
    OpenHudPreview,
    OpenLastClip,
    OpenFolder,
    ToggleHud,
    ToggleBench,
    HudPreset(String),
    ApplyFpsCap(i32),
    ToggleFpsCap,
    CycleVsync,
    SetHudOpacity(i64),
    SetHudScale(i64),
    SetMicGain(i64),
}

pub const READONLY_GATED: &[&str] = &[
    "replay_toggle",
    "replay_install",
    "len30",
    "len60",
    "len120",
    "s30",
    "s60",
    "s120",
    "s300",
    "sall",
    "record_toggle",
    "fps_cap",
    "fps_cap_0",
    "fps_cap_auto",
    "fps_cap_60",
    "fps_cap_120",
    "fps_cap_141",
    "fps_cap_spin",
    "fps_cap_apply",
    "vsync",
    "p_minimal",
    "p_pro",
    "p_detailed",
    "p_custom",
    "toggle_hud",
    "bench",
    "mic",
    "shot",
    "hud_opacity_slider",
    "hud_scale_80",
    "hud_scale_100",
    "hud_scale_125",
    "mic_gain_slider",
];

pub const LEAVES: &[&str] = &[
    "replay_install",
    "s30",
    "s60",
    "s120",
    "s300",
    "sall",
    "record_toggle",
    "record_settings",
    "results",
    "hud_customise",
    "hud_preview",
    "open",
    "folder",
    "shot",
    "settings",
];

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
    pub hover_key: Option<String>,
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
        let mut cap = CaptureState::default();
        cap.mic_muted = settings::mic_muted();
        let last_clip = settings::last_clip_on_disk();
        let hud_visible = cfg.hud_start == "shown";
        Self {
            cfg,
            cap,
            bench_cfg,
            bench_running: false,
            hud_visible,
            gpu: None,
            monitor_hz,
            fps_spin_val: spin,
            open_drawer: None,
            focus_key: "replay".to_string(),
            hover_key: None,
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
            win_w: 1680,
            win_h: 408,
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

    pub fn badge_state_and_text(&self) -> (&'static str, String) {
        if self.cap.recording {
            ("rec", format!("REC {}", settings::format_mmss(self.cap.record_seconds)))
        } else if self.cap.replay && self.cap.waiting {
            ("armed", "ARMED".to_string())
        } else if self.cap.replay {
            ("on", "REPLAY".to_string())
        } else {
            ("off", "STANDBY".to_string())
        }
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
            parts.push("Replay armed (starts in game)".to_string());
        } else if self.cap.replay {
            let what = if self.cap.backend == "gsr" {
                "front window"
            } else {
                "screen"
            };
            if self.cap.ring_seconds < 1 {
                parts.push(format!("Replay ({what}): starting\u{2026}"));
            } else if self.cap.ring_bytes == 0 {
                parts.push(format!(
                    "Replay ({what}): {}",
                    settings::format_mmss(self.cap.ring_seconds)
                ));
            } else {
                parts.push(format!(
                    "Replay ({what}): {} ({})",
                    settings::format_mmss(self.cap.ring_seconds),
                    settings::format_bytes(self.cap.ring_bytes)
                ));
            }
        } else {
            parts.push(if self.replay_unavailable() {
                format!("Replay: {}", self.recorder.hint())
            } else {
                "Replay off".to_string()
            });
        }
        if self.cap.recording {
            parts.push(format!("Rec {}", settings::format_mmss(self.cap.record_seconds)));
        }
        if self.cap.mic_open {
            parts.push("mic active".to_string());
        }
        if self.cap.busy {
            parts.push("Saving\u{2026}".to_string());
        } else if let Some(ref saved) = self.cap.last_saved {
            if let Some(name) = Path::new(saved).file_name().and_then(|s| s.to_str()) {
                parts.push(format!("Clip: {name}"));
            }
        }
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

    /// Live state on the Instant Replay card: `ON · 60s`, `OFF`, `Armed` or `Not installed`.
    pub fn replay_card_text(&self) -> String {
        if self.replay_unavailable() {
            "Not installed".to_string()
        } else if !self.cap.replay {
            "OFF".to_string()
        } else if self.cap.waiting {
            "Armed".to_string()
        } else {
            let secs = if self.cap.buffer_seconds > 0 {
                self.cap.buffer_seconds
            } else {
                self.cfg.replay_seconds
            };
            format!("ON \u{b7} {secs}s")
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
            "sall" => self.cap.replay && self.cap.capturing,
            "open" => self.has_clip(),
            _ => true,
        }
    }

    pub fn nav_rows(&self) -> Vec<Vec<&'static str>> {
        let mut rows = vec![
            vec![
                "replay",
                "record",
                "fps_cap",
                "fps_cap_menu",
                "vsync",
                "hud",
                "clips",
            ],
            vec!["mic", "shot", "settings"],
        ];
        if let Some(d) = self.open_drawer {
            match d {
                Drawer::Replay if self.replay_unavailable() => rows.push(vec!["replay_install"]),
                Drawer::Replay => {
                    rows.push(vec!["replay_toggle", "len30", "len60", "len120", "sall"]);
                    rows.push(vec!["s30", "s60", "s120", "s300"]);
                }
                Drawer::Record => rows.push(vec!["record_toggle", "record_settings"]),
                Drawer::FpsCap => rows.push(vec![
                    "fps_cap_0",
                    "fps_cap_auto",
                    "fps_cap_60",
                    "fps_cap_120",
                    "fps_cap_141",
                    "fps_cap_spin",
                    "fps_cap_apply",
                ]),
                Drawer::Hud => {
                    rows.push(vec![
                        "p_minimal",
                        "p_pro",
                        "p_detailed",
                        "p_custom",
                        "toggle_hud",
                    ]);
                    rows.push(vec![
                        "bench",
                        "results",
                        "hud_customise",
                        "hud_preview",
                        "hud_scale_80",
                        "hud_scale_100",
                        "hud_scale_125",
                    ]);
                }
                Drawer::Clips => rows.push(vec!["open", "folder"]),
            }
        }
        rows
    }

    pub fn nav_order(&self) -> Vec<&'static str> {
        self.nav_rows().into_iter().flatten().collect()
    }

    pub fn select_key(&mut self, key: &str) {
        let order = self.nav_order();
        if order.contains(&key) {
            self.focus_key = key.to_string();
        } else if let Some(&first) = order.first() {
            self.focus_key = first.to_string();
        }
    }

    pub fn set_drawer(&mut self, next: Option<Drawer>) {
        if self.open_drawer == next {
            return;
        }
        let prev = self.open_drawer;
        self.open_drawer = next;
        self.active_drag_slider = None;
        if next == Some(Drawer::FpsCap) {
            self.fps_spin_val = if self.bench_cfg.fps_limit > 0 {
                self.bench_cfg.fps_limit
            } else {
                self.auto_fps_cap()
            };
        }
        let order = self.nav_order();
        if !order.contains(&self.focus_key.as_str()) {
            if let Some(p) = prev {
                self.focus_key = p.opener_key().to_string();
            } else {
                self.focus_key = "replay".to_string();
            }
        }
    }

    pub fn toggle_drawer(&mut self, d: Drawer) {
        if self.open_drawer == Some(d) {
            self.set_drawer(None);
        } else {
            self.set_drawer(Some(d));
        }
    }

    pub fn handle_key_name(&mut self, name: &str) -> PanelAction {
        if name == "Escape" {
            if self.open_drawer.is_some() {
                self.set_drawer(None);
                return PanelAction::None;
            }
            return PanelAction::ClosePanel;
        }
        // Digit / +/- / Backspace when fps_cap_spin is focused
        if self.focus_key == "fps_cap_spin" && self.readonly.is_none() {
            if name.len() == 1 {
                if let Some(ch) = name.chars().next() {
                    if let Some(d) = ch.to_digit(10) {
                        let nxt = if self.fps_spin_val == 0 {
                            d as i32
                        } else {
                            self.fps_spin_val.saturating_mul(10).saturating_add(d as i32)
                        };
                        self.fps_spin_val = nxt.clamp(0, 1000);
                        return PanelAction::None;
                    }
                }
            }
            match name {
                "BackSpace" => {
                    self.fps_spin_val /= 10;
                    return PanelAction::None;
                }
                "Delete" => {
                    self.fps_spin_val = 0;
                    return PanelAction::None;
                }
                "plus" | "equal" => {
                    self.fps_spin_val = (self.fps_spin_val + 1).min(1000);
                    return PanelAction::None;
                }
                "minus" => {
                    self.fps_spin_val = (self.fps_spin_val - 1).max(0);
                    return PanelAction::None;
                }
                _ => {}
            }
        }
        let rows = self.nav_rows();
        let order: Vec<&'static str> = rows.iter().flatten().copied().collect();
        if !order.contains(&self.focus_key.as_str()) {
            self.focus_key = order[0].to_string();
        }
        match name {
            "Left" | "Right" | "Tab" => {
                let idx = order
                    .iter()
                    .position(|&k| k == self.focus_key)
                    .unwrap_or(0);
                let delta = if name == "Left" {
                    order.len() - 1
                } else {
                    1
                };
                self.focus_key = order[(idx + delta) % order.len()].to_string();
                PanelAction::None
            }
            "Up" | "Down" => {
                let (r, col) = rows
                    .iter()
                    .enumerate()
                    .find_map(|(ri, row)| {
                        row.iter()
                            .position(|&k| k == self.focus_key)
                            .map(|ci| (ri, ci))
                    })
                    .unwrap_or((0, 0));
                let step: isize = if name == "Up" { -1 } else { 1 };
                let (nr, nc) = if r == 0 && step == 1 {
                    if self.focus_key == "clips"
                        && self.open_drawer == Some(Drawer::Clips)
                        && rows.len() > 2
                    {
                        (2, 0)
                    } else if self.focus_key == "clips" {
                        (1, 0)
                    } else if rows.len() > 2 {
                        (2, col)
                    } else {
                        (1, col)
                    }
                } else if r == 1 && step == 1 {
                    if rows.len() > 2 {
                        (2, col)
                    } else {
                        (0, rows[0].len() - 1)
                    }
                } else if r == 1 && step == -1 {
                    (0, rows[0].len() - 1)
                } else if r == 2 && step == -1 {
                    let opener = self.open_drawer.map(Drawer::opener_key).unwrap_or("");
                    let oc = rows[0]
                        .iter()
                        .position(|&k| k == opener)
                        .unwrap_or_else(|| col.min(rows[0].len() - 1));
                    (0, oc)
                } else if r == 0 && step == -1 {
                    let last = rows.len() - 1;
                    (last, col.min(rows[last].len() - 1))
                } else {
                    let nr = ((r as isize + step).rem_euclid(rows.len() as isize)) as usize;
                    (nr, col)
                };
                let target_col = nc.min(rows[nr].len() - 1);
                self.focus_key = rows[nr][target_col].to_string();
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
        if let Some(d) = Drawer::from_opener(key) {
            self.select_key(key);
            self.toggle_drawer(d);
            return PanelAction::None;
        }
        if let Some((_, secs)) = replay::PANEL_LENGTHS.iter().find(|(k, _)| *k == key) {
            return PanelAction::SetReplaySeconds(*secs);
        }
        match key {
            "replay_install" => PanelAction::InstallRecorder,
            // The tile is labelled "Keys": open the Hotkeys page, not the first (Capture) page.
            "settings" => PanelAction::OpenSettings(Some("hotkeys".to_string())),
            "record_settings" => PanelAction::OpenSettings(Some("recording".to_string())),
            "hud_customise" => PanelAction::OpenSettings(Some("perf".to_string())),
            "hud_preview" => PanelAction::OpenHudPreview,
            "results" => PanelAction::OpenBenchmarks,
            "folder" => PanelAction::OpenFolder,
            "open" => PanelAction::OpenLastClip,
            "shot" => PanelAction::Screenshot,
            "fps_cap" => PanelAction::ToggleFpsCap,
            "fps_cap_0" => PanelAction::ApplyFpsCap(0),
            "fps_cap_auto" => PanelAction::ApplyFpsCap(self.auto_fps_cap()),
            "fps_cap_60" => PanelAction::ApplyFpsCap(60),
            "fps_cap_120" => PanelAction::ApplyFpsCap(120),
            "fps_cap_141" => PanelAction::ApplyFpsCap(141),
            "fps_cap_apply" | "fps_cap_spin" => PanelAction::ApplyFpsCap(self.fps_spin_val),
            "vsync" => PanelAction::CycleVsync,
            "p_minimal" => PanelAction::HudPreset("minimal".into()),
            "p_pro" => PanelAction::HudPreset("pro".into()),
            "p_detailed" => PanelAction::HudPreset("detailed".into()),
            "p_custom" => PanelAction::HudPreset("custom".into()),
            "toggle_hud" => PanelAction::ToggleHud,
            "hud_scale_80" => PanelAction::SetHudScale(80),
            "hud_scale_100" => PanelAction::SetHudScale(100),
            "hud_scale_125" => PanelAction::SetHudScale(125),
            "s30" => PanelAction::SaveReplay(Some(30)),
            "s60" => PanelAction::SaveReplay(Some(60)),
            "s120" => PanelAction::SaveReplay(Some(120)),
            "s300" => PanelAction::SaveReplay(Some(300)),
            "sall" => PanelAction::SaveReplay(None),
            "replay_toggle" => PanelAction::ToggleReplay,
            "record_toggle" => PanelAction::ToggleRecord,
            "mic" => PanelAction::ToggleMic,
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

    fn drawer_has_two_rows(&self, d: Drawer) -> bool {
        d == Drawer::Hud || (d == Drawer::Replay && !self.replay_unavailable())
    }

    /// Compute exact panel dimensions `(width, height)` in physical pixels at `scale`.
    pub fn compute_size(&self, scale: f32, is_visible: bool) -> (u32, u32) {
        let s = |v: f32| (v * scale).round() as i32;
        let pw = s(PANEL_LOGICAL_W);
        let pad_y = s(9.0);
        let sec_gap = s(6.0);
        let header_h = s(40.0);
        let main_h = s(106.0);
        let drawer_h = match self.open_drawer {
            None => 0,
            Some(d) if self.drawer_has_two_rows(d) => s(80.0),
            Some(_) => s(46.0),
        };
        let has_note = !self.note_text(is_visible).is_empty();
        let footer_h = if has_note { s(44.0) } else { s(28.0) };
        let mut total = pad_y * 2 + header_h + sec_gap + main_h + sec_gap + footer_h;
        if drawer_h > 0 {
            total += sec_gap + drawer_h;
        }
        (pw as u32, total as u32)
    }

    /// Compute panel position on active screen rectangle `(sx, sy, sw, sh)`.
    pub fn compute_position(
        &self,
        scr_x: i32,
        scr_y: i32,
        scr_w: i32,
        scr_h: i32,
        pw: i32,
        ph: i32,
        scale: f32,
    ) -> (i32, i32) {
        let m = (12.0 * scale).round() as i32;
        match self.cfg.panel_corner.as_str() {
            "left" => (scr_x + m, scr_y + (scr_h - ph) / 2),
            "right" => (scr_x + scr_w - pw - m, scr_y + (scr_h - ph) / 2),
            _ => (scr_x + (scr_w - pw) / 2, scr_y + m),
        }
    }

    /// Render the **C6 — Titanium Neon** `Alt+Z` Overlay Command Center and update hit rects.
    pub fn render(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        icons: &mut OverlayIcons,
        pal: &Palette,
        scale: f32,
        is_visible: bool,
    ) {
        let s = |v: f32| (v * scale).round() as i32;
        let sf = |v: f32| v * scale;
        let pw = surf.width() as i32;
        let ph = surf.height() as i32;
        let bw = s(1.0).max(1);
        let focus_bw = s(2.0).max(2);
        let tok = &pal.tok;

        self.hits.clear();
        self.spin_up_rect = None;
        self.spin_down_rect = None;
        self.opacity_slider_rect = None;
        self.mic_gain_slider_rect = None;

        // =====================================================================
        // 0. OUTER FLOATING HUD CONTAINER (`14 lpx` Code C shape, C6 armor rim)
        // =====================================================================
        let r_win = ModernTokens::radius_px(tok.r_window, pw, ph, scale);
        surf.clear(tok.canvas);
        draw::draw_armor_card(
            surf,
            0,
            0,
            pw,
            ph,
            r_win,
            tok.canvas,
            tok.border_strong,
            bw,
            true,
            tok.is_light,
        );

        let pad_x = s(10.0);
        let pad_y = s(9.0);
        let sec_gap = s(6.0);
        let inner_w = pw - pad_x * 2;
        let mut cy = pad_y;

        // =====================================================================
        // 1. SLEEK TOP STATUS STRIP (Sharp 90° 3x3 NFUA mark + telemetry + Esc)
        // =====================================================================
        let header_h = s(40.0);
        let r_hdr = ModernTokens::radius_px(tok.r_card, inner_w, header_h, scale);
        draw::draw_armor_card(
            surf,
            pad_x,
            cy,
            inner_w,
            header_h,
            r_hdr,
            tok.sidebar,
            tok.border,
            bw,
            true,
            tok.is_light,
        );

        let mut hx = pad_x + s(11.0);

        // Rule #1: Canonical NFUA 3x3 square-grid emblem — strict 90° sharp corners (rx=0).
        let logo_sz = s(18.0).max(14);
        surf.draw_nfua_logo_3x3(hx, cy + (header_h - logo_sz) / 2, logo_sz);
        hx += logo_sz + s(9.0);

        // Title "NFUA Overlay"
        let title_str = settings::DISPLAY_NAME;
        let (ta, td, _) = text.line_metrics(13.0, scale, FontRole::UiBold);
        let tw = text.measure_width(title_str, 13.0, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            hx,
            cy + (header_h - (ta + td)) / 2 + ta,
            hx + tw + s(4.0),
            title_str,
            13.0,
            scale,
            FontRole::UiBold,
            tok.text,
        );
        hx += tw + s(10.0);

        // Live state pill (STANDBY / REPLAY / ARMED / REC MM:SS)
        let (st_kind, st_text) = self.badge_state_and_text();
        let (badge_bg, badge_fg, badge_bdr, badge_dot) = match st_kind {
            "on" => (
                mix_rgb(tok.card, tok.success, if tok.is_light { 0.14 } else { 0.22 }),
                tok.success,
                tok.success,
                tok.success,
            ),
            "armed" => (
                mix_rgb(tok.card, tok.warning, if tok.is_light { 0.14 } else { 0.22 }),
                tok.warning,
                tok.warning,
                tok.warning,
            ),
            "rec" => (
                tok.danger,
                (255, 255, 255),
                tok.danger,
                (255, 255, 255),
            ),
            _ => (tok.card2, tok.muted, tok.border, tok.muted),
        };
        let badge_h = s(24.0);
        let badge_y = cy + (header_h - badge_h) / 2;
        let badge_w = draw::draw_pill_badge(
            surf,
            text,
            hx,
            badge_y,
            badge_h,
            badge_bg,
            badge_bdr,
            badge_fg,
            Some(badge_dot),
            &st_text,
            9.0,
            scale,
            FontRole::UiBold,
            true,
        );
        hx += badge_w + s(6.0);

        // Compact live HUD indicator pill when Corner Performance HUD is active
        if self.hud_visible {
            let hud_bg = mix_rgb(tok.card, tok.success, if tok.is_light { 0.12 } else { 0.18 });
            let hw = draw::draw_pill_badge(
                surf,
                text,
                hx,
                badge_y,
                badge_h,
                hud_bg,
                tok.success,
                tok.success,
                Some(tok.success),
                "HUD",
                9.0,
                scale,
                FontRole::UiBold,
                true,
            );
            hx += hw + s(6.0);
        }

        // Right-aligned Close (Esc) pill button
        let close_h = s(26.0);
        let close_w = s(56.0);
        let close_x = pad_x + inner_w - s(8.0) - close_w;
        let close_y = cy + (header_h - close_h) / 2;
        let close_hover = self.hover_key.as_deref() == Some("close");
        let (cb_bg, cb_bdr, cb_fg) = if close_hover {
            (tok.danger, tok.danger, (255, 255, 255))
        } else {
            (tok.card2, tok.border, tok.muted)
        };
        fill_rounded_rect(surf, close_x, close_y, close_w, close_h, close_h / 2, cb_bg);
        stroke_rounded_rect(surf, close_x, close_y, close_w, close_h, close_h / 2, bw, cb_bdr);
        let (ea, ed, _) = text.line_metrics(9.5, scale, FontRole::UiBold);
        let esc_w = text.measure_width("Esc", 9.5, scale, FontRole::UiBold);
        let ic_sz_cl = s(10.0);
        let group_w = esc_w + s(5.0) + ic_sz_cl;
        let gx = close_x + (close_w - group_w) / 2;
        surf.draw_text(
            text,
            gx,
            close_y + (close_h - (ea + ed)) / 2 + ea,
            close_x + close_w,
            "Esc",
            9.5,
            scale,
            FontRole::UiBold,
            cb_fg,
        );
        if let Some(ic) = icons.get("close", ic_sz_cl as u32, cb_fg) {
            surf.blit_icon(
                gx + esc_w + s(5.0),
                close_y + (close_h - ic.h as i32) / 2,
                ic,
            );
        }
        self.hits.push((
            "close".to_string(),
            HitRect {
                x: close_x,
                y: close_y,
                w: close_w,
                h: close_h,
            },
        ));

        // Live GPU Telemetry Capsule (full-pill, clamped cleanly to avoid header collisions)
        if self.cfg.gpu_stats {
            let gpu_str = self.gpu_text();
            let gtag_extra = s(0.7).max(1);
            let gtag_tw = draw::measure_spaced(text, "GPU", 8.0, scale, FontRole::UiBold, gtag_extra);
            let gtag_w = gtag_tw + s(14.0);
            let gtag_h = s(18.0);
            let gstats_tw = text.measure_width(&gpu_str, 10.0, scale, FontRole::UiRegular);
            let gbox_h = s(26.0);
            let max_gbox_w = (close_x - s(8.0) - (hx + s(6.0))).max(s(90.0));
            let desired_w = s(5.0) + gtag_w + s(8.0) + gstats_tw + s(12.0);
            let gbox_w = desired_w.min(max_gbox_w);
            let gbox_x = close_x - s(8.0) - gbox_w;
            let gbox_y = cy + (header_h - gbox_h) / 2;
            fill_rounded_rect(surf, gbox_x, gbox_y, gbox_w, gbox_h, gbox_h / 2, tok.card2);
            stroke_rounded_rect(surf, gbox_x, gbox_y, gbox_w, gbox_h, gbox_h / 2, bw, tok.border);

            let gtag_x = gbox_x + s(4.0);
            let gtag_y = gbox_y + (gbox_h - gtag_h) / 2;
            fill_rounded_rect(surf, gtag_x, gtag_y, gtag_w, gtag_h, gtag_h / 2, tok.accent_soft);
            let (ga, gd, _) = text.line_metrics(8.0, scale, FontRole::UiBold);
            draw::draw_text_spaced(
                surf,
                text,
                gtag_x + (gtag_w - gtag_tw) / 2,
                gtag_y + (gtag_h - (ga + gd)) / 2 + ga,
                gtag_x + gtag_w,
                "GPU",
                8.0,
                scale,
                FontRole::UiBold,
                gtag_extra,
                tok.accent,
            );
            let (sa, sd, _) = text.line_metrics(10.0, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                gtag_x + gtag_w + s(7.0),
                gbox_y + (gbox_h - (sa + sd)) / 2 + sa,
                gbox_x + gbox_w - s(8.0),
                &gpu_str,
                10.0,
                scale,
                FontRole::UiRegular,
                tok.text,
            );
        }

        cy += header_h + sec_gap;

        // =====================================================================
        // 2. HERO BENTO ACTION GRID (5 elevated armor cards + utility column)
        // =====================================================================
        let tile_h = s(106.0);
        let col_gap = s(8.0);
        let sq_w = s(46.0);
        let sq_h = s(44.0);
        let sq_gap = s(7.0);
        let util_w = sq_w * 3 + sq_gap * 2;
        let tile_w = (inner_w - util_w - col_gap * 5) / 5;
        let r_card = ModernTokens::radius_px(tok.r_card, tile_w, tile_h, scale);

        let replay_sub = self.replay_card_text();
        let record_sub = if self.cap.recording {
            settings::format_mmss(self.cap.record_seconds)
        } else {
            "Ready".to_string()
        };
        let fps_sub = if self.bench_cfg.fps_limit > 0 {
            format!("{} FPS", self.bench_cfg.fps_limit)
        } else {
            "Uncapped".to_string()
        };
        let vsync_sub = match self.bench_cfg.vsync.as_str() {
            "off" => "Forced Off",
            "on" => "Forced On",
            _ => "App Default",
        };
        let preset_lbl = match self.cfg.hud_preset.as_str() {
            "minimal" => "Minimal",
            "detailed" => "Detailed",
            "custom" => "Custom",
            _ => "Pro",
        };
        let hud_sub = if self.bench_running {
            format!("{preset_lbl} \u{00b7} Bench")
        } else if self.hud_visible {
            format!("{preset_lbl} \u{00b7} Shown")
        } else {
            format!("{preset_lbl} \u{00b7} Hidden")
        };

        let hk_save = {
            let k = self.cfg.key_for("save_replay");
            if k.is_empty() { "\u{2014}".to_string() } else { k }
        };
        let hk_rec = {
            let k = self.cfg.key_for("record");
            if k.is_empty() { "\u{2014}".to_string() } else { k }
        };
        let hk_fps = {
            let k = self.cfg.key_for("fps");
            if k.is_empty() { "\u{2014}".to_string() } else { k }
        };

        struct MainTileSpec<'a> {
            key: &'a str,
            icon: &'a str,
            title: &'a str,
            metric: &'a str,
            pill_lbl: &'a str,
            pill_tone: &'a str, // "off" | "good" | "armed" | "accent" | "rec"
            footer_hint: &'a str,
            has_drawer: bool,
            hint_clickable: bool,
            checked: bool,
            rec: bool,
            vsync_mode: Option<&'a str>,
            drawer_open: bool,
        }

        let replay_pill = if self.replay_unavailable() {
            ("GET", "armed")
        } else if !self.cap.replay {
            ("OFF", "off")
        } else if self.cap.waiting {
            ("ARM", "armed")
        } else {
            ("ON", "good")
        };
        let rec_pill = if self.cap.recording {
            ("REC", "rec")
        } else {
            ("IDLE", "off")
        };
        let fps_pill = if self.bench_cfg.fps_limit > 0 {
            ("ON", "accent")
        } else {
            ("OFF", "off")
        };
        let vsync_pill = match self.bench_cfg.vsync.as_str() {
            "off" => ("OFF", "armed"),
            "on" => ("ON", "accent"),
            _ => ("GAME", "off"),
        };
        let hud_pill = if self.bench_running {
            ("BENCH", "armed")
        } else if self.hud_visible {
            ("LIVE", "good")
        } else {
            ("OFF", "off")
        };

        let main_specs = [
            MainTileSpec {
                key: "replay",
                icon: "replay",
                title: "Instant Replay",
                metric: &replay_sub,
                pill_lbl: replay_pill.0,
                pill_tone: replay_pill.1,
                footer_hint: &hk_save,
                has_drawer: true,
                hint_clickable: false,
                checked: self.cap.replay,
                rec: false,
                vsync_mode: None,
                drawer_open: self.open_drawer == Some(Drawer::Replay),
            },
            MainTileSpec {
                key: "record",
                icon: "record",
                title: "Record",
                metric: &record_sub,
                pill_lbl: rec_pill.0,
                pill_tone: rec_pill.1,
                footer_hint: &hk_rec,
                has_drawer: true,
                hint_clickable: false,
                checked: false,
                rec: self.cap.recording,
                vsync_mode: None,
                drawer_open: self.open_drawer == Some(Drawer::Record),
            },
            MainTileSpec {
                key: "fps_cap",
                icon: "fps_cap",
                title: "FPS Cap",
                metric: &fps_sub,
                pill_lbl: fps_pill.0,
                pill_tone: fps_pill.1,
                footer_hint: "Presets",
                has_drawer: false,
                hint_clickable: true,
                checked: self.bench_cfg.fps_limit > 0,
                rec: false,
                vsync_mode: None,
                drawer_open: false,
            },
            MainTileSpec {
                key: "vsync",
                icon: "vsync",
                title: "V-Sync",
                metric: vsync_sub,
                pill_lbl: vsync_pill.0,
                pill_tone: vsync_pill.1,
                footer_hint: "1-Click Cycle",
                has_drawer: false,
                hint_clickable: false,
                checked: self.bench_cfg.vsync != "game",
                rec: false,
                vsync_mode: Some(self.bench_cfg.vsync.as_str()),
                drawer_open: false,
            },
            MainTileSpec {
                key: "hud",
                icon: "hud",
                title: "HUD & Bench",
                metric: &hud_sub,
                pill_lbl: hud_pill.0,
                pill_tone: hud_pill.1,
                footer_hint: &hk_fps,
                has_drawer: true,
                hint_clickable: false,
                checked: self.bench_running || self.hud_visible,
                rec: false,
                vsync_mode: None,
                drawer_open: self.open_drawer == Some(Drawer::Hud),
            },
        ];

        for (i, sp) in main_specs.iter().enumerate() {
            let tx = pad_x + (i as i32) * (tile_w + col_gap);
            let enabled = self.is_enabled(sp.key);
            let hovered = self.hover_key.as_deref() == Some(sp.key) && enabled;
            let selected = self.focus_key == sp.key;

            let (mut bg, mut bdr, mut cur_bw) = (tok.card, tok.border, bw);
            if sp.checked {
                bg = tok.accent_soft;
                bdr = tok.accent;
            }
            if sp.drawer_open {
                bg = pal.tile_open;
                bdr = tok.accent;
            }
            if let Some(vm) = sp.vsync_mode {
                if vm == "off" {
                    bg = mix_rgb(tok.card, tok.warning, if tok.is_light { 0.11 } else { 0.18 });
                    bdr = tok.warning;
                } else if vm == "on" {
                    bg = tok.accent_soft;
                    bdr = tok.accent;
                }
            }
            if sp.rec {
                bg = pal.tile_rec;
                bdr = tok.danger;
            }
            if hovered {
                bg = if sp.rec {
                    mix_rgb(pal.tile_rec, tok.danger, 0.18)
                } else if sp.checked || sp.drawer_open {
                    mix_rgb(bg, tok.accent, 0.14)
                } else {
                    tok.hover
                };
                bdr = if sp.rec { tok.danger } else { tok.accent };
            }
            if selected {
                bdr = tok.accent;
                cur_bw = focus_bw;
            }
            if !enabled {
                bdr = if selected { tok.accent } else { tok.border };
            }

            // Elevated C6 Titanium Neon bento card with 12% top specular rim
            if bg == tok.card && bdr == tok.border && cur_bw == bw {
                draw_card(surf, tx, cy, tile_w, tile_h, scale, tok);
            } else {
                draw::draw_armor_card(
                    surf,
                    tx,
                    cy,
                    tile_w,
                    tile_h,
                    r_card,
                    bg,
                    bdr,
                    cur_bw,
                    true,
                    tok.is_light,
                );
            }

            // Top row inside card: Icon well (left) + live semantic status micro-pill (right)
            let pad_in = s(9.0);
            let top_y = cy + s(9.0);
            let well_sz = s(24.0);
            let well_r = ModernTokens::radius_px(7, well_sz, well_sz, scale);
            let (well_bg, icon_col) = if !enabled {
                (tok.card2, pal.text_disabled)
            } else if sp.rec {
                (mix_rgb(tok.card, tok.danger, 0.35), tok.danger)
            } else if sp.pill_tone == "good" {
                (mix_rgb(tok.card, tok.success, if tok.is_light { 0.15 } else { 0.24 }), tok.success)
            } else if sp.pill_tone == "armed" {
                (mix_rgb(tok.card, tok.warning, if tok.is_light { 0.15 } else { 0.24 }), tok.warning)
            } else if sp.checked || sp.drawer_open {
                (mix_rgb(tok.card, tok.accent, if tok.is_light { 0.16 } else { 0.26 }), tok.accent)
            } else {
                (tok.card2, tok.text)
            };
            fill_rounded_rect(surf, tx + pad_in, top_y, well_sz, well_sz, well_r, well_bg);
            if let Some(ic) = icons.get(sp.icon, s(15.0) as u32, icon_col) {
                surf.blit_icon(
                    tx + pad_in + (well_sz - ic.w as i32) / 2,
                    top_y + (well_sz - ic.h as i32) / 2,
                    ic,
                );
            }

            // Live micro-status pill (top-right)
            let mp_h = s(17.0);
            let mp_y = top_y + (well_sz - mp_h) / 2;
            let (mp_bg, mp_bdr, mp_fg, mp_dot) = match sp.pill_tone {
                "rec" => (tok.danger, tok.danger, (255, 255, 255), Some((255, 255, 255))),
                "good" => (
                    mix_rgb(tok.card, tok.success, if tok.is_light { 0.15 } else { 0.24 }),
                    tok.success,
                    tok.success,
                    Some(tok.success),
                ),
                "armed" => (
                    mix_rgb(tok.card, tok.warning, if tok.is_light { 0.15 } else { 0.24 }),
                    tok.warning,
                    tok.warning,
                    Some(tok.warning),
                ),
                "accent" => (
                    tok.accent_soft,
                    tok.accent,
                    tok.accent,
                    Some(tok.accent),
                ),
                _ => (tok.card2, tok.border, tok.muted, None),
            };
            let mp_tw = text.measure_width(sp.pill_lbl, 8.0, scale, FontRole::UiBold);
            let mp_dot_w = if mp_dot.is_some() { s(5.0) + s(4.0) } else { 0 };
            let mp_w = s(12.0) + mp_dot_w + mp_tw;
            let mp_x = tx + tile_w - pad_in - mp_w;
            fill_rounded_rect(surf, mp_x, mp_y, mp_w, mp_h, mp_h / 2, mp_bg);
            stroke_rounded_rect(surf, mp_x, mp_y, mp_w, mp_h, mp_h / 2, bw, mp_bdr);
            let mut mpx = mp_x + s(6.0);
            if let Some(dc) = mp_dot {
                let dr = sf(2.4).max(2.0);
                draw::fill_circle(surf, mpx as f32 + dr, mp_y as f32 + mp_h as f32 * 0.5, dr, dc);
                mpx += (dr * 2.0).round() as i32 + s(4.0);
            }
            let (ma, md, _) = text.line_metrics(8.0, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                mpx,
                mp_y + (mp_h - (ma + md)) / 2 + ma,
                mp_x + mp_w - s(4.0),
                sp.pill_lbl,
                8.0,
                scale,
                FontRole::UiBold,
                mp_fg,
            );

            // Middle: Title + semantic metric readout
            let fg_title = if enabled { tok.text } else { pal.text_disabled };
            let fg_metric = if !enabled {
                pal.text_disabled
            } else if sp.rec {
                tok.danger
            } else if sp.pill_tone == "good" {
                tok.success
            } else if sp.pill_tone == "armed" {
                tok.warning
            } else if sp.pill_tone == "accent" {
                tok.accent
            } else {
                tok.muted
            };
            let (l1a, _l1d, l1h) = text.line_metrics(11.0, scale, FontRole::UiBold);
            let (l2a, _l2d, _) = text.line_metrics(10.0, scale, FontRole::UiBold);
            let text_y = cy + s(39.0);
            surf.draw_text(
                text,
                tx + pad_in,
                text_y + l1a,
                tx + tile_w - pad_in,
                sp.title,
                11.0,
                scale,
                FontRole::UiBold,
                fg_title,
            );
            surf.draw_text(
                text,
                tx + pad_in,
                text_y + l1h + s(1.0) + l2a,
                tx + tile_w - pad_in,
                sp.metric,
                10.0,
                scale,
                FontRole::UiBold,
                fg_metric,
            );

            // Bottom action pill (`fps_cap_menu`) or hotkey keycap + drawer chevron
            let foot_y = cy + s(78.0);
            let foot_h = s(20.0);
            if sp.hint_clickable {
                let pkey = "fps_cap_menu";
                let p_open = self.open_drawer == Some(Drawer::FpsCap);
                let p_hov = self.hover_key.as_deref() == Some(pkey);
                let p_sel = self.focus_key == pkey;
                let (mut pbg, mut pbdr, mut pbw, mut pfg) =
                    (tok.card2, tok.border, bw, tok.muted);
                if p_open {
                    pbg = tok.accent_soft;
                    pbdr = tok.accent;
                    pfg = tok.accent;
                }
                if p_hov {
                    pbg = tok.hover;
                    pbdr = tok.accent;
                    pfg = tok.text;
                }
                if p_sel {
                    pbdr = tok.accent;
                    pbw = focus_bw;
                }
                let px_in = tx + s(8.0);
                let pw_in = tile_w - s(16.0);
                fill_rounded_rect(surf, px_in, foot_y, pw_in, foot_h, foot_h / 2, pbg);
                stroke_rounded_rect(surf, px_in, foot_y, pw_in, foot_h, foot_h / 2, pbw, pbdr);
                let chev_kind = if p_open { "chevron_up" } else { "chevron" };
                let chev_sz = s(10.0);
                let lbl_w = text.measure_width(sp.footer_hint, 9.0, scale, FontRole::UiBold);
                let grp_w = lbl_w + s(4.0) + chev_sz;
                let gx_p = px_in + (pw_in - grp_w) / 2;
                let (pa, pd, _) = text.line_metrics(9.0, scale, FontRole::UiBold);
                surf.draw_text(
                    text,
                    gx_p,
                    foot_y + (foot_h - (pa + pd)) / 2 + pa,
                    px_in + pw_in - s(4.0),
                    sp.footer_hint,
                    9.0,
                    scale,
                    FontRole::UiBold,
                    pfg,
                );
                if let Some(ic) = icons.get(chev_kind, chev_sz as u32, pfg) {
                    surf.blit_icon(
                        gx_p + lbl_w + s(4.0),
                        foot_y + (foot_h - ic.h as i32) / 2,
                        ic,
                    );
                }

                // Upper card hits `fps_cap`, bottom pill hits `fps_cap_menu`
                self.hits.push((
                    sp.key.to_string(),
                    HitRect {
                        x: tx,
                        y: cy,
                        w: tile_w,
                        h: foot_y - cy - s(2.0),
                    },
                ));
                self.hits.push((
                    pkey.to_string(),
                    HitRect {
                        x: tx,
                        y: foot_y - s(2.0),
                        w: tile_w,
                        h: cy + tile_h - (foot_y - s(2.0)),
                    },
                ));
            } else {
                // Keycap pill on left + drawer chevron on right
                let kh = s(18.0);
                let ky = foot_y + (foot_h - kh) / 2;
                let kw_text = text.measure_width(sp.footer_hint, 8.5, scale, FontRole::UiRegular);
                let max_kw = if sp.has_drawer {
                    tile_w - pad_in * 2 - s(16.0)
                } else {
                    tile_w - pad_in * 2
                };
                let kw = (kw_text + s(12.0)).min(max_kw);
                fill_rounded_rect(surf, tx + pad_in, ky, kw, kh, kh / 2, tok.card2);
                stroke_rounded_rect(surf, tx + pad_in, ky, kw, kh, kh / 2, bw, tok.border);
                draw::draw_text_centered(
                    surf,
                    text,
                    tx + pad_in,
                    ky,
                    kw,
                    kh,
                    sp.footer_hint,
                    8.5,
                    scale,
                    FontRole::UiRegular,
                    tok.muted,
                );
                if sp.has_drawer {
                    let chev_kind = if sp.drawer_open { "chevron_up" } else { "chevron" };
                    let chev_col = if sp.drawer_open { tok.accent } else { tok.muted };
                    if let Some(ic) = icons.get(chev_kind, s(11.0) as u32, chev_col) {
                        surf.blit_icon(
                            tx + tile_w - pad_in - ic.w as i32,
                            ky + (kh - ic.h as i32) / 2,
                            ic,
                        );
                    }
                }
                if sp.drawer_open {
                    let ind_w = s(28.0);
                    let ind_h = s(3.0).max(2);
                    fill_rounded_rect(
                        surf,
                        tx + (tile_w - ind_w) / 2,
                        cy + tile_h - ind_h - bw,
                        ind_w,
                        ind_h,
                        ind_h / 2,
                        tok.accent,
                    );
                }
                self.hits.push((
                    sp.key.to_string(),
                    HitRect {
                        x: tx,
                        y: cy,
                        w: tile_w,
                        h: tile_h,
                    },
                ));
            }
        }

        // Right Utility Column: Clips Bento Card (top) + 3 Quick Action Tiles (bottom)
        let ux = pad_x + inner_w - util_w;
        let clips_h = tile_h - sq_h - sq_gap;
        {
            let k = "clips";
            let open = self.open_drawer == Some(Drawer::Clips);
            let hov = self.hover_key.as_deref() == Some(k);
            let sel = self.focus_key == k;
            let (mut bg, mut bdr, mut cur_bw) = (tok.card, tok.border, bw);
            if open {
                bg = pal.tile_open;
                bdr = tok.accent;
            }
            if hov {
                bg = tok.hover;
                bdr = tok.accent;
            }
            if sel {
                bdr = tok.accent;
                cur_bw = focus_bw;
            }
            if bg == tok.card && bdr == tok.border && cur_bw == bw {
                draw_card(surf, ux, cy, util_w, clips_h, scale, tok);
            } else {
                let r_clips = ModernTokens::radius_px(tok.r_card, util_w, clips_h, scale);
                draw::draw_armor_card(
                    surf,
                    ux,
                    cy,
                    util_w,
                    clips_h,
                    r_clips,
                    bg,
                    bdr,
                    cur_bw,
                    true,
                    tok.is_light,
                );
            }
            let well_sz = s(28.0);
            let well_x = ux + s(10.0);
            let well_y = cy + (clips_h - well_sz) / 2;
            let well_r = ModernTokens::radius_px(8, well_sz, well_sz, scale);
            let (wbg, wic) = if self.has_clip() {
                (tok.accent_soft, tok.accent)
            } else {
                (tok.card2, tok.muted)
            };
            fill_rounded_rect(surf, well_x, well_y, well_sz, well_sz, well_r, wbg);
            if let Some(ic) = icons.get("clips", s(16.0) as u32, wic) {
                surf.blit_icon(
                    well_x + (well_sz - ic.w as i32) / 2,
                    well_y + (well_sz - ic.h as i32) / 2,
                    ic,
                );
            }
            let tx_c = well_x + well_sz + s(9.0);
            let (la, _ld, lh) = text.line_metrics(11.0, scale, FontRole::UiBold);
            let (sa, _sd, _) = text.line_metrics(9.5, scale, FontRole::UiBold);
            let top_text_y = cy + (clips_h - (lh + s(11.0))) / 2;
            let sub = if self.has_clip() { "Last clip" } else { "No clips" };
            let sub_col = if self.has_clip() { tok.success } else { tok.muted };
            surf.draw_text(
                text,
                tx_c,
                top_text_y + la,
                ux + util_w - s(20.0),
                "Clips",
                11.0,
                scale,
                FontRole::UiBold,
                tok.text,
            );
            surf.draw_text(
                text,
                tx_c,
                top_text_y + lh + sa,
                ux + util_w - s(20.0),
                sub,
                9.5,
                scale,
                FontRole::UiBold,
                sub_col,
            );
            let chev_kind = if open { "chevron_up" } else { "chevron" };
            if let Some(ic) = icons.get(chev_kind, s(11.0) as u32, if open { tok.accent } else { tok.muted }) {
                surf.blit_icon(
                    ux + util_w - s(10.0) - ic.w as i32,
                    cy + (clips_h - ic.h as i32) / 2,
                    ic,
                );
            }
            self.hits.push((
                k.to_string(),
                HitRect {
                    x: ux,
                    y: cy,
                    w: util_w,
                    h: clips_h,
                },
            ));
        }

        let sq_y = cy + clips_h + sq_gap;
        let util_btns = [
            ("mic", if self.mic_on() { "Mic" } else { "Muted" }),
            ("shot", "Snip"),
            ("settings", "Keys"),
        ];
        for (i, &(k, lbl)) in util_btns.iter().enumerate() {
            let bx = ux + (i as i32) * (sq_w + sq_gap);
            let enabled = self.is_enabled(k);
            let hov = self.hover_key.as_deref() == Some(k) && enabled;
            let sel = self.focus_key == k;
            let (mut bg, mut bdr, mut cur_bw) = (tok.card, tok.border, bw);
            let mut ic_kind = k;
            let mut ic_col = if enabled { tok.text } else { pal.text_disabled };
            let mut lbl_col = if enabled { tok.muted } else { pal.text_disabled };
            if k == "mic" {
                if self.mic_on() {
                    bg = pal.mic_on_bg;
                    bdr = pal.mic_on_border;
                    ic_kind = "mic";
                    ic_col = tok.success;
                    lbl_col = tok.success;
                } else {
                    bg = pal.mic_off_bg;
                    bdr = pal.mic_off_border;
                    ic_kind = "mic_off";
                    ic_col = tok.danger;
                    lbl_col = tok.danger;
                }
            }
            if hov {
                bg = if k == "mic" {
                    mix_rgb(bg, tok.text, 0.08)
                } else {
                    tok.hover
                };
                bdr = tok.accent;
                if k != "mic" {
                    lbl_col = tok.text;
                }
            }
            if sel {
                bdr = tok.accent;
                cur_bw = focus_bw;
            }
            if !enabled && k != "mic" {
                bdr = if sel { tok.accent } else { tok.border };
            }
            let r_sq = ModernTokens::radius_px(tok.r_tile, sq_w, sq_h, scale);
            draw::draw_armor_card(
                surf,
                bx,
                sq_y,
                sq_w,
                sq_h,
                r_sq,
                bg,
                bdr,
                cur_bw,
                true,
                tok.is_light,
            );
            let ic_sz = s(16.0);
            if let Some(ic) = icons.get(ic_kind, ic_sz as u32, ic_col) {
                surf.blit_icon(
                    bx + (sq_w - ic.w as i32) / 2,
                    sq_y + s(7.0),
                    ic,
                );
            }
            draw::draw_text_centered(
                surf,
                text,
                bx,
                sq_y + s(25.0),
                sq_w,
                s(14.0),
                lbl,
                8.5,
                scale,
                FontRole::UiBold,
                lbl_col,
            );
            self.hits.push((
                k.to_string(),
                HitRect {
                    x: bx,
                    y: sq_y,
                    w: sq_w,
                    h: sq_h,
                },
            ));
        }

        cy += tile_h + sec_gap;

        // =====================================================================
        // 3. INLINE EXPANDABLE COMMAND DRAWER (`12 lpx` armor card)
        // =====================================================================
        if let Some(drawer) = self.open_drawer {
            let two_rows = self.drawer_has_two_rows(drawer);
            let dh = if two_rows {
                s(80.0)
            } else {
                s(46.0)
            };
            let r_drw = ModernTokens::radius_px(tok.r_card, inner_w, dh, scale);
            draw::draw_armor_card(
                surf,
                pad_x,
                cy,
                inner_w,
                dh,
                r_drw,
                tok.sidebar,
                tok.accent,
                bw,
                true,
                tok.is_light,
            );
            // Left vertical accent pill stripe inside drawer
            let bar_w = s(3.0).max(2);
            let bar_h = dh - s(16.0);
            fill_rounded_rect(
                surf,
                pad_x + s(6.0),
                cy + (dh - bar_h) / 2,
                bar_w,
                bar_h,
                bar_w / 2,
                tok.accent,
            );
            let content_x = pad_x + s(16.0);
            let content_right = pad_x + inner_w - s(10.0);
            let content_y = cy + if two_rows { s(8.0) } else { s(9.0) };
            self.render_drawer(
                surf,
                text,
                pal,
                scale,
                drawer,
                content_x,
                content_y,
                content_right,
            );
            cy += dh + sec_gap;
        }

        // =====================================================================
        // 4. TELEMETRY & KEYCAP FOOTER BAR
        // =====================================================================
        let note = self.note_text(is_visible);
        let has_note = !note.is_empty();
        let footer_h = if has_note { s(44.0) } else { s(28.0) };
        let r_foot = ModernTokens::radius_px(tok.r_input, inner_w, footer_h, scale);
        fill_rounded_rect(surf, pad_x, cy, inner_w, footer_h, r_foot, tok.sidebar);
        stroke_rounded_rect(surf, pad_x, cy, inner_w, footer_h, r_foot, bw, tok.border);

        let row1_y = cy + s(5.0);
        let row1_h = s(18.0);
        let dot_r = sf(3.5).max(3.0);
        let dot_col = match st_kind {
            "on" => tok.success,
            "armed" => tok.warning,
            "rec" => tok.danger,
            _ => tok.muted,
        };
        draw::fill_circle(
            surf,
            (pad_x + s(10.0)) as f32 + dot_r,
            row1_y as f32 + row1_h as f32 * 0.5,
            dot_r,
            dot_col,
        );

        // Right-aligned full-pill keycap badges
        let mut pills: Vec<(String, bool)> = Vec::new();
        pills.push((
            if self.cfg.hotkeys_enabled {
                "Hotkeys ON".into()
            } else {
                "Hotkeys off".into()
            },
            self.cfg.hotkeys_enabled,
        ));
        for (hk, lbl) in [("record", "Rec"), ("save_replay", "Save"), ("fps", "HUD")] {
            let v = self.cfg.key_for(hk);
            if !v.is_empty() {
                pills.push((format!("{lbl}: {v}"), false));
            }
        }
        let mut rx = pad_x + inner_w - s(8.0);
        let pill_box_h = s(18.0);
        let pill_box_y = row1_y + (row1_h - pill_box_h) / 2;
        for (ptxt, active_hk) in pills.iter().rev() {
            let ptw = text.measure_width(ptxt, 8.5, scale, FontRole::UiRegular);
            let pw_box = ptw + s(14.0);
            rx -= pw_box;
            let (pbg, pbdr, pfg) = if *active_hk {
                (
                    mix_rgb(tok.card, tok.success, if tok.is_light { 0.14 } else { 0.20 }),
                    tok.success,
                    tok.success,
                )
            } else {
                (tok.card2, tok.border, tok.muted)
            };
            fill_rounded_rect(surf, rx, pill_box_y, pw_box, pill_box_h, pill_box_h / 2, pbg);
            stroke_rounded_rect(surf, rx, pill_box_y, pw_box, pill_box_h, pill_box_h / 2, bw, pbdr);
            draw::draw_text_centered(
                surf,
                text,
                rx,
                pill_box_y,
                pw_box,
                pill_box_h,
                ptxt,
                8.5,
                scale,
                FontRole::UiRegular,
                pfg,
            );
            rx -= s(6.0);
        }

        // Status summary left of keycap pills
        let st_str = self.status_text();
        let (sa, sd, _) = text.line_metrics(10.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            pad_x + s(24.0),
            row1_y + (row1_h - (sa + sd)) / 2 + sa,
            (rx - s(6.0)).max(pad_x + s(100.0)),
            &st_str,
            10.0,
            scale,
            FontRole::UiRegular,
            tok.text,
        );

        // Optional warning / read-only note line
        if has_note {
            let first_line = note.lines().next().unwrap_or("");
            let note_y = row1_y + row1_h + s(2.0);
            surf.draw_text(
                text,
                pad_x + s(10.0),
                note_y + sa,
                pad_x + inner_w - s(10.0),
                first_line,
                10.0,
                scale,
                FontRole::UiRegular,
                tok.danger,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_drawer(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &Palette,
        scale: f32,
        drawer: Drawer,
        start_x: i32,
        start_y: i32,
        right_x: i32,
    ) {
        let s = |v: f32| (v * scale).round() as i32;
        let btn_h = s(28.0);
        let gap = s(6.0);
        let bw = s(1.0).max(1);
        let focus_bw = s(2.0).max(2);
        let tok = &pal.tok;

        match drawer {
            Drawer::Replay if self.replay_unavailable() => {
                let hint = self.recorder.hint();
                let x = self.draw_hint_label(surf, text, pal, scale, hint, start_x, start_y, btn_h) + s(12.0);
                self.draw_drawer_btn(surf, text, pal, scale, "replay_install", "Open App Installer", x, start_y, btn_h, false, false, true);
            }
            Drawer::Replay => {
                let mut x = start_x;
                x = self.draw_toggle_pill(
                    surf,
                    text,
                    pal,
                    scale,
                    "replay_toggle",
                    "Instant Replay",
                    self.cap.replay,
                    x,
                    start_y,
                    btn_h,
                );
                x = self.draw_keycap(surf, text, pal, scale, &self.cfg.key_for("replay"), x + gap, start_y, btn_h);
                // Crisp vertical divider
                x += gap + s(2.0);
                surf.fill_rect(x, start_y + s(5.0), bw, btn_h - s(10.0), tok.border);
                x += bw + s(8.0);

                x = self.draw_hint_label(surf, text, pal, scale, "Keep the last:", x, start_y, btn_h);
                x += gap;
                for (k, secs) in replay::PANEL_LENGTHS {
                    let on = self.cfg.replay_seconds == secs;
                    let lbl = format!("{secs}s");
                    x = self.draw_drawer_btn(surf, text, pal, scale, k, &lbl, x, start_y, btn_h, on, false, false);
                    x += gap;
                }
                x += s(8.0);
                let hk = self.cfg.key_for("save_replay");
                let save_lbl = if hk.is_empty() {
                    "Save Clip".to_string()
                } else {
                    format!("Save Clip ({hk})")
                };
                self.draw_drawer_btn(surf, text, pal, scale, "sall", &save_lbl, x, start_y, btn_h, false, false, true);

                let row2 = start_y + btn_h + s(8.0);
                let mut x = self.draw_hint_label(surf, text, pal, scale, "Save only the last:", start_x, row2, btn_h) + gap;
                for (k, lbl) in [
                    ("s30", "30 s"),
                    ("s60", "1 min"),
                    ("s120", "2 min"),
                    ("s300", "5 min"),
                ] {
                    x = self.draw_drawer_btn(surf, text, pal, scale, k, lbl, x, row2, btn_h, false, false, false);
                    x += gap;
                }
            }
            Drawer::Record => {
                let mut x = start_x;
                let rec_lbl = if self.cap.recording {
                    format!("Stop ({})", settings::format_mmss(self.cap.record_seconds))
                } else {
                    "Start Recording".to_string()
                };
                x = self.draw_drawer_btn(
                    surf,
                    text,
                    pal,
                    scale,
                    "record_toggle",
                    &rec_lbl,
                    x,
                    start_y,
                    btn_h,
                    false,
                    self.cap.recording,
                    !self.cap.recording,
                );
                x = self.draw_keycap(surf, text, pal, scale, &self.cfg.key_for("record"), x + gap, start_y, btn_h);

                // Live capture encoder profile badge
                x += gap + s(4.0);
                let spec_txt = format!(
                    "{} \u{00b7} {} FPS \u{00b7} {}M \u{00b7} {}",
                    self.cfg.codec.to_ascii_uppercase(),
                    self.cfg.fps,
                    self.cfg.bitrate_now(),
                    self.cfg.container.to_ascii_uppercase()
                );
                let spec_w = draw::draw_pill_badge(
                    surf,
                    text,
                    x,
                    start_y + s(2.0),
                    btn_h - s(4.0),
                    tok.card2,
                    tok.border,
                    tok.muted,
                    None,
                    &spec_txt,
                    9.5,
                    scale,
                    FontRole::UiRegular,
                    false,
                );
                x += spec_w + s(10.0);

                // Interactive Mic Gain full-pill slider (0..20 dB)
                x = self.draw_hint_label(surf, text, pal, scale, "Mic Gain:", x, start_y, btn_h);
                x += s(6.0);
                let gain_val_str = format!("+{} dB", self.cfg.mic_gain_db.clamp(0, 20));
                let gain_val_w = text.measure_width("+20 dB", 10.0, scale, FontRole::UiBold);
                let set_w = text.measure_width("Settings\u{2026}", 10.5, scale, FontRole::UiBold) + s(24.0);
                let avail_sl = (right_x - set_w - gap - gain_val_w - s(10.0) - x).clamp(s(64.0), s(112.0));
                let sl_rect = HitRect {
                    x,
                    y: start_y,
                    w: avail_sl,
                    h: btn_h,
                };
                let sl_en = self.is_enabled("mic_gain_slider");
                let sl_hov = self.hover_key.as_deref() == Some("mic_gain_slider") && sl_en;
                let sl_frac = (self.cfg.mic_gain_db.clamp(0, 20) as f32) / 20.0;
                draw::draw_pill_slider(
                    surf,
                    sl_rect.x,
                    sl_rect.y,
                    sl_rect.w,
                    sl_rect.h,
                    sl_frac,
                    sl_en,
                    sl_hov || self.active_drag_slider == Some("mic_gain"),
                    self.active_drag_slider == Some("mic_gain"),
                    tok,
                    scale,
                );
                self.mic_gain_slider_rect = Some(sl_rect);
                self.hits.push(("mic_gain_slider".to_string(), sl_rect));
                x += avail_sl + s(6.0);
                let (ga, gd, _) = text.line_metrics(10.0, scale, FontRole::UiBold);
                surf.draw_text(
                    text,
                    x,
                    start_y + (btn_h - (ga + gd)) / 2 + ga,
                    x + gain_val_w + s(4.0),
                    &gain_val_str,
                    10.0,
                    scale,
                    FontRole::UiBold,
                    if sl_en { tok.text } else { pal.text_disabled },
                );

                // Right-aligned Recording Settings button
                let sx = (right_x - set_w).max(x + gain_val_w + gap);
                let _ = self.draw_drawer_btn(
                    surf,
                    text,
                    pal,
                    scale,
                    "record_settings",
                    "Settings\u{2026}",
                    sx,
                    start_y,
                    btn_h,
                    false,
                    false,
                    false,
                );
            }
            Drawer::FpsCap => {
                let mut x = start_x;
                x = self.draw_hint_label(surf, text, pal, scale, "FPS Limit:", x, start_y, btn_h);
                x += gap + s(2.0);
                let lim = self.bench_cfg.fps_limit;
                let auto_c = self.auto_fps_cap();
                let auto_lbl = format!("Auto ({auto_c})");
                for (k, lbl, chk) in [
                    ("fps_cap_0", "Off", lim == 0),
                    ("fps_cap_auto", auto_lbl.as_str(), lim == auto_c),
                    ("fps_cap_60", "60", lim == 60),
                    ("fps_cap_120", "120", lim == 120),
                    ("fps_cap_141", "141", lim == 141),
                ] {
                    x = self.draw_drawer_btn(surf, text, pal, scale, k, lbl, x, start_y, btn_h, chk, false, false);
                    x += gap;
                }
                x += s(6.0);
                // Modern 10 lpx numeric stepper (`fps_cap_spin`)
                let spin_w = s(96.0);
                let spin_en = self.is_enabled("fps_cap_spin");
                let spin_sel = self.focus_key == "fps_cap_spin";
                let (sbdr, sbw) = if spin_sel {
                    (tok.accent, focus_bw)
                } else {
                    (tok.border_strong, bw)
                };
                let r_in = ModernTokens::radius_px(tok.r_input, spin_w, btn_h, scale);
                fill_rounded_rect(surf, x, start_y, spin_w, btn_h, r_in, tok.card2);
                stroke_rounded_rect(surf, x, start_y, spin_w, btn_h, r_in, sbw, sbdr);

                let step_w = s(22.0);
                let down_rect = HitRect {
                    x,
                    y: start_y,
                    w: step_w,
                    h: btn_h,
                };
                let up_rect = HitRect {
                    x: x + spin_w - step_w,
                    y: start_y,
                    w: step_w,
                    h: btn_h,
                };
                draw::draw_text_centered(
                    surf,
                    text,
                    down_rect.x,
                    down_rect.y,
                    down_rect.w,
                    down_rect.h,
                    "\u{2212}",
                    12.0,
                    scale,
                    FontRole::UiBold,
                    if spin_en { tok.muted } else { pal.text_disabled },
                );
                draw::draw_text_centered(
                    surf,
                    text,
                    up_rect.x,
                    up_rect.y,
                    up_rect.w,
                    up_rect.h,
                    "+",
                    12.0,
                    scale,
                    FontRole::UiBold,
                    if spin_en { tok.muted } else { pal.text_disabled },
                );
                let spin_txt = if self.fps_spin_val == 0 {
                    "Off".to_string()
                } else {
                    format!("{}", self.fps_spin_val)
                };
                draw::draw_text_centered(
                    surf,
                    text,
                    x + step_w,
                    start_y,
                    spin_w - step_w * 2,
                    btn_h,
                    &spin_txt,
                    11.0,
                    scale,
                    FontRole::UiBold,
                    if spin_en { tok.text } else { pal.text_disabled },
                );
                self.spin_down_rect = Some(down_rect);
                self.spin_up_rect = Some(up_rect);
                self.hits.push((
                    "fps_cap_spin".to_string(),
                    HitRect {
                        x,
                        y: start_y,
                        w: spin_w,
                        h: btn_h,
                    },
                ));
                x += spin_w + gap;
                let _ = self.draw_drawer_btn(
                    surf,
                    text,
                    pal,
                    scale,
                    "fps_cap_apply",
                    "Apply",
                    x,
                    start_y,
                    btn_h,
                    false,
                    false,
                    true,
                );
            }
            Drawer::Hud => {
                // Row 1: HUD Presets + Corner HUD Toggle Switch + Live Opacity Pill Slider
                let mut x = start_x;
                x = self.draw_hint_label(surf, text, pal, scale, "HUD:", x, start_y, btn_h);
                x += gap;
                for (k, lbl, val) in [
                    ("p_minimal", "Minimal", "minimal"),
                    ("p_pro", "Pro", "pro"),
                    ("p_detailed", "Detailed", "detailed"),
                    ("p_custom", "Custom", "custom"),
                ] {
                    let chk = self.cfg.hud_preset == val;
                    x = self.draw_drawer_btn(surf, text, pal, scale, k, lbl, x, start_y, btn_h, chk, false, false);
                    x += gap;
                }
                x += s(4.0);
                x = self.draw_toggle_pill(
                    surf,
                    text,
                    pal,
                    scale,
                    "toggle_hud",
                    "Corner HUD",
                    self.hud_visible,
                    x,
                    start_y,
                    btn_h,
                );
                x = self.draw_keycap(surf, text, pal, scale, &self.cfg.key_for("fps"), x + gap, start_y, btn_h);

                // Interactive HUD Opacity Pill Slider (0..100%)
                x += s(10.0);
                x = self.draw_hint_label(surf, text, pal, scale, "Opacity:", x, start_y, btn_h);
                x += s(6.0);
                let op_pct = self.cfg.hud_opacity.clamp(0, 100);
                let op_txt = format!("{op_pct}%");
                let op_tw = text.measure_width("100%", 10.0, scale, FontRole::UiBold);
                let sl_w = (right_x - op_tw - s(8.0) - x).clamp(s(64.0), s(128.0));
                let sl_rect = HitRect {
                    x,
                    y: start_y,
                    w: sl_w,
                    h: btn_h,
                };
                let sl_en = self.is_enabled("hud_opacity_slider");
                let sl_hov = self.hover_key.as_deref() == Some("hud_opacity_slider") && sl_en;
                draw::draw_pill_slider(
                    surf,
                    sl_rect.x,
                    sl_rect.y,
                    sl_rect.w,
                    sl_rect.h,
                    (op_pct as f32) / 100.0,
                    sl_en,
                    sl_hov || self.active_drag_slider == Some("hud_opacity"),
                    self.active_drag_slider == Some("hud_opacity"),
                    tok,
                    scale,
                );
                self.opacity_slider_rect = Some(sl_rect);
                self.hits.push(("hud_opacity_slider".to_string(), sl_rect));
                let (oa, od, _) = text.line_metrics(10.0, scale, FontRole::UiBold);
                surf.draw_text(
                    text,
                    x + sl_w + s(6.0),
                    start_y + (btn_h - (oa + od)) / 2 + oa,
                    right_x,
                    &op_txt,
                    10.0,
                    scale,
                    FontRole::UiBold,
                    if sl_en { tok.text } else { pal.text_disabled },
                );

                // Row 2: Benchmark CTA + Results + Customize + Quick HUD Size Chips
                let r2_y = start_y + btn_h + s(8.0);
                let mut x2 = start_x;
                x2 = self.draw_hint_label(surf, text, pal, scale, "Bench:", x2, r2_y, btn_h);
                x2 += gap;
                let b_lbl = if self.bench_running {
                    "Stop Benchmark"
                } else {
                    "Start Benchmark"
                };
                x2 = self.draw_drawer_btn(
                    surf,
                    text,
                    pal,
                    scale,
                    "bench",
                    b_lbl,
                    x2,
                    r2_y,
                    btn_h,
                    self.bench_running,
                    false,
                    false,
                );
                x2 = self.draw_keycap(surf, text, pal, scale, &self.cfg.key_for("bench"), x2 + gap, r2_y, btn_h);
                x2 += gap;
                x2 = self.draw_drawer_btn(surf, text, pal, scale, "results", "Results", x2, r2_y, btn_h, false, false, false);
                x2 += gap;
                x2 = self.draw_drawer_btn(
                    surf,
                    text,
                    pal,
                    scale,
                    "hud_customise",
                    "Customize\u{2026}",
                    x2,
                    r2_y,
                    btn_h,
                    false,
                    false,
                    false,
                );
                x2 += gap;
                x2 = self.draw_drawer_btn(
                    surf,
                    text,
                    pal,
                    scale,
                    "hud_preview",
                    "Live Preview",
                    x2,
                    r2_y,
                    btn_h,
                    false,
                    false,
                    false,
                );

                // Quick HUD Size preset chips (80% / 100% / 125%)
                x2 += s(12.0);
                x2 = self.draw_hint_label(surf, text, pal, scale, "Size:", x2, r2_y, btn_h);
                x2 += gap;
                for (k, lbl, val) in [
                    ("hud_scale_80", "80%", 80),
                    ("hud_scale_100", "100%", 100),
                    ("hud_scale_125", "125%", 125),
                ] {
                    let chk = self.cfg.hud_scale == val;
                    x2 = self.draw_drawer_btn(surf, text, pal, scale, k, lbl, x2, r2_y, btn_h, chk, false, false);
                    x2 += gap;
                }
            }
            Drawer::Clips => {
                let mut x = start_x;
                x = self.draw_drawer_btn(
                    surf,
                    text,
                    pal,
                    scale,
                    "open",
                    "Open Last Clip",
                    x,
                    start_y,
                    btn_h,
                    false,
                    false,
                    self.has_clip(),
                );
                x = self.draw_keycap(surf, text, pal, scale, &self.cfg.key_for("open_last"), x + gap, start_y, btn_h);
                x += s(8.0);
                x = self.draw_drawer_btn(
                    surf,
                    text,
                    pal,
                    scale,
                    "folder",
                    "Show in Folder",
                    x,
                    start_y,
                    btn_h,
                    false,
                    false,
                    false,
                );
                x += s(10.0);

                // Latest saved clip filename capsule
                let clip_label = self
                    .last_clip
                    .as_deref()
                    .or(self.cap.last_saved.as_deref())
                    .and_then(|p| Path::new(p).file_name().and_then(|n| n.to_str()))
                    .map(|n| format!("Latest: {n}"))
                    .unwrap_or_else(|| "No clips saved yet".to_string());
                let avail = (right_x - x).max(s(80.0));
                let c_h = btn_h - s(4.0);
                let c_y = start_y + s(2.0);
                let tw_c = text.measure_width(&clip_label, 9.5, scale, FontRole::UiRegular);
                let cw = (tw_c + s(20.0)).min(avail);
                fill_rounded_rect(surf, x, c_y, cw, c_h, c_h / 2, tok.card2);
                stroke_rounded_rect(surf, x, c_y, cw, c_h, c_h / 2, bw, tok.border);
                let (ca, cd, _) = text.line_metrics(9.5, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    x + s(10.0),
                    c_y + (c_h - (ca + cd)) / 2 + ca,
                    x + cw - s(8.0),
                    &clip_label,
                    9.5,
                    scale,
                    FontRole::UiRegular,
                    if self.has_clip() { tok.text } else { tok.muted },
                );
            }
        }
    }

    /// Render an interactive Code C full-pill container with label + `modern_ui::draw_toggle_switch`.
    #[allow(clippy::too_many_arguments)]
    fn draw_toggle_pill(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &Palette,
        scale: f32,
        key: &str,
        label: &str,
        on: bool,
        x: i32,
        y: i32,
        h: i32,
    ) -> i32 {
        let s = |v: f32| (v * scale).round() as i32;
        let bw = s(1.0).max(1);
        let focus_bw = s(2.0).max(2);
        let tok = &pal.tok;
        let enabled = self.is_enabled(key);
        let hov = self.hover_key.as_deref() == Some(key) && enabled;
        let sel = self.focus_key == key;

        let sw_w = s(32.0);
        let sw_h = s(18.0);
        let tw = text.measure_width(label, 10.5, scale, FontRole::UiBold);
        let w = s(12.0) + tw + s(8.0) + sw_w + s(6.0);

        let mut bg = if on { tok.accent_soft } else { tok.card };
        let mut bdr = if on { tok.accent } else { tok.border };
        let mut cur_bw = bw;
        if hov {
            bg = if on { mix_rgb(tok.accent_soft, tok.accent, 0.14) } else { tok.hover };
            bdr = tok.accent;
        }
        if sel {
            bdr = tok.accent;
            cur_bw = focus_bw;
        }
        let fg = if enabled { tok.text } else { pal.text_disabled };

        fill_rounded_rect(surf, x, y, w, h, h / 2, bg);
        stroke_rounded_rect(surf, x, y, w, h, h / 2, cur_bw, bdr);
        let (a, d, _) = text.line_metrics(10.5, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            x + s(12.0),
            y + (h - (a + d)) / 2 + a,
            x + s(12.0) + tw + s(4.0),
            label,
            10.5,
            scale,
            FontRole::UiBold,
            fg,
        );
        draw_toggle_switch(
            surf,
            x + w - s(6.0) - sw_w,
            y + (h - sw_h) / 2,
            sw_w,
            sw_h,
            on && enabled,
            tok,
        );
        self.hits.push((key.to_string(), HitRect { x, y, w, h }));
        x + w
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_drawer_btn(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &Palette,
        scale: f32,
        key: &str,
        label: &str,
        x: i32,
        y: i32,
        h: i32,
        checked: bool,
        rec: bool,
        primary: bool,
    ) -> i32 {
        let s = |v: f32| (v * scale).round() as i32;
        let bw = s(1.0).max(1);
        let focus_bw = s(2.0).max(2);
        let tok = &pal.tok;
        let role = if checked || rec || primary {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let tw = text.measure_width(label, 10.5, scale, role);
        let w = (tw + s(24.0)).max(s(44.0));
        let enabled = self.is_enabled(key);
        let hov = self.hover_key.as_deref() == Some(key) && enabled;
        let sel = self.focus_key == key;

        let (mut bg, mut bdr, mut cur_bw, mut fg): (Rgb, Rgb, i32, Rgb) =
            (tok.card, tok.border, bw, if enabled { tok.text } else { pal.text_disabled });
        if primary && enabled {
            bg = tok.accent;
            bdr = tok.accent;
            fg = tok.accent_ink;
        }
        if checked && enabled {
            bg = tok.accent;
            bdr = tok.accent;
            fg = tok.accent_ink;
        }
        if rec && enabled {
            bg = tok.danger;
            bdr = tok.danger;
            fg = (255, 255, 255);
        }
        if hov {
            if rec {
                bg = mix_rgb(tok.danger, (255, 255, 255), 0.14);
                bdr = tok.danger;
            } else if checked || primary {
                bg = mix_rgb(tok.accent, (255, 255, 255), 0.14);
                bdr = tok.accent;
            } else {
                bg = tok.hover;
                bdr = tok.accent;
            }
        }
        if sel {
            bdr = tok.accent;
            cur_bw = focus_bw;
        }
        if !enabled {
            bg = tok.card2;
            bdr = if sel { tok.accent } else { tok.border };
            fg = pal.text_disabled;
        }

        fill_rounded_rect(surf, x, y, w, h, h / 2, bg);
        stroke_rounded_rect(surf, x, y, w, h, h / 2, cur_bw, bdr);
        draw::draw_text_centered(surf, text, x, y, w, h, label, 10.5, scale, role, fg);
        self.hits.push((key.to_string(), HitRect { x, y, w, h }));
        x + w
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_keycap(
        &self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &Palette,
        scale: f32,
        txt: &str,
        x: i32,
        y: i32,
        h: i32,
    ) -> i32 {
        if txt.is_empty() {
            return x;
        }
        let s = |v: f32| (v * scale).round() as i32;
        let bw = s(1.0).max(1);
        let tok = &pal.tok;
        let kh = (h - s(6.0)).max(s(18.0));
        let ky = y + (h - kh) / 2;
        let tw = text.measure_width(txt, 8.5, scale, FontRole::UiRegular);
        let w = tw + s(14.0);
        fill_rounded_rect(surf, x, ky, w, kh, kh / 2, tok.card2);
        stroke_rounded_rect(surf, x, ky, w, kh, kh / 2, bw, tok.border);
        draw::draw_text_centered(
            surf,
            text,
            x,
            ky,
            w,
            kh,
            txt,
            8.5,
            scale,
            FontRole::UiRegular,
            tok.muted,
        );
        x + w
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_hint_label(
        &self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &Palette,
        scale: f32,
        txt: &str,
        x: i32,
        y: i32,
        h: i32,
    ) -> i32 {
        let tw = text.measure_width(txt, 10.0, scale, FontRole::UiBold);
        let (a, d, _) = text.line_metrics(10.0, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            x,
            y + (h - (a + d)) / 2 + a,
            x + tw + 8,
            txt,
            10.0,
            scale,
            FontRole::UiBold,
            pal.tok.muted,
        );
        x + tw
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
            "hud_preset": self.cfg.hud_preset,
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
