//! Full Multi-Page C6 — Titanium Neon Overlay Settings Window (`settingswin.py` parity)
//! + Interactive HUD Live Preview (`hudpreview.py` parity).
//!
//! 6 Settings pages:
//!   0. Capture  — Resolution, FPS, Quality, Bitrate, Encoder/Codec, Backend, Container,
//!      Replay Buffer Length, Capture Cursor.
//!   1. Audio    — Desktop Audio, Microphone, Separate Tracks, Mic Gain dB, Desktop & Mic
//!      source selectors (via PipeWire/PulseAudio `pactl`), Replay Mic mode.
//!   2. HUD      — Corner Position, Preset, Metrics Toggles, Font Scale, Opacity, Layout,
//!      Outline, Compact, and **Live Preview** button!
//!   3. Hotkeys  — Global Hotkeys toggle + interactive click-to-rebind for every shortcut
//!      + Reset Defaults.
//!   4. Storage  — Output Folder presets, Max Disk Quota (GB), Min Free Space (GB),
//!      Auto-Cleanup Days, Replay Mode & Replay at Sign-In.
//!   5. Privacy  — Desktop Capture toggle, Show Cursor, Status Dot corner, Panel Corner,
//!      GPU Stats in Panel.

use std::collections::BTreeSet;
use std::os::fd::AsRawFd;
use std::process::Command;
use std::time::{Duration, Instant};

use nfua_common_rs::i18n;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::modern_ui::{
    draw_card, draw_toggle_switch, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    create_popup_window, detect_scale_strict, PhysicalKeys, ShmSurface, XK_ESCAPE,
};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::{self, FontSmoothing, ThemeTarget};
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::x11::KeyboardGrabGuard;
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ConfigureWindowAux, ConnectionExt, EventMask, InputFocus, StackMode,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::bench;
use crate::capture;
use crate::corner::{self, CornerHudState};
use crate::draw;
use crate::gpu::{self, SysSampler};
use crate::hotkeys::{self, keybut_to_mods};
use crate::settings::{self, hotkey_default, hotkey_help, BenchSettings, OverlaySettings, HOTKEY_ACTIONS};
use crate::theme::Palette;

const XK_BACKSPACE: u32 = 0xff08;

const RESOLUTIONS: &[&str] = &["native", "2160", "1440", "1080", "720"];
const FPS_OPTS: &[&str] = &["30", "60", "120", "160"];
const QUALITIES: &[&str] = &["low", "balanced", "high", "custom"];
const CODECS: &[&str] = &["hevc", "h264", "av1"];
const BACKENDS: &[&str] = &["auto", "gsr", "ffmpeg"];
const CONTAINERS: &[&str] = &["mkv", "mp4"];
const REPLAY_LENGTHS: &[i64] = &[30, 60, 120, 300, 600, 1200];
const REPLAY_FPS: &[i64] = &[30, 60, 120];
const REPLAY_QUALITIES: &[&str] = &["medium", "high", "very_high"];
const REPLAY_MIC_MODES: &[&str] = &["game", "always", "never"];
const REPLAY_MODES: &[&str] = &["game", "always"];
const HUD_POSITIONS: &[&str] = &[
    "top-left",
    "top-center",
    "top-right",
    "bottom-left",
    "bottom-right",
];
const HUD_PRESETS: &[&str] = &["minimal", "pro", "detailed", "custom"];
const HUD_BACKDROPS: &[&str] = &["transparent", "card"];
const FPS_CAPS: &[i32] = &[0, 60, 120, 141, 144, 157, 160, 240];
const VSYNC_MODES: &[&str] = &["game", "off", "on"];
const HUD_SCALES: &[i64] = &[75, 100, 125, 150, 200];
const HUD_LAYOUTS: &[&str] = &["vertical", "horizontal"];
const DOT_CORNERS: &[&str] = &["top-right", "top-left", "bottom-right", "bottom-left", "off"];
const PANEL_CORNERS: &[&str] = &["top", "left", "right"];
const MIN_FREE_OPTS: &[i64] = &[0, 2, 5, 10, 25, 50];
const MAX_DISK_OPTS: &[i64] = &[0, 20, 50, 100, 250, 500];
const CLEANUP_OPTS: &[i64] = &[0, 7, 14, 30, 90];
const FOLDER_PRESETS: &[&str] = &["", "~/Videos/Clips", "~/Videos/Captures"];

const HUD_METRIC_ITEMS: &[(&str, &str)] = &[
    ("fps", "FPS"),
    ("avg", "Avg FPS"),
    ("low1", "1% Low"),
    ("low01", "0.1% Low"),
    ("frametime", "Frametime"),
    ("frame_graph", "Graph"),
    ("gpu_load", "GPU Load"),
    ("gpu_temp", "GPU Temp"),
    ("gpu_power", "GPU Power"),
    ("vram", "VRAM"),
    ("throttling", "Throttle"),
    ("cpu_load", "CPU Load"),
    ("cpu_temp", "CPU Temp"),
    ("ram", "RAM"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsPage {
    Capture = 0,
    Audio = 1,
    Hud = 2,
    Hotkeys = 3,
    Storage = 4,
    Privacy = 5,
}

impl SettingsPage {
    pub const ALL: [Self; 6] = [
        Self::Capture,
        Self::Audio,
        Self::Hud,
        Self::Hotkeys,
        Self::Storage,
        Self::Privacy,
    ];

    pub fn label(self) -> &'static str {
        i18n::tr(match self {
            Self::Capture => "Capture",
            Self::Audio => "Audio",
            Self::Hud => "Perf & HUD",
            Self::Hotkeys => "Hotkeys",
            Self::Storage => "Storage",
            Self::Privacy => "Privacy",
        })
    }

    pub fn from_name(name: Option<&str>) -> Self {
        match name.unwrap_or("").trim().to_ascii_lowercase().as_str() {
            "audio" | "sound" | "mic" => Self::Audio,
            "hud" | "fps" | "perf" | "performance" => Self::Hud,
            "hotkeys" | "keys" | "shortcuts" => Self::Hotkeys,
            "storage" | "folder" | "files" => Self::Storage,
            "privacy" | "desktop" => Self::Privacy,
            _ => Self::Capture,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct HitRect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl HitRect {
    fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SetAction {
    Nav(SettingsPage),
    ToggleBool(&'static str),
    CycleStr(&'static str, &'static [&'static str]),
    CycleInt(&'static str, &'static [i64]),
    StepInt(&'static str, i64, i64, i64),
    CycleAudioSource(bool), // true = desktop, false = mic
    ToggleHudItem(&'static str),
    CycleHudMode,
    CycleFpsCap,
    StepFpsCap(i32),
    CycleVsync,
    OpenBenchmarks,
    ToggleBench,
    OpenHudPreview,
    StartRebind(String),
    ResetHotkeys,
}

fn discover_audio_sources(monitors: bool) -> Vec<String> {
    let mut out = vec![String::new()]; // "" = system default
    if let Ok(res) = Command::new("pactl")
        .args(["list", "short", "sources"])
        .output()
    {
        if res.status.success() {
            let txt = String::from_utf8_lossy(&res.stdout);
            for line in txt.lines() {
                if let Some(name) = line.split_whitespace().nth(1) {
                    let is_mon = name.ends_with(".monitor");
                    if is_mon == monitors && !out.iter().any(|x| x == name) {
                        out.push(name.to_string());
                    }
                }
            }
        }
    }
    out
}

pub struct SettingsWinState {
    pub page: SettingsPage,
    pub cfg: OverlaySettings,
    pub bench_cfg: BenchSettings,
    pub bench_running: bool,
    pub readonly: bool,
    pub scroll_y: [i32; 6],
    pub max_scroll: [i32; 6],
    pub vscroll: Option<VScrollbar>,
    pub sb_drag_grab: Option<i32>,
    pub sb_hovered: bool,
    pub rebinding_action: Option<String>,
    pub desktop_sources: Vec<String>,
    pub mic_sources: Vec<String>,
    pub status_msg: String,
    pub launch_preview: bool,
    pub launch_benchmarks: bool,
    hovered: Option<SetAction>,
    hits: Vec<(HitRect, SetAction)>,
}

impl SettingsWinState {
    pub fn new(initial: SettingsPage, readonly: bool) -> Self {
        Self {
            page: initial,
            cfg: OverlaySettings::load(),
            bench_cfg: BenchSettings::load(),
            bench_running: capture::bench_is_running(),
            readonly,
            scroll_y: [0; 6],
            max_scroll: [0; 6],
            vscroll: None,
            sb_drag_grab: None,
            sb_hovered: false,
            rebinding_action: None,
            desktop_sources: discover_audio_sources(true),
            mic_sources: discover_audio_sources(false),
            status_msg: String::new(),
            launch_preview: false,
            launch_benchmarks: false,
            hovered: None,
            hits: Vec::new(),
        }
    }

    fn apply_patch(&mut self, patch: Map<String, Value>, note: &str) {
        if self.readonly {
            self.status_msg = i18n::tr("Read-only inside agent session").to_string();
            return;
        }
        match settings::apply_settings(patch) {
            Ok(()) => {
                self.cfg = OverlaySettings::load();
                self.status_msg = note.to_string();
            }
            Err(e) => self.status_msg = format!("{}: {e}", i18n::tr("Error")),
        }
    }

    fn hit_test(&self, px: i32, py: i32) -> Option<SetAction> {
        for (r, a) in self.hits.iter().rev() {
            if r.contains(px, py) {
                return Some(a.clone());
            }
        }
        None
    }

    fn handle(&mut self, act: SetAction) {
        self.rebinding_action = None;
        match act {
            SetAction::Nav(p) => self.page = p,
            SetAction::ToggleBool(key) => {
                let cur = self.cfg.raw.get(key).and_then(Value::as_bool).unwrap_or(false);
                let mut m = Map::new();
                m.insert(key.into(), json!(!cur));
                self.apply_patch(m, i18n::tr("Saved"));
            }
            SetAction::CycleStr(key, choices) => {
                let cur = self
                    .cfg
                    .raw
                    .get(key)
                    .and_then(Value::as_str)
                    .unwrap_or(choices[0]);
                let idx = choices.iter().position(|&c| c == cur).unwrap_or(0);
                let next = choices[(idx + 1) % choices.len()];
                let mut m = Map::new();
                m.insert(key.into(), json!(next));
                let disp = if next.is_empty() {
                    i18n::tr("Default")
                } else {
                    next
                };
                self.apply_patch(m, &format!("{}: {disp}", i18n::tr("Saved")));
            }
            SetAction::CycleInt(key, choices) => {
                let cur = self
                    .cfg
                    .raw
                    .get(key)
                    .and_then(Value::as_i64)
                    .unwrap_or(choices[0]);
                let idx = choices.iter().position(|&c| c == cur).unwrap_or(0);
                let next = choices[(idx + 1) % choices.len()];
                let mut m = Map::new();
                m.insert(key.into(), json!(next));
                self.apply_patch(m, &format!("{}: {next}", i18n::tr("Saved")));
            }
            SetAction::StepInt(key, delta, lo, hi) => {
                let cur = self.cfg.raw.get(key).and_then(Value::as_i64).unwrap_or(lo);
                let next = (cur + delta).clamp(lo, hi);
                let mut m = Map::new();
                m.insert(key.into(), json!(next));
                if key == "bitrate" {
                    m.insert("quality".into(), json!("custom"));
                }
                self.apply_patch(m, &format!("{}: {next}", i18n::tr("Saved")));
            }
            SetAction::CycleAudioSource(is_desktop) => {
                let (key, cur, list) = if is_desktop {
                    ("desktop_source", self.cfg.desktop_source.as_str(), &self.desktop_sources)
                } else {
                    ("mic_source", self.cfg.mic_source.as_str(), &self.mic_sources)
                };
                if list.is_empty() {
                    return;
                }
                let idx = list.iter().position(|s| s == cur).unwrap_or(0);
                let next = list[(idx + 1) % list.len()].clone();
                let mut m = Map::new();
                m.insert(key.into(), json!(next));
                self.apply_patch(m, i18n::tr("Audio source updated"));
            }
            SetAction::ToggleHudItem(item) => {
                let mut items: BTreeSet<String> = self
                    .cfg
                    .hud_items
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect();
                if items.contains(item) {
                    if items.len() > 1 {
                        items.remove(item);
                    }
                } else {
                    items.insert(item.to_string());
                }
                let ordered: Vec<String> = HUD_METRIC_ITEMS
                    .iter()
                    .map(|&(k, _)| k)
                    .filter(|&k| items.contains(k))
                    .map(str::to_string)
                    .collect();
                let mut m = Map::new();
                m.insert("hud_preset".into(), json!("custom"));
                m.insert("hud_items".into(), json!(ordered.join(",")));
                self.apply_patch(m, i18n::tr("HUD metrics updated"));
            }
            SetAction::CycleHudMode => {
                let (patch, next_mode) = settings::cycle_hud_mode_patch(&self.cfg);
                let mode_tr = i18n::tr(match next_mode {
                    "minimal" => "Minimal",
                    "full" => "Full",
                    _ => "Off",
                });
                self.apply_patch(patch, &format!("{}: {mode_tr}", i18n::tr("Performance HUD")));
            }
            SetAction::CycleFpsCap => {
                if self.readonly {
                    self.status_msg = i18n::tr("Read-only inside agent session").to_string();
                    return;
                }
                let cur = self.bench_cfg.fps_limit;
                let idx = FPS_CAPS.iter().position(|&v| v == cur).unwrap_or(0);
                let next = FPS_CAPS[(idx + 1) % FPS_CAPS.len()];
                self.bench_cfg.fps_limit = next;
                self.bench_cfg.save_and_sync();
                self.status_msg = if next == 0 {
                    i18n::tr("FPS Cap: Off").to_string()
                } else {
                    format!("{} {next} {}", i18n::tr("FPS Cap:"), i18n::tr("FPS"))
                };
            }
            SetAction::StepFpsCap(delta) => {
                if self.readonly {
                    self.status_msg = i18n::tr("Read-only inside agent session").to_string();
                    return;
                }
                let next = (self.bench_cfg.fps_limit + delta).clamp(0, 1000);
                self.bench_cfg.fps_limit = next;
                self.bench_cfg.save_and_sync();
                self.status_msg = if next == 0 {
                    i18n::tr("FPS Cap: Off").to_string()
                } else {
                    format!("{} {next} {}", i18n::tr("FPS Cap:"), i18n::tr("FPS"))
                };
            }
            SetAction::CycleVsync => {
                if self.readonly {
                    self.status_msg = i18n::tr("Read-only inside agent session").to_string();
                    return;
                }
                let idx = VSYNC_MODES
                    .iter()
                    .position(|&m| m == self.bench_cfg.vsync)
                    .unwrap_or(0);
                let next = VSYNC_MODES[(idx + 1) % VSYNC_MODES.len()];
                self.bench_cfg.vsync = next.to_string();
                self.bench_cfg.save_and_sync();
                let next_tr = i18n::tr(match next {
                    "off" => "Off",
                    "on" => "On",
                    _ => "App",
                });
                self.status_msg = format!("{} {next_tr}", i18n::tr("V-Sync:"));
            }
            SetAction::OpenBenchmarks => {
                self.launch_benchmarks = true;
            }
            SetAction::ToggleBench => {
                if self.readonly {
                    self.status_msg = i18n::tr("Read-only inside agent session").to_string();
                    return;
                }
                let (started, label) = capture::toggle_bench_state(&self.bench_cfg, "Desktop");
                self.bench_running = started;
                self.status_msg = if started {
                    format!("{}: {label}", i18n::tr("Benchmark started"))
                } else {
                    format!("{}: {label}", i18n::tr("Benchmark saved"))
                };
            }
            SetAction::OpenHudPreview => {
                self.launch_preview = true;
            }
            SetAction::StartRebind(action) => {
                if self.readonly {
                    self.status_msg = i18n::tr("Read-only inside agent session").to_string();
                } else {
                    self.rebinding_action = Some(action);
                    self.status_msg = i18n::tr(
                        "Press new key combination (Esc cancels, BackSpace clears)",
                    )
                    .to_string();
                }
            }
            SetAction::ResetHotkeys => {
                let mut m = Map::new();
                for &a in HOTKEY_ACTIONS {
                    m.insert(format!("key_{a}"), json!(hotkey_default(a)));
                }
                self.apply_patch(m, i18n::tr("Restored default hotkeys"));
            }
        }
    }

    fn finish_rebind(&mut self, combo: &str) {
        if let Some(action) = self.rebinding_action.take() {
            let title = settings::hotkey_title(&action);
            if let Some(other) = settings::hotkey_conflict(&self.cfg, &action, combo) {
                let other_title = settings::hotkey_title(other);
                self.status_msg = if i18n::current_locale() == "en" {
                    format!("{combo} is already used by {other_title}: not changed")
                } else {
                    format!("{combo} \u{2014} {other_title}")
                };
                return;
            }
            let mut m = Map::new();
            m.insert(format!("key_{action}"), json!(combo));
            let val_lbl = if combo.is_empty() {
                i18n::tr("Unbound")
            } else {
                combo
            };
            self.apply_patch(m, &format!("{title}: {val_lbl}"));
        }
    }

    #[cfg(test)]
    pub(crate) fn hit_count(&self) -> usize {
        self.hits.len()
    }
}

fn draw_btn(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    r: HitRect,
    label: &str,
    state: (bool, bool),
    tok: &ModernTokens,
    scale: f32,
) {
    let (accent, hovered) = state;
    let rad = ModernTokens::radius_px(tok.r_input, r.w, r.h, scale);
    let bw = (1.0 * scale).round().max(1.0) as i32;
    let bg = if accent {
        if hovered {
            mix_rgb(tok.accent, (255, 255, 255), 0.14)
        } else {
            tok.accent
        }
    } else if hovered {
        tok.hover
    } else {
        tok.card2
    };
    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, rad, bg);
    if !accent {
        stroke_rounded_rect(
            surf,
            r.x,
            r.y,
            r.w,
            r.h,
            rad,
            bw,
            if hovered { tok.accent } else { tok.border_strong },
        );
    }
    let fg = if accent { tok.accent_ink } else { tok.text };
    draw::draw_text_centered_fit(
        surf,
        text,
        r.x + 4,
        r.y,
        (r.w - 8).max(2),
        r.h,
        label,
        12.0,
        8.0,
        scale,
        FontRole::UiBold,
        fg,
    );
}

pub fn render_settings_window(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &mut SettingsWinState,
    tok: &ModernTokens,
    scale: f32,
) {
    let s = |v: f32| (v * scale).round() as i32;
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let bw = s(1.0).max(1);
    st.hits.clear();

    surf.clear(tok.canvas);
    let max_nav_tw = SettingsPage::ALL
        .iter()
        .map(|p| text.measure_width(p.label(), 13.0, scale, FontRole::UiBold))
        .max()
        .unwrap_or(0);
    let sb_title = i18n::tr("Overlay Settings");
    let sb_title_tw = text.measure_width(sb_title, 17.0, scale, FontRole::UiBold);
    let sb_w = s(196.0)
        .max(max_nav_tw + s(48.0))
        .max(sb_title_tw + s(32.0))
        .min(s(244.0));
    surf.fill_rect(0, 0, sb_w, h, tok.sidebar);
    surf.fill_rect(sb_w - bw, 0, bw, h, tok.border);

    let (a_h1, _, lh_h1) = text.line_metrics(17.0, scale, FontRole::UiBold);
    draw::draw_text_fit(
        surf,
        text,
        s(16.0),
        s(20.0) + a_h1,
        sb_w - s(14.0),
        sb_title,
        17.0,
        scale,
        FontRole::UiBold,
        tok.text,
    );

    let mut ny = s(68.0);
    let nav_h = s(36.0);
    let nav_r = ModernTokens::radius_px(tok.r_input, sb_w - s(20.0), nav_h, scale);
    let (a_nav, d_nav, _) = text.line_metrics(13.0, scale, FontRole::UiRegular);
    for p in SettingsPage::ALL {
        let r = HitRect {
            x: s(10.0),
            y: ny,
            w: sb_w - s(20.0),
            h: nav_h,
        };
        let active = st.page == p;
        let hov = st.hovered == Some(SetAction::Nav(p));
        if active {
            fill_rounded_rect(surf, r.x, r.y, r.w, r.h, nav_r, tok.accent_soft);
            let bar_w = s(tok.accent_bar_w as f32).max(3);
            fill_rounded_rect(
                surf,
                r.x,
                r.y + s(7.0),
                bar_w,
                r.h - s(14.0),
                bar_w / 2,
                tok.accent,
            );
        } else if hov {
            fill_rounded_rect(surf, r.x, r.y, r.w, r.h, nav_r, tok.hover);
        }
        let plbl = p.label();
        draw::draw_text_fit(
            surf,
            text,
            r.x + s(14.0),
            r.y + (r.h + a_nav - d_nav) / 2,
            r.x + r.w - s(8.0),
            plbl,
            13.0,
            scale,
            if active { FontRole::UiBold } else { FontRole::UiRegular },
            if active { tok.text } else { tok.muted },
        );
        st.hits.push((r, SetAction::Nav(p)));
        ny += nav_h + s(4.0);
    }

    // Content column
    let cx = sb_w + s(24.0);
    let cw = (w - sb_w - s(48.0)).max(s(260.0));
    let scroll = st.scroll_y[st.page as usize];
    let mut cy = s(20.0) - scroll;

    let page_title = st.page.label();
    draw::draw_text_fit(
        surf,
        text,
        cx,
        cy + a_h1,
        cx + cw,
        page_title,
        19.0,
        scale,
        FontRole::UiBold,
        tok.text,
    );
    cy += lh_h1 + s(14.0);

    let (a_body, _, _) = text.line_metrics(12.5, scale, FontRole::UiRegular);
    let (a_dim, _, _) = text.line_metrics(11.0, scale, FontRole::UiRegular);
    let row_h = s(54.0);

    let draw_toggle_row =
        |surf: &mut ShmSurface,
         text: &mut TextEngine,
         hits: &mut Vec<(HitRect, SetAction)>,
         y: &mut i32,
         title: &str,
         desc: &str,
         on: bool,
         key: &'static str| {
            draw_card(surf, cx, *y, cw, row_h, scale, tok);
            let title_tr = i18n::tr_dyn(title);
            let desc_tr = i18n::tr_dyn(desc);
            draw::draw_text_fit(
                surf,
                text,
                cx + s(16.0),
                *y + s(10.0) + a_body,
                cx + cw - s(84.0),
                &title_tr,
                13.0,
                scale,
                FontRole::UiBold,
                tok.text,
            );
            draw::draw_text_fit(
                surf,
                text,
                cx + s(16.0),
                *y + s(30.0) + a_dim,
                cx + cw - s(84.0),
                &desc_tr,
                11.0,
                scale,
                FontRole::UiRegular,
                tok.muted,
            );
            let sw = HitRect {
                x: cx + cw - s(16.0) - s(46.0),
                y: *y + (row_h - s(24.0)) / 2,
                w: s(46.0),
                h: s(24.0),
            };
            draw_toggle_switch(surf, sw.x, sw.y, sw.w, sw.h, on, tok);
            hits.push((sw, SetAction::ToggleBool(key)));
            *y += row_h + s(8.0);
        };

    let draw_cycle_row =
        |surf: &mut ShmSurface,
         text: &mut TextEngine,
         hits: &mut Vec<(HitRect, SetAction)>,
         hovered: &Option<SetAction>,
         y: &mut i32,
         title: &str,
         desc: &str,
         val_lbl: &str,
         act: SetAction| {
            draw_card(surf, cx, *y, cw, row_h, scale, tok);
            let val_w = text.measure_width(val_lbl, 12.0, scale, FontRole::UiBold);
            let btn_w = (val_w + s(24.0)).clamp(s(126.0), s(210.0));
            let text_max = cx + cw - s(24.0) - btn_w;
            let title_tr = i18n::tr_dyn(title);
            let desc_tr = i18n::tr_dyn(desc);
            draw::draw_text_fit(
                surf,
                text,
                cx + s(16.0),
                *y + s(10.0) + a_body,
                text_max,
                &title_tr,
                13.0,
                scale,
                FontRole::UiBold,
                tok.text,
            );
            draw::draw_text_fit(
                surf,
                text,
                cx + s(16.0),
                *y + s(30.0) + a_dim,
                text_max,
                &desc_tr,
                11.0,
                scale,
                FontRole::UiRegular,
                tok.muted,
            );
            let btn = HitRect {
                x: cx + cw - s(16.0) - btn_w,
                y: *y + (row_h - s(30.0)) / 2,
                w: btn_w,
                h: s(30.0),
            };
            let is_hov = hovered.as_ref() == Some(&act);
            draw_btn(surf, text, btn, val_lbl, (false, is_hov), tok, scale);
            hits.push((btn, act));
            *y += row_h + s(8.0);
        };

    let draw_stepper_row =
        |surf: &mut ShmSurface,
         text: &mut TextEngine,
         hits: &mut Vec<(HitRect, SetAction)>,
         hovered: &Option<SetAction>,
         y: &mut i32,
         title: &str,
         desc: &str,
         val_lbl: &str,
         key: &'static str,
         step: i64,
         lo: i64,
         hi: i64| {
            draw_card(surf, cx, *y, cw, row_h, scale, tok);
            let title_tr = i18n::tr_dyn(title);
            let desc_tr = i18n::tr_dyn(desc);
            draw::draw_text_fit(
                surf,
                text,
                cx + s(16.0),
                *y + s(10.0) + a_body,
                cx + cw - s(170.0),
                &title_tr,
                13.0,
                scale,
                FontRole::UiBold,
                tok.text,
            );
            draw::draw_text_fit(
                surf,
                text,
                cx + s(16.0),
                *y + s(30.0) + a_dim,
                cx + cw - s(170.0),
                &desc_tr,
                11.0,
                scale,
                FontRole::UiRegular,
                tok.muted,
            );
            let minus_act = SetAction::StepInt(key, -step, lo, hi);
            let plus_act = SetAction::StepInt(key, step, lo, hi);
            let by = *y + (row_h - s(28.0)) / 2;
            let plus_r = HitRect {
                x: cx + cw - s(16.0) - s(32.0),
                y: by,
                w: s(32.0),
                h: s(28.0),
            };
            let minus_r = HitRect {
                x: plus_r.x - s(112.0),
                y: by,
                w: s(32.0),
                h: s(28.0),
            };
            draw_btn(
                surf,
                text,
                minus_r,
                "-",
                (false, hovered.as_ref() == Some(&minus_act)),
                tok,
                scale,
            );
            let vw = text.layout_line(val_lbl, 12.0, scale, FontRole::UiBold).width_phys;
            surf.draw_text(
                text,
                minus_r.x + minus_r.w + (s(80.0) - vw) / 2,
                *y + s(19.0) + a_body,
                plus_r.x - s(4.0),
                val_lbl,
                12.0,
                scale,
                FontRole::UiBold,
                tok.accent,
            );
            draw_btn(
                surf,
                text,
                plus_r,
                "+",
                (false, hovered.as_ref() == Some(&plus_act)),
                tok,
                scale,
            );
            hits.push((minus_r, minus_act));
            hits.push((plus_r, plus_act));
            *y += row_h + s(8.0);
        };

    match st.page {
        SettingsPage::Capture => {
            let res_lbl = if st.cfg.resolution == "native" {
                i18n::tr("Native").to_string()
            } else {
                format!("{}p", st.cfg.resolution)
            };
            draw_cycle_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "Resolution",
                "Output capture height (Native uses display resolution).",
                &res_lbl,
                SetAction::CycleStr("resolution", RESOLUTIONS),
            );
            draw_cycle_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "Frame Rate (FPS)",
                "Video capture refresh rate for recordings.",
                &format!("{} {}", st.cfg.fps, i18n::tr("FPS")),
                SetAction::CycleStr("fps", FPS_OPTS),
            );
            let q_lbl = i18n::tr(match st.cfg.quality.as_str() {
                "low" => "Low",
                "balanced" => "Balanced",
                "high" => "High",
                _ => "Custom",
            });
            draw_cycle_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "Quality Preset",
                "Low 20, Balanced 35, High 60 Mbit/s, or Custom.",
                q_lbl,
                SetAction::CycleStr("quality", QUALITIES),
            );
            draw_stepper_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "Bitrate",
                "Video target bitrate in Mbit/s (switches quality to Custom).",
                &format!("{} {}", st.cfg.bitrate_now(), i18n::tr("Mbps")),
                "bitrate",
                5,
                5,
                200,
            );
            draw_cycle_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "Encoder / Codec",
                "Hardware video encoder codec (HEVC / H.264 / AV1).",
                &st.cfg.codec.to_uppercase(),
                SetAction::CycleStr("codec", CODECS),
            );
            let bk_lbl = match st.cfg.backend.as_str() {
                "auto" => i18n::tr("Auto"),
                "gsr" => "GSR",
                _ => "FFmpeg",
            };
            draw_cycle_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "Capture Backend",
                "Auto uses GPU Screen Recorder when installed, else FFmpeg.",
                bk_lbl,
                SetAction::CycleStr("backend", BACKENDS),
            );
            let rlen_lbl = settings::format_length_text(st.cfg.replay_seconds);
            draw_cycle_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "Instant Replay Buffer Length",
                "Rolling in-memory replay clip duration.",
                &rlen_lbl,
                SetAction::CycleInt("replay.seconds", REPLAY_LENGTHS),
            );
            draw_cycle_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "Instant Replay Frame Rate",
                "Frames per second of the replay buffer.",
                &format!("{} {}", st.cfg.replay.fps, i18n::tr("FPS")),
                SetAction::CycleInt("replay.fps", REPLAY_FPS),
            );
            let rq_lbl = i18n::tr(match st.cfg.replay.quality.as_str() {
                "medium" => "Medium",
                "high" => "High",
                _ => "Very high",
            });
            draw_cycle_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "Instant Replay Quality",
                "Picture quality of the replay buffer, encoded on the graphics card.",
                rq_lbl,
                SetAction::CycleStr("replay.quality", REPLAY_QUALITIES),
            );
            draw_cycle_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "Container Format",
                "MKV is crash-safe; MP4 maximizes editor compatibility.",
                &st.cfg.container.to_uppercase(),
                SetAction::CycleStr("container", CONTAINERS),
            );
        }

        SettingsPage::Audio => {
            draw_toggle_row(
                surf,
                text,
                &mut st.hits,
                &mut cy,
                "Capture Desktop Audio",
                "Record game and system audio track.",
                st.cfg.desktop_audio,
                "desktop_audio",
            );
            draw_toggle_row(
                surf,
                text,
                &mut st.hits,
                &mut cy,
                "Capture Microphone",
                "Include microphone audio in recordings and replays.",
                st.cfg.mic,
                "mic",
            );
            draw_toggle_row(
                surf,
                text,
                &mut st.hits,
                &mut cy,
                "Separate Audio Tracks",
                "Write desktop sound and microphone onto distinct tracks for editing.",
                st.cfg.separate_tracks,
                "separate_tracks",
            );
            draw_stepper_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "Microphone Boost",
                "Extra microphone gain in dB inside the overlay mix.",
                &format!("+{} dB", st.cfg.mic_gain_db),
                "mic_gain_db",
                2,
                0,
                20,
            );
            let ds_lbl = if st.cfg.desktop_source.is_empty() {
                i18n::tr("System Default").to_string()
            } else {
                st.cfg.desktop_source.chars().take(16).collect()
            };
            draw_cycle_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "Desktop Audio Source",
                "PipeWire / PulseAudio monitor device for desktop sound.",
                &ds_lbl,
                SetAction::CycleAudioSource(true),
            );
            let ms_lbl = if st.cfg.mic_source.is_empty() {
                i18n::tr("System Default").to_string()
            } else {
                st.cfg.mic_source.chars().take(16).collect()
            };
            draw_cycle_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "Microphone Source",
                "PipeWire / PulseAudio input device for voice.",
                &ms_lbl,
                SetAction::CycleAudioSource(false),
            );
            let rmic_lbl = i18n::tr(match st.cfg.replay_mic.as_str() {
                "always" => "Always",
                "never" => "Never",
                _ => "Game",
            });
            draw_cycle_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "Instant Replay Microphone",
                "When to record mic inside the rolling replay buffer.",
                rmic_lbl,
                SetAction::CycleStr("replay_mic", REPLAY_MIC_MODES),
            );
        }

        SettingsPage::Hud => {
            // Live Preview CTA card
            let pv_h = s(58.0);
            draw_card(surf, cx, cy, cw, pv_h, scale, tok);
            let pv_lbl = i18n::tr("Live Preview");
            let pv_w = (text.measure_width(pv_lbl, 12.0, scale, FontRole::UiBold) + s(24.0)).max(s(132.0));
            let pv_tmax = cx + cw - s(24.0) - pv_w;
            let pv_title = i18n::tr("Interactive HUD Live Preview");
            let pv_desc = i18n::tr("Preview live HUD styling & jump between screen corners.");
            draw::draw_text_fit(
                surf,
                text,
                cx + s(16.0),
                cy + s(11.0) + a_body,
                pv_tmax,
                pv_title,
                13.5,
                scale,
                FontRole::UiBold,
                tok.text,
            );
            draw::draw_text_fit(
                surf,
                text,
                cx + s(16.0),
                cy + s(32.0) + a_dim,
                pv_tmax,
                pv_desc,
                11.0,
                scale,
                FontRole::UiRegular,
                tok.muted,
            );
            let pv_btn = HitRect {
                x: cx + cw - s(16.0) - pv_w,
                y: cy + (pv_h - s(32.0)) / 2,
                w: pv_w,
                h: s(32.0),
            };
            draw_btn(
                surf,
                text,
                pv_btn,
                pv_lbl,
                (true, st.hovered == Some(SetAction::OpenHudPreview)),
                tok,
                scale,
            );
            st.hits.push((pv_btn, SetAction::OpenHudPreview));
            cy += pv_h + s(10.0);

            let mode_lbl = i18n::tr(match settings::hud_mode_of(&st.cfg) {
                "minimal" => "Minimal",
                "full" => "Full",
                _ => "Off",
            });
            draw_cycle_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "In-Game Performance HUD (Alt+R)",
                "Cycle live MangoHud display: Off, Minimal, or Full.",
                mode_lbl,
                SetAction::CycleHudMode,
            );

            let cap_lbl = if st.bench_cfg.fps_limit <= 0 {
                i18n::tr("Off").to_string()
            } else {
                format!("{} {}", st.bench_cfg.fps_limit, i18n::tr("FPS"))
            };
            draw_cycle_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "FPS Cap Preset",
                "MangoHud frame rate cap applied live to games (0 = Off).",
                &cap_lbl,
                SetAction::CycleFpsCap,
            );
            {
                draw_card(surf, cx, cy, cw, row_h, scale, tok);
                let fc_title = i18n::tr("Fine FPS Cap");
                let fc_desc = i18n::tr("Adjust custom frame limit in 5 FPS increments.");
                draw::draw_text_fit(
                    surf,
                    text,
                    cx + s(16.0),
                    cy + s(10.0) + a_body,
                    cx + cw - s(170.0),
                    fc_title,
                    13.0,
                    scale,
                    FontRole::UiBold,
                    tok.text,
                );
                draw::draw_text_fit(
                    surf,
                    text,
                    cx + s(16.0),
                    cy + s(30.0) + a_dim,
                    cx + cw - s(170.0),
                    fc_desc,
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    tok.muted,
                );
                let minus_act = SetAction::StepFpsCap(-5);
                let plus_act = SetAction::StepFpsCap(5);
                let by = cy + (row_h - s(28.0)) / 2;
                let plus_r = HitRect {
                    x: cx + cw - s(16.0) - s(32.0),
                    y: by,
                    w: s(32.0),
                    h: s(28.0),
                };
                let minus_r = HitRect {
                    x: plus_r.x - s(112.0),
                    y: by,
                    w: s(32.0),
                    h: s(28.0),
                };
                draw_btn(
                    surf,
                    text,
                    minus_r,
                    "-",
                    (false, st.hovered.as_ref() == Some(&minus_act)),
                    tok,
                    scale,
                );
                let vw = text.layout_line(&cap_lbl, 12.0, scale, FontRole::UiBold).width_phys;
                surf.draw_text(
                    text,
                    minus_r.x + minus_r.w + (s(80.0) - vw) / 2,
                    cy + s(19.0) + a_body,
                    plus_r.x - s(4.0),
                    &cap_lbl,
                    12.0,
                    scale,
                    FontRole::UiBold,
                    tok.accent,
                );
                draw_btn(
                    surf,
                    text,
                    plus_r,
                    "+",
                    (false, st.hovered.as_ref() == Some(&plus_act)),
                    tok,
                    scale,
                );
                st.hits.push((minus_r, minus_act));
                st.hits.push((plus_r, plus_act));
                cy += row_h + s(8.0);
            }

            let vs_lbl = i18n::tr(match st.bench_cfg.vsync.as_str() {
                "off" => "Off",
                "on" => "On",
                _ => "App",
            });
            draw_cycle_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "V-Sync Override",
                "Control Vulkan/GL vertical sync via MangoHud (App, Off, On).",
                vs_lbl,
                SetAction::CycleVsync,
            );

            // Benchmarks CTA card
            {
                let b_h = s(58.0);
                draw_card(surf, cx, cy, cw, b_h, scale, tok);
                let res_lbl = i18n::tr("Results");
                let tog_lbl = i18n::tr(if st.bench_running { "Stop Bench" } else { "Start Bench" });
                let res_w = (text.measure_width(res_lbl, 12.0, scale, FontRole::UiBold) + s(22.0)).max(s(114.0));
                let tog_w = (text.measure_width(tog_lbl, 12.0, scale, FontRole::UiBold) + s(22.0)).max(s(114.0));
                let res_btn = HitRect {
                    x: cx + cw - s(16.0) - res_w,
                    y: cy + (b_h - s(32.0)) / 2,
                    w: res_w,
                    h: s(32.0),
                };
                let tog_btn = HitRect {
                    x: res_btn.x - s(8.0) - tog_w,
                    y: res_btn.y,
                    w: tog_w,
                    h: s(32.0),
                };
                let b_tmax = tog_btn.x - s(12.0);
                let b_title = i18n::tr("Benchmarks & Frame Logs");
                let b_desc = i18n::tr("Analyze MangoHud CSV runs (Avg, 1% low) or toggle capture.");
                draw::draw_text_fit(
                    surf,
                    text,
                    cx + s(16.0),
                    cy + s(11.0) + a_body,
                    b_tmax,
                    b_title,
                    13.5,
                    scale,
                    FontRole::UiBold,
                    tok.text,
                );
                draw::draw_text_fit(
                    surf,
                    text,
                    cx + s(16.0),
                    cy + s(32.0) + a_dim,
                    b_tmax,
                    b_desc,
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    tok.muted,
                );
                draw_btn(
                    surf,
                    text,
                    tog_btn,
                    tog_lbl,
                    (st.bench_running, st.hovered == Some(SetAction::ToggleBench)),
                    tok,
                    scale,
                );
                draw_btn(
                    surf,
                    text,
                    res_btn,
                    res_lbl,
                    (false, st.hovered == Some(SetAction::OpenBenchmarks)),
                    tok,
                    scale,
                );
                st.hits.push((tog_btn, SetAction::ToggleBench));
                st.hits.push((res_btn, SetAction::OpenBenchmarks));
                cy += b_h + s(10.0);
            }

            draw_cycle_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "HUD Corner Position",
                "Screen corner where the Performance HUD sits.",
                &st.cfg.hud_position,
                SetAction::CycleStr("hud_position", HUD_POSITIONS),
            );
            let hp_lbl = i18n::tr(match st.cfg.hud_preset.as_str() {
                "minimal" => "Minimal",
                "pro" => "Pro",
                "detailed" => "Detailed",
                _ => "Custom",
            });
            draw_cycle_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "HUD Preset",
                "Minimal, Pro, Detailed, or Custom metrics set.",
                hp_lbl,
                SetAction::CycleStr("hud_preset", HUD_PRESETS),
            );
            draw_cycle_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "Font Scale",
                "Performance overlay text & graph scaling percentage.",
                &format!("{}%", st.cfg.hud_scale),
                SetAction::CycleInt("hud_scale", HUD_SCALES),
            );
            let bd_lbl = i18n::tr(if st.cfg.is_transparent_backdrop() {
                "Transparent"
            } else {
                "Solid Card"
            });
            draw_cycle_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "HUD Backdrop",
                "Transparent (floating letters only) or Solid Card.",
                bd_lbl,
                SetAction::CycleStr("hud_backdrop", HUD_BACKDROPS),
            );
            draw_stepper_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "Background Opacity",
                "HUD backdrop darkness (0% transparent to 100% opaque).",
                &format!("{}%", st.cfg.hud_opacity),
                "hud_opacity",
                10,
                0,
                100,
            );
            draw_cycle_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "Layout Orientation",
                "Vertical corner block or horizontal top bar.",
                &st.cfg.hud_layout,
                SetAction::CycleStr("hud_layout", HUD_LAYOUTS),
            );
            draw_toggle_row(
                surf,
                text,
                &mut st.hits,
                &mut cy,
                "Compact HUD Rows",
                "Tighter row spacing and short metric labels.",
                st.cfg.hud_compact,
                "hud_compact",
            );

            // Metrics Toggle Chips Grid
            let active_set: BTreeSet<&str> = st
                .cfg
                .hud_items
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            let mt_lbl = i18n::tr("Metrics Toggles (click to include/exclude in Custom HUD):");
            draw::draw_text_fit(
                surf,
                text,
                cx,
                cy + s(4.0) + a_dim,
                cx + cw,
                mt_lbl,
                11.5,
                scale,
                FontRole::UiBold,
                tok.muted,
            );
            cy += s(24.0);
            let cols = 4;
            let gap = s(8.0);
            let chip_w = (cw - gap * (cols - 1)) / cols;
            let chip_h = s(32.0);
            for (idx, &(item_id, item_lbl)) in HUD_METRIC_ITEMS.iter().enumerate() {
                let col = (idx as i32) % cols;
                let row = (idx as i32) / cols;
                let r = HitRect {
                    x: cx + col * (chip_w + gap),
                    y: cy + row * (chip_h + gap),
                    w: chip_w,
                    h: chip_h,
                };
                let is_on = active_set.contains(item_id);
                let act = SetAction::ToggleHudItem(item_id);
                let item_tr = i18n::tr(item_lbl);
                draw_btn(
                    surf,
                    text,
                    r,
                    item_tr,
                    (is_on, st.hovered == Some(act.clone())),
                    tok,
                    scale,
                );
                st.hits.push((r, act));
            }
            let rows = ((HUD_METRIC_ITEMS.len() as i32) + cols - 1) / cols;
            cy += rows * (chip_h + gap) + s(8.0);
        }

        SettingsPage::Hotkeys => {
            draw_toggle_row(
                surf,
                text,
                &mut st.hits,
                &mut cy,
                "Enable Global X11 Hotkeys",
                "Listen for overlay shortcuts over fullscreen games via XI2 + XGrabKey.",
                st.cfg.hotkeys_enabled,
                "hotkeys_enabled",
            );

            for &action in HOTKEY_ACTIONS {
                draw_card(surf, cx, cy, cw, row_h, scale, tok);
                let is_rebind = st.rebinding_action.as_deref() == Some(action);
                let cur_key = st.cfg.key_for(action);
                let lbl = if is_rebind {
                    i18n::tr("Press keys...").to_string()
                } else if cur_key.is_empty() {
                    i18n::tr("Unbound").to_string()
                } else {
                    cur_key
                };
                let btn_w = (text.measure_width(&lbl, 12.0, scale, FontRole::UiBold) + s(24.0))
                    .clamp(s(142.0), s(210.0));
                let tmax = cx + cw - s(24.0) - btn_w;
                let htitle = settings::hotkey_title(action);
                let hhelp = hotkey_help(action);
                draw::draw_text_fit(
                    surf,
                    text,
                    cx + s(16.0),
                    cy + s(10.0) + a_body,
                    tmax,
                    htitle,
                    13.0,
                    scale,
                    FontRole::UiBold,
                    tok.text,
                );
                draw::draw_text_fit(
                    surf,
                    text,
                    cx + s(16.0),
                    cy + s(30.0) + a_dim,
                    tmax,
                    hhelp,
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    tok.muted,
                );
                let btn = HitRect {
                    x: cx + cw - s(16.0) - btn_w,
                    y: cy + (row_h - s(30.0)) / 2,
                    w: btn_w,
                    h: s(30.0),
                };
                let act = SetAction::StartRebind(action.to_string());
                draw_btn(
                    surf,
                    text,
                    btn,
                    &lbl,
                    (is_rebind, st.hovered == Some(act.clone())),
                    tok,
                    scale,
                );
                st.hits.push((btn, act));
                cy += row_h + s(6.0);
            }

            let rst_lbl = i18n::tr("Reset Defaults");
            let rst_w = (text.measure_width(rst_lbl, 12.0, scale, FontRole::UiBold) + s(28.0)).max(s(156.0));
            let rst = HitRect {
                x: cx,
                y: cy + s(6.0),
                w: rst_w,
                h: s(34.0),
            };
            draw_btn(
                surf,
                text,
                rst,
                rst_lbl,
                (false, st.hovered == Some(SetAction::ResetHotkeys)),
                tok,
                scale,
            );
            st.hits.push((rst, SetAction::ResetHotkeys));
            cy += s(48.0);
        }

        SettingsPage::Storage => {
            let folder_lbl = if st.cfg.folder.is_empty() {
                "~/Videos".to_string()
            } else {
                st.cfg.folder.clone()
            };
            draw_cycle_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "Clips Output Folder",
                "Destination directory for saved replays, recordings, and screenshots.",
                &folder_lbl,
                SetAction::CycleStr("folder", FOLDER_PRESETS),
            );
            let q_lbl = if st.cfg.max_disk_gb <= 0 {
                i18n::tr("Unlimited").to_string()
            } else {
                format!("{} GB", st.cfg.max_disk_gb)
            };
            draw_cycle_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "Max Disk Quota",
                "Cap total space used by clips folder (0 = unlimited).",
                &q_lbl,
                SetAction::CycleInt("max_disk_gb", MAX_DISK_OPTS),
            );
            draw_cycle_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "Minimum Free Disk Space",
                "Automatically stops recording if free disk space drops below limit.",
                &format!("{} GB", st.cfg.min_free_gb),
                SetAction::CycleInt("min_free_gb", MIN_FREE_OPTS),
            );
            let cl_lbl = if st.cfg.cleanup_days <= 0 {
                i18n::tr("Never").to_string()
            } else if i18n::current_locale() == "en" {
                format!("{} days", st.cfg.cleanup_days)
            } else {
                format!("{} {}", st.cfg.cleanup_days, i18n::tr("Days"))
            };
            draw_cycle_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "Auto-Cleanup Old Clips",
                "Move clips older than N days to Trash automatically.",
                &cl_lbl,
                SetAction::CycleInt("cleanup_days", CLEANUP_OPTS),
            );
            let rm_lbl = i18n::tr(if st.cfg.replay_mode == "always" {
                "Always"
            } else {
                "Game"
            });
            draw_cycle_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "Instant Replay Run Mode",
                "Keep replay buffer active only in games or always.",
                rm_lbl,
                SetAction::CycleStr("replay_mode", REPLAY_MODES),
            );
            draw_toggle_row(
                surf,
                text,
                &mut st.hits,
                &mut cy,
                "Start Instant Replay at Sign-In",
                "Automatically enable instant replay when logging in.",
                st.cfg.replay.enabled,
                "replay.enabled",
            );
        }

        SettingsPage::Privacy => {
            draw_toggle_row(
                surf,
                text,
                &mut st.hits,
                &mut cy,
                "Allow Desktop Capture",
                "Allow recording & instant replay outside fullscreen games.",
                st.cfg.desktop_capture,
                "desktop_capture",
            );
            draw_toggle_row(
                surf,
                text,
                &mut st.hits,
                &mut cy,
                "Show Mouse Cursor in Capture",
                "Include pointer cursor inside recorded clips & replays.",
                st.cfg.cursor,
                "cursor",
            );
            let dot_lbl = if st.cfg.dot == "off" {
                i18n::tr("Off")
            } else {
                st.cfg.dot.as_str()
            };
            draw_cycle_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "Recording Status Dot Corner",
                "Corner indicator shown while replay or recording is active.",
                dot_lbl,
                SetAction::CycleStr("dot", DOT_CORNERS),
            );
            let pc_lbl = i18n::tr(match st.cfg.panel_corner.as_str() {
                "left" => "Left",
                "right" => "Right",
                _ => "Top",
            });
            let panel_key = st.cfg.key_for("panel");
            let panel_anchor_desc = if panel_key.trim().is_empty() {
                "Screen edge where the overlay panel opens.".to_string()
            } else {
                format!("Screen edge where {} overlay panel opens.", panel_key)
            };
            let gpu_stats_desc = if panel_key.trim().is_empty() {
                "Display GPU load, temperature, and VRAM in the overlay bar.".to_string()
            } else {
                format!("Display GPU load, temperature, and VRAM in the {} bar.", panel_key)
            };
            draw_cycle_row(
                surf,
                text,
                &mut st.hits,
                &st.hovered,
                &mut cy,
                "Overlay Panel Anchor",
                &panel_anchor_desc,
                pc_lbl,
                SetAction::CycleStr("panel_corner", PANEL_CORNERS),
            );
            draw_toggle_row(
                surf,
                text,
                &mut st.hits,
                &mut cy,
                "Show Live GPU Telemetry in Panel",
                &gpu_stats_desc,
                st.cfg.gpu_stats,
                "gpu_stats",
            );
        }
    }

    if !st.status_msg.is_empty() {
        surf.draw_text(
            text,
            cx,
            cy + s(4.0) + a_dim,
            cx + cw,
            &st.status_msg,
            11.0,
            scale,
            FontRole::UiBold,
            tok.accent,
        );
        cy += s(24.0);
    }

    let content_end = cy + scroll + s(24.0);
    st.max_scroll[st.page as usize] = (content_end - h).max(0);
    let sy = &mut st.scroll_y[st.page as usize];
    *sy = (*sy).clamp(0, st.max_scroll[st.page as usize]);
    let cur_sy = *sy;
    let sb_w = s(6.0).max(4);
    let sb_pad = s(6.0);
    st.vscroll = VScrollbar::compute(
        w - sb_w - s(4.0),
        sb_pad,
        sb_w,
        (h - sb_pad * 2).max(1),
        h,
        content_end,
        cur_sy,
        s(28.0).max(16),
        (14.0 * scale).round() as i32,
    );
    if let Some(sb) = st.vscroll {
        let dragging = st.sb_drag_grab.is_some();
        if dragging || st.sb_hovered {
            let tr_col = mix_rgb(tok.canvas, tok.border_strong, 0.25);
            fill_rounded_rect(surf, sb.track_x, sb.track_y, sb.track_w, sb.track_h, sb.track_w / 2, tr_col);
        }
        let col = if dragging {
            tok.accent
        } else if st.sb_hovered {
            mix_rgb(tok.border_strong, tok.accent, 0.5)
        } else {
            tok.border_strong
        };
        fill_rounded_rect(surf, sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h, sb.track_w / 2, col);
    }
}

/// Open the interactive HUD Live Preview floating window (`hudpreview.py` parity).
/// Shows the live Performance HUD at its active corner with 5 clickable corner buttons (`TL..BR`)
/// and live GPU/CPU telemetry updates.
pub fn open_hud_preview_window(dry_run: bool) -> i32 {
    i18n::reload_active_locale();
    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(_) => return 1,
    };
    let screen = &conn.setup().roots[screen_num];
    let scr_w = i32::from(screen.width_in_pixels);
    let scr_h = i32::from(screen.height_in_pixels);
    let depth = screen.root_depth;
    let scale = detect_scale_strict(Some(&conn), screen_num);
    let Some(mut text_eng) = TextEngine::new(None) else {
        return 1;
    };
    let th = theme::current_theme();
    text_eng.set_mode(match th.font_smoothing {
        FontSmoothing::Off => TextMode::HardPixel,
        FontSmoothing::On => TextMode::Smooth,
    });
    let tok = ModernTokens::from_mode_accent(false, &th.accent);
    let pal = Palette::from_tokens(tok);

    let mut cfg = OverlaySettings::load();
    let readonly = settings::readonly_reason(dry_run).is_some();
    let mut sys = SysSampler::new();
    let mut hud_st = CornerHudState::new(160.0);
    let mut gpu_now = gpu::probe_gpu();
    let s = |v: f32| (v * scale).round() as i32;
    let bar_h = s(36.0);

    let compute_geom = |cfg: &OverlaySettings| -> (i32, i32, u32, u32) {
        let (hw, hh) = corner::measure_corner_hud(cfg, scale);
        let tw = hw.max(s(260.0) as u32);
        let th_px = hh + bar_h as u32 + s(6.0) as u32;
        let (x, y) = corner::place_corner_hud(cfg, (0, 0, scr_w, scr_h), (tw as i32, th_px as i32), scale);
        (x, y, tw, th_px)
    };

    let (mut wx, mut wy, mut ww, mut wh) = compute_geom(&cfg);
    let Ok((win, gc)) = create_popup_window(
        &conn,
        screen_num,
        wx as i16,
        wy as i16,
        ww as u16,
        wh as u16,
        EventMask::EXPOSURE
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION,
    ) else {
        return 1;
    };

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, ww, wh);
    let pkeys = PhysicalKeys::from_connection(&conn);
    let corner_tags = [
        ("TL", "top-left"),
        ("TC", "top-center"),
        ("TR", "top-right"),
        ("BL", "bottom-left"),
        ("BR", "bottom-right"),
    ];

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum PreviewBtn {
        Close,
        Corner(&'static str),
    }
    let mut pressed_btn: Option<PreviewBtn> = None;
    let mut drag_origin: Option<(i32, i32, i32, i32)> = None;

    let paint_preview = |surf: &mut ShmSurface,
                         text: &mut TextEngine,
                         cfg: &OverlaySettings,
                         gpu_now: &Option<gpu::GpuStats>,
                         sys: &SysSampler,
                         hud_st: &CornerHudState,
                         pressed: Option<PreviewBtn>|
     -> (Vec<(HitRect, &'static str)>, HitRect) {
        let w = surf.width() as i32;
        let h = surf.height() as i32;
        surf.clear(tok.canvas);
        // Render the actual Corner HUD into the top portion only, so the corner strip
        // below never covers its frametime graph.
        let by = h - bar_h;
        let hud_h = preview_hud_area(h, bar_h, s(6.0));
        corner::render_corner_hud_area(
            surf, text, cfg, &pal, gpu_now.as_ref(), sys, hud_st, scale, hud_h,
        );
        if cfg.is_transparent_backdrop() || cfg.hud_opacity <= 0 {
            let stride = (w as usize) * 4;
            let end = (hud_h as usize).min(h as usize) * stride;
            let bg = [tok.canvas.2, tok.canvas.1, tok.canvas.0, 255];
            let px = surf.pixels_mut();
            for chunk in px[..end].as_chunks_mut::<4>().0 {
                if chunk[3] == 0 {
                    chunk.copy_from_slice(&bg);
                }
            }
        }
        // Bottom interactive corner switcher strip
        surf.fill_rect(0, by, w, bar_h, tok.sidebar);
        surf.fill_rect(0, by, w, s(1.0).max(1), tok.border);
        let mut bx = s(6.0);
        let btn_h = s(24.0);
        let btn_y = by + (bar_h - btn_h) / 2;
        let mut corner_hits = Vec::new();
        for (short, pos) in corner_tags {
            let r = HitRect {
                x: bx,
                y: btn_y,
                w: s(32.0),
                h: btn_h,
            };
            let is_prs = pressed == Some(PreviewBtn::Corner(pos));
            draw_btn(
                surf,
                text,
                r,
                short,
                (cfg.hud_position == pos || is_prs, is_prs),
                &tok,
                scale,
            );
            corner_hits.push((r, pos));
            bx += s(36.0);
        }
        let done_lbl = i18n::tr("Done");
        let close_w = (text.measure_width(done_lbl, 12.0, scale, FontRole::UiBold) + s(20.0)).max(s(50.0));
        let close_r = HitRect {
            x: w - s(6.0) - close_w,
            y: btn_y,
            w: close_w,
            h: btn_h,
        };
        let done_prs = pressed == Some(PreviewBtn::Close);
        draw_btn(surf, text, close_r, done_lbl, (done_prs, done_prs), &tok, scale);
        (corner_hits, close_r)
    };

    let (mut c_hits, mut close_r) =
        paint_preview(&mut surf, &mut text_eng, &cfg, &gpu_now, &sys, &hud_st, pressed_btn);
    let _ = conn.map_window(win);
    let _ = surf.present(&conn, win, gc, depth);
    let _ = conn.flush();
    // An override-redirect window never gets focus from the window manager: grab the keyboard
    // (focus as fallback) so Esc closes the preview wherever the pointer is.
    let kb_grab = grab_preview_keyboard(&conn, win);

    let mut cfg_watch = FileWatcher::new(&[i18n::locale_file(), settings::settings_path()]).ok();
    let xfd = conn.stream().as_raw_fd();
    let mut last_tick = Instant::now();

    'pv: loop {
        let mut dirty = false;
        if let Some(ref mut fw) = cfg_watch {
            if !fw.drain_changes().is_empty() {
                i18n::reload_active_locale();
                if drag_origin.is_none() {
                    let latest = OverlaySettings::load();
                    let geom_changed = latest.hud_position != cfg.hud_position
                        || latest.hud_offset_x != cfg.hud_offset_x
                        || latest.hud_offset_y != cfg.hud_offset_y
                        || latest.hud_scale != cfg.hud_scale
                        || latest.hud_preset != cfg.hud_preset
                        || latest.hud_layout != cfg.hud_layout;
                    cfg = latest;
                    if geom_changed {
                        let (nx, ny, nw, nh) = compute_geom(&cfg);
                        wx = nx;
                        wy = ny;
                        ww = nw;
                        wh = nh;
                        surf.ensure_size(&conn, ww, wh);
                        let _ = conn.configure_window(
                            win,
                            &ConfigureWindowAux::new()
                                .x(wx)
                                .y(wy)
                                .width(ww)
                                .height(wh)
                                .stack_mode(StackMode::ABOVE),
                        );
                    }
                }
                dirty = true;
            }
        }
        while let Some(ev) = crate::next_x_event(&conn) {
            match ev {
                Event::Expose(_) => {
                    let _ = surf.present(&conn, win, gc, depth);
                }
                Event::KeyPress(kp) => {
                    if pkeys.group0_keysym(kp.detail) == XK_ESCAPE {
                        break 'pv;
                    }
                }
                Event::ButtonPress(bp) if bp.detail == 1 => {
                    let px = i32::from(bp.event_x);
                    let py = i32::from(bp.event_y);
                    pressed_btn = None;
                    drag_origin = None;
                    if close_r.contains(px, py) {
                        pressed_btn = Some(PreviewBtn::Close);
                        dirty = true;
                    } else if let Some(&(_, pos)) = c_hits.iter().find(|&&(r, _)| r.contains(px, py)) {
                        pressed_btn = Some(PreviewBtn::Corner(pos));
                        dirty = true;
                    } else if py < (wh as i32 - bar_h) {
                        drag_origin = Some((i32::from(bp.root_x), i32::from(bp.root_y), wx, wy));
                    }
                }
                Event::MotionNotify(mn) => {
                    if let Some((rx0, ry0, wx0, wy0)) = drag_origin {
                        let nx = (wx0 + (i32::from(mn.root_x) - rx0))
                            .clamp(0, (scr_w - ww as i32).max(0));
                        let ny = (wy0 + (i32::from(mn.root_y) - ry0))
                            .clamp(0, (scr_h - wh as i32).max(0));
                        if nx != wx || ny != wy {
                            wx = nx;
                            wy = ny;
                            let _ = conn.configure_window(
                                win,
                                &ConfigureWindowAux::new()
                                    .x(wx)
                                    .y(wy)
                                    .stack_mode(StackMode::ABOVE),
                            );
                            let _ = conn.flush();
                            let (pos, ox, oy) = corner::coords_to_hud_offset(
                                (0, 0, scr_w, scr_h),
                                (wx, wy),
                                (ww as i32, wh as i32),
                                scale,
                            );
                            cfg.hud_position = pos;
                            cfg.hud_offset_x = ox;
                            cfg.hud_offset_y = oy;
                            dirty = true;
                        }
                    }
                }
                Event::ButtonRelease(br) if br.detail == 1 => {
                    let px = i32::from(br.event_x);
                    let py = i32::from(br.event_y);
                    if drag_origin.take().is_some() {
                        let (pos, ox, oy) = corner::coords_to_hud_offset(
                            (0, 0, scr_w, scr_h),
                            (wx, wy),
                            (ww as i32, wh as i32),
                            scale,
                        );
                        cfg.hud_position = pos.clone();
                        cfg.hud_offset_x = ox;
                        cfg.hud_offset_y = oy;
                        if !readonly {
                            let mut m = Map::new();
                            m.insert("hud_position".into(), json!(pos));
                            m.insert("hud_offset_x".into(), json!(ox));
                            m.insert("hud_offset_y".into(), json!(oy));
                            let _ = settings::apply_settings(m);
                        }
                        dirty = true;
                    } else if let Some(armed) = pressed_btn.take() {
                        match armed {
                            PreviewBtn::Close => {
                                if close_r.contains(px, py) {
                                    break 'pv;
                                }
                            }
                            PreviewBtn::Corner(pos) => {
                                if c_hits.iter().any(|&(r, p)| p == pos && r.contains(px, py)) {
                                    cfg.hud_position = pos.to_string();
                                    cfg.hud_offset_x = 0;
                                    cfg.hud_offset_y = 0;
                                    if !readonly {
                                        let mut m = Map::new();
                                        m.insert("hud_position".into(), json!(pos));
                                        m.insert("hud_offset_x".into(), json!(0));
                                        m.insert("hud_offset_y".into(), json!(0));
                                        let _ = settings::apply_settings(m);
                                    }
                                    let (nx, ny, nw, nh) = compute_geom(&cfg);
                                    wx = nx;
                                    wy = ny;
                                    ww = nw;
                                    wh = nh;
                                    surf.ensure_size(&conn, ww, wh);
                                    let _ = conn.configure_window(
                                        win,
                                        &ConfigureWindowAux::new()
                                            .x(wx)
                                            .y(wy)
                                            .width(ww)
                                            .height(wh)
                                            .stack_mode(StackMode::ABOVE),
                                    );
                                }
                            }
                        }
                        dirty = true;
                    }
                }
                _ => {}
            }
        }
        if last_tick.elapsed() >= Duration::from_millis(500) {
            last_tick = Instant::now();
            sys.sample();
            gpu_now = gpu::probe_gpu();
            hud_st.step(160.0);
            dirty = true;
        }
        if dirty {
            let (ch, cr) = paint_preview(
                &mut surf,
                &mut text_eng,
                &cfg,
                &gpu_now,
                &sys,
                &hud_st,
                pressed_btn,
            );
            c_hits = ch;
            close_r = cr;
            let _ = surf.present(&conn, win, gc, depth);
            let _ = conn.flush();
        }
        if crate::stop_requested() {
            break 'pv;
        }
        let mut pfds = [
            libc::pollfd {
                fd: xfd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: cfg_watch.as_ref().map_or(-1, FileWatcher::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let nfds = if pfds[1].fd >= 0 { 2 } else { 1 };
        unsafe {
            libc::poll(pfds.as_mut_ptr(), nfds, 150);
        }
    }

    if let Some(g) = kb_grab {
        g.release();
    }
    let _ = conn.unmap_window(win);
    surf.release(&conn);
    let _ = conn.free_gc(gc);
    let _ = conn.destroy_window(win);
    let _ = conn.flush();
    0
}

/// Height of the HUD card in the Live Preview: everything above the corner strip and its gap.
fn preview_hud_area(win_h: i32, bar_h: i32, gap: i32) -> i32 {
    (win_h - bar_h - gap).max(1)
}

/// Keyboard grab for the Live Preview popup (retried while a hotkey / click grab is still
/// held); falls back to plain input focus when the grab is refused.
fn grab_preview_keyboard(
    conn: &RustConnection,
    win: u32,
) -> Option<KeyboardGrabGuard<'_, RustConnection>> {
    for attempt in 0..10 {
        if let Ok(Some(g)) = KeyboardGrabGuard::acquire(conn, win, true) {
            return Some(g);
        }
        if attempt < 9 {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, win, x11rb::CURRENT_TIME);
    let _ = conn.flush();
    None
}

/// Open the full 6-page C6 — Titanium Neon Overlay Settings window.
pub fn open_settings_window(initial_page: Option<&str>, dry_run: bool) -> i32 {
    i18n::reload_active_locale();
    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-overlay --settings: X11 connect failed: {e}");
            return 1;
        }
    };
    let scale = detect_scale_strict(Some(&conn), screen_num);
    let Some(mut text_eng) = TextEngine::new(None) else {
        return 1;
    };
    let th = theme::current_theme();
    text_eng.set_mode(match th.font_smoothing {
        FontSmoothing::Off => TextMode::HardPixel,
        FontSmoothing::On => TextMode::Smooth,
    });
    let tok = ModernTokens::current(ThemeTarget::Apps);

    let min_w = (740.0 * scale).round() as u32;
    let min_h = (520.0 * scale).round() as u32;
    let def_w = (920.0 * scale).round() as u32;
    let def_h = (640.0 * scale).round() as u32;

    let geom_store = WindowGeomStore::for_app("nfua-overlay-settings").ok();
    let saved = geom_store
        .as_ref()
        .and_then(|gs| gs.load("main", scale))
        .unwrap_or(SavedGeom {
            x: 130,
            y: 80,
            w: def_w,
            h: def_h,
            maximized: false,
            scale,
        });
    let (wx, wy, ww, wh) = window_geom::clamp_client_to_workarea(
        &conn, screen_num, saved.x, saved.y, saved.w, saved.h, min_w, min_h,
    );

    let Ok(win) = window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        wx,
        wy,
        ww,
        wh,
        min_w,
        min_h,
        None,
        EventMask::EXPOSURE
            | EventMask::STRUCTURE_NOTIFY
            | EventMask::KEY_PRESS
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::LEAVE_WINDOW,
    ) else {
        return 1;
    };
    window_geom::set_window_title(&conn, win.window, i18n::tr("NFUA Overlay — Settings"));
    window_geom::set_wm_class(&conn, win.window, "nfua-overlay-settings", "nfua-overlay-settings");

    let wm_delete = conn
        .intern_atom(false, b"WM_DELETE_WINDOW")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom)
        .unwrap_or(0);
    let wm_protocols = conn
        .intern_atom(false, b"WM_PROTOCOLS")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom)
        .unwrap_or(0);
    if wm_delete != 0 && wm_protocols != 0 {
        let bytes = wm_delete.to_ne_bytes();
        let _ = conn.change_property(
            x11rb::protocol::xproto::PropMode::REPLACE,
            win.window,
            wm_protocols,
            x11rb::protocol::xproto::AtomEnum::ATOM,
            32,
            1,
            &bytes,
        );
    }

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, ww, wh);
    let mut state = SettingsWinState::new(
        SettingsPage::from_name(initial_page),
        settings::readonly_reason(dry_run).is_some(),
    );
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let pkeys = PhysicalKeys::from_connection(&conn);

    render_settings_window(&mut surf, &mut text_eng, &mut state, &tok, scale);
    let _ = conn.map_window(win.window);
    let _ = surf.present(&conn, win.window, win.gc, win.depth);
    let _ = conn.flush();

    let mut cur_w = ww;
    let mut cur_h = wh;
    let mut cur_x = wx;
    let mut cur_y = wy;
    let mut pressed: Option<SetAction> = None;
    let mut locale_watch = FileWatcher::new(&[i18n::locale_file()]).ok();
    let xfd = conn.stream().as_raw_fd();

    'evloop: loop {
        let mut dirty = false;
        if let Some(ref mut fw) = locale_watch {
            let prev = i18n::current_locale();
            if !fw.drain_changes().is_empty() && i18n::reload_active_locale() != prev {
                window_geom::set_window_title(
                    &conn,
                    win.window,
                    i18n::tr("NFUA Overlay — Settings"),
                );
                dirty = true;
            }
        }
        while let Some(ev) = crate::next_x_event(&conn) {
            match ev {
                Event::Expose(_) => {
                    let _ = surf.present(&conn, win.window, win.gc, win.depth);
                }
                Event::ConfigureNotify(cfg) => {
                    let nw = (cfg.width as u32).max(1);
                    let nh = (cfg.height as u32).max(1);
                    cur_x = i32::from(cfg.x);
                    cur_y = i32::from(cfg.y);
                    if nw != cur_w || nh != cur_h {
                        cur_w = nw;
                        cur_h = nh;
                        surf.ensure_size(&conn, cur_w, cur_h);
                        dirty = true;
                    }
                }
                Event::ClientMessage(cm) => {
                    if cm.type_ == wm_protocols && cm.data.as_data32()[0] == wm_delete {
                        break 'evloop;
                    }
                }
                Event::MotionNotify(m) => {
                    let (mx, my) = (i32::from(m.event_x), i32::from(m.event_y));
                    if let Some(grab) = state.sb_drag_grab {
                        if let Some(sb) = state.vscroll {
                            let pi = state.page as usize;
                            let ns = sb.drag_scroll(my, grab);
                            if ns != state.scroll_y[pi] {
                                state.scroll_y[pi] = ns;
                                dirty = true;
                            }
                        }
                    } else {
                        let nsb = state.vscroll.is_some_and(|sb| sb.hit_track(mx, my));
                        let nh = if nsb { None } else { state.hit_test(mx, my) };
                        if nh != state.hovered || nsb != state.sb_hovered {
                            state.hovered = nh;
                            state.sb_hovered = nsb;
                            cursors.set(
                                &conn,
                                win.window,
                                if state.hovered.is_some() {
                                    CursorKind::Pointer
                                } else {
                                    CursorKind::Arrow
                                },
                            );
                            dirty = true;
                        }
                    }
                }
                Event::LeaveNotify(_) => {
                    cursors.set(&conn, win.window, CursorKind::Arrow);
                    if state.sb_drag_grab.is_none() && (state.hovered.is_some() || state.sb_hovered) {
                        state.hovered = None;
                        state.sb_hovered = false;
                        dirty = true;
                    }
                }
                Event::ButtonPress(bp) => {
                    if bp.detail == 4 || bp.detail == 5 {
                        let step = (48.0 * scale).round() as i32;
                        let pi = state.page as usize;
                        if bp.detail == 4 {
                            state.scroll_y[pi] = (state.scroll_y[pi] - step).max(0);
                        } else {
                            state.scroll_y[pi] = (state.scroll_y[pi] + step).min(state.max_scroll[pi]);
                        }
                        dirty = true;
                    } else if bp.detail == 1 {
                        let (mx, my) = (i32::from(bp.event_x), i32::from(bp.event_y));
                        if let Some(sb) = state.vscroll {
                            if let Some((grab, jumped)) = sb.on_press(mx, my) {
                                state.sb_drag_grab = Some(grab);
                                state.sb_hovered = true;
                                if let Some(ns) = jumped {
                                    let pi = state.page as usize;
                                    state.scroll_y[pi] = ns;
                                }
                                dirty = true;
                                continue;
                            }
                        }
                        pressed = state.hit_test(mx, my);
                    }
                }
                Event::ButtonRelease(br) if br.detail == 1 => {
                    if state.sb_drag_grab.take().is_some() {
                        dirty = true;
                        pressed = None;
                        continue;
                    }
                    let rel = state.hit_test(i32::from(br.event_x), i32::from(br.event_y));
                    if rel.is_some() && rel == pressed {
                        if let Some(a) = rel {
                            state.handle(a);
                            dirty = true;
                        }
                    }
                    pressed = None;
                }
                Event::KeyPress(kp) => {
                    let ks = pkeys.group0_keysym(kp.detail);
                    if state.rebinding_action.is_some() {
                        if ks == XK_ESCAPE {
                            state.rebinding_action = None;
                            state.status_msg = i18n::tr("Rebind cancelled").to_string();
                            dirty = true;
                        } else if ks == XK_BACKSPACE {
                            state.finish_rebind("");
                            dirty = true;
                        } else if let Some(combo) = hotkeys::format_hotkey(keybut_to_mods(kp.state), ks) {
                            state.finish_rebind(&combo);
                            dirty = true;
                        }
                    } else if ks == XK_ESCAPE {
                        break 'evloop;
                    }
                }
                _ => {}
            }
        }

        if state.launch_preview {
            state.launch_preview = false;
            let _ = open_hud_preview_window(dry_run);
            state.cfg = OverlaySettings::load();
            dirty = true;
        }
        if state.launch_benchmarks {
            state.launch_benchmarks = false;
            let _ = bench::open_benchmarks_window(dry_run);
            state.bench_running = capture::bench_is_running();
            dirty = true;
        }

        if dirty {
            render_settings_window(&mut surf, &mut text_eng, &mut state, &tok, scale);
            let _ = surf.present(&conn, win.window, win.gc, win.depth);
            let _ = conn.flush();
        }
        if crate::stop_requested() {
            break 'evloop;
        }
        let mut pfds = [
            libc::pollfd {
                fd: xfd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: locale_watch.as_ref().map_or(-1, FileWatcher::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let nfds = if pfds[1].fd >= 0 { 2 } else { 1 };
        unsafe {
            libc::poll(pfds.as_mut_ptr(), nfds, 200);
        }
    }

    if let Some(gs) = geom_store {
        let _ = gs.save(
            "main",
            SavedGeom {
                x: cur_x,
                y: cur_y,
                w: cur_w,
                h: cur_h,
                maximized: false,
                scale,
            },
        );
    }
    surf.release(&conn);
    cursors.release(&conn);
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_render_all_six_settings_pages_offscreen() {
        let _guard = crate::test_locale_guard("en");
        let mut surf = ShmSurface::new_offscreen(1840, 1280);
        let mut eng = TextEngine::new(None).expect("text engine");
        let tok = ModernTokens::from_mode_accent(false, "#3898ff");
        let mut st = SettingsWinState::new(SettingsPage::Capture, true);
        for p in SettingsPage::ALL {
            st.page = p;
            render_settings_window(&mut surf, &mut eng, &mut st, &tok, 2.0);
            assert!(
                !st.hits.is_empty(),
                "settings page {:?} must have interactive controls",
                p
            );
        }
        assert_eq!(SettingsPage::from_name(Some("hud")), SettingsPage::Hud);
        assert_eq!(SettingsPage::from_name(Some("privacy")), SettingsPage::Privacy);
    }

    #[test]
    fn test_rebind_refuses_a_combo_already_in_use() {
        let _guard = crate::test_locale_guard("en");
        let mut st = SettingsWinState::new(SettingsPage::Hotkeys, true);
        st.cfg = OverlaySettings::from_path(std::path::Path::new("/nonexistent/settings.json"));
        st.rebinding_action = Some("open_last".into());
        st.finish_rebind("alt+shift+z");
        assert_eq!(st.rebinding_action, None);
        assert!(
            st.status_msg.contains("already used by Overlay panel"),
            "{}",
            st.status_msg
        );
        // A free combo goes on to the (read-only here) settings write.
        st.rebinding_action = Some("open_last".into());
        st.finish_rebind("Ctrl+Shift+Q");
        assert!(st.status_msg.starts_with("Read-only"), "{}", st.status_msg);
    }

    #[test]
    fn test_hotkey_rows_show_titles_not_config_names() {
        let _guard = crate::test_locale_guard("en");
        for &a in HOTKEY_ACTIONS {
            let t = settings::hotkey_title(a);
            assert!(!t.is_empty(), "{a} has no title");
            assert!(!t.contains('_'), "{a} title {t:?} looks like a config key");
        }
    }

    #[test]
    fn test_live_preview_hud_area_leaves_room_for_corner_strip() {
        // Window = HUD card + gap + strip (see compute_geom): the card must end above the strip.
        let (hud_h, bar_h, gap) = (876, 72, 12);
        let win_h = hud_h + bar_h + gap;
        let area = preview_hud_area(win_h, bar_h, gap);
        assert_eq!(area, hud_h);
        assert!(area <= win_h - bar_h);
        assert_eq!(corner::hud_card_height(win_h, area), hud_h);
        assert_eq!(corner::hud_card_height(100, 500), 100);
    }

    #[test]
    fn test_live_preview_graph_not_covered_by_corner_strip() {
        let scale = 2.0;
        let cfg = OverlaySettings::from_path(std::path::Path::new("/nonexistent/settings.json"));
        let (hw, hh) = corner::measure_corner_hud(&cfg, scale);
        let bar_h = 72;
        let gap = 12;
        let w = hw.max(520);
        let h = hh + bar_h as u32 + gap as u32;
        let mut surf = ShmSurface::new_offscreen(w, h);
        let mut eng = TextEngine::new(None).expect("text engine");
        let tok = ModernTokens::from_mode_accent(false, "#3898ff");
        let pal = Palette::from_tokens(tok);
        let st = CornerHudState::new(60.0);
        let area = preview_hud_area(h as i32, bar_h, gap);
        corner::render_corner_hud_area(
            &mut surf, &mut eng, &cfg, &pal, None, &SysSampler::new(), &st, scale, area,
        );
        // Every row from the card's bottom edge down to the surface end is plain canvas:
        // nothing of the HUD (graph well, line, border) is drawn where the strip goes.
        let px = surf.pixels();
        let stride = w as usize * 4;
        let canvas = &px[(h as usize - 1) * stride..(h as usize - 1) * stride + 4].to_vec();
        for y in (area as usize + 1)..h as usize {
            for x in (8..w as usize - 8).step_by(16) {
                let o = y * stride + x * 4;
                assert_eq!(&px[o..o + 4], &canvas[..], "HUD pixel at ({x},{y}) under the strip");
            }
        }
    }
}
