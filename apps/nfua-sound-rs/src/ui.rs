//! Modern Audio Center rendering and hit-testing for `nfua-sound-rs`
//! (Main Audio Center window, `<device> Properties` sub-dialog, and `F1` Help modal).

use std::collections::{HashMap, HashSet};

use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

use crate::icons::SoundIconCache;
use crate::pa::{self, Direction, Snapshot};
use crate::sounds::{self, SchemeModel, SoundSettings};
use crate::theme::{Palette, Rgb};

pub const MAIN_DEFAULT_W: i32 = 760;
pub const MAIN_DEFAULT_H: i32 = 560;
pub const MAIN_MIN_W: i32 = 620;
pub const MAIN_MIN_H: i32 = 440;

pub const PROPS_DEFAULT_W: i32 = 500;
pub const PROPS_DEFAULT_H: i32 = 500;
pub const PROPS_MIN_W: i32 = 420;
pub const PROPS_MIN_H: i32 = 420;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HitRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl HitRect {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainTab {
    Playback,
    Recording,
    Mixer,
    Profiles,
    Sounds,
    Communications,
}

impl MainTab {
    pub const PRIMARY: [MainTab; 5] = [
        MainTab::Playback,
        MainTab::Recording,
        MainTab::Mixer,
        MainTab::Profiles,
        MainTab::Sounds,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Playback => "playback",
            Self::Recording => "recording",
            Self::Mixer => "mixer",
            Self::Profiles => "profiles",
            Self::Sounds => "sounds",
            Self::Communications => "communications",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "playback" | "output" => Some(Self::Playback),
            "recording" | "input" => Some(Self::Recording),
            "mixer" | "apps" | "apps-mixer" => Some(Self::Mixer),
            "profiles" | "cards" | "profiles-cards" => Some(Self::Profiles),
            "sounds" => Some(Self::Sounds),
            "communications" => Some(Self::Communications),
            _ => None,
        }
    }

    pub fn direction(self) -> Option<Direction> {
        match self {
            Self::Playback => Some(Direction::Playback),
            Self::Recording => Some(Direction::Recording),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainHit {
    Tab(MainTab),
    TabBarBg,
    ToggleShowDisabled,
    ToggleShowDisconnected,
    ToggleBtStereoLock,
    DeviceCard(Direction, usize),
    DeviceListBg(Direction),
    DeviceScroll(Direction),
    DeviceSlider(Direction, usize),
    DeviceMute(Direction, usize),
    CardSetDefault(Direction, usize),
    CardProperties(Direction, usize),
    CardTest(usize),
    CardListenToggle(usize),
    CardToggleEnable(Direction, usize),
    MixerScroll,
    StreamSlider(i64),
    StreamMute(i64),
    StreamOutputCombo(i64),
    /// Remembered route (index into `Snapshot::idle_routes`) of an app that plays nothing now.
    IdleRouteCombo(usize),
    IdleRouteForget(usize),
    ProfilesScroll,
    CardProfilePill(usize, usize),
    CardDevMgr(usize),
    EnableEventSounds,
    SchemeCombo,
    EventRow(usize),
    EventScroll,
    TestEvent,
    NoneEvent,
    BrowseEvent,
    OpenCommunications,
    BackToSounds,
    CommRadio(usize),
    RefreshBtn,
    CloseBtn,
    AboutOk,
}

#[derive(Debug, Clone)]
pub struct MainViewState {
    pub tab: MainTab,
    pub selected_playback: Option<String>,
    pub selected_recording: Option<String>,
    pub scroll_playback: i32,
    pub scroll_recording: i32,
    pub scroll_mixer: i32,
    pub scroll_profiles: i32,
    pub scroll_events: i32,
    pub selected_event: Option<usize>,
    pub dragging_device_vol: Option<(String, i32)>,
    pub dragging_stream_vol: Option<(i64, i32)>,
    pub hover_hit: Option<MainHit>,
    pub pressed_hit: Option<MainHit>,
    pub message: String,
    pub show_about: bool,
    pub error: Option<String>,
    pub levels: HashMap<String, f32>,
    pub bt_stereo_lock: bool,
}

impl Default for MainViewState {
    fn default() -> Self {
        Self {
            tab: MainTab::Playback,
            selected_playback: None,
            selected_recording: None,
            scroll_playback: 0,
            scroll_recording: 0,
            scroll_mixer: 0,
            scroll_profiles: 0,
            scroll_events: 0,
            selected_event: None,
            dragging_device_vol: None,
            dragging_stream_vol: None,
            hover_hit: None,
            pressed_hit: None,
            message: String::new(),
            show_about: false,
            error: None,
            levels: HashMap::new(),
            bt_stereo_lock: false,
        }
    }
}

impl MainViewState {
    pub fn selected_key(&self, dir: Direction) -> Option<&str> {
        match dir {
            Direction::Playback => self.selected_playback.as_deref(),
            Direction::Recording => self.selected_recording.as_deref(),
        }
    }

    pub fn set_selected_key(&mut self, dir: Direction, key: Option<String>) {
        match dir {
            Direction::Playback => self.selected_playback = key,
            Direction::Recording => self.selected_recording = key,
        }
    }

    pub fn scroll_mut(&mut self, dir: Direction) -> &mut i32 {
        match dir {
            Direction::Playback => &mut self.scroll_playback,
            Direction::Recording => &mut self.scroll_recording,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct MainLayout {
    pub hits: Vec<(HitRect, MainHit)>,
    pub device_list_rect: Option<HitRect>,
    pub device_scroll_max: i32,
    pub device_scroll_thumb: Option<VScrollbar>,
    pub device_slider_rects: Vec<(String, HitRect)>,
    pub mixer_list_rect: Option<HitRect>,
    pub mixer_scroll_max: i32,
    pub mixer_scroll_thumb: Option<VScrollbar>,
    pub stream_slider_rects: Vec<(i64, HitRect)>,
    pub stream_combo_rects: Vec<(i64, HitRect)>,
    pub idle_combo_rects: Vec<(usize, HitRect)>,
    pub profiles_list_rect: Option<HitRect>,
    pub profiles_scroll_max: i32,
    pub profiles_scroll_thumb: Option<VScrollbar>,
    pub events_list_rect: Option<HitRect>,
    pub events_scroll_max: i32,
    pub events_scroll_thumb: Option<VScrollbar>,
    pub scheme_combo_rect: Option<HitRect>,
}

impl MainLayout {
    pub fn hit_test(&self, px: i32, py: i32) -> Option<MainHit> {
        for (r, h) in self.hits.iter().rev() {
            if r.contains(px, py) {
                return Some(*h);
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------
// Properties Dialog State & Hits
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropsTab {
    General,
    Levels,
    Advanced,
    Listen,
}

impl PropsTab {
    pub fn title(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Levels => "Levels",
            Self::Advanced => "Advanced",
            Self::Listen => "Listen",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropsHit {
    Tab(PropsTab),
    DevMgrProps,
    PortCombo,
    ProfileCombo,
    UsageCombo,
    MasterSlider,
    VolEdit,
    MuteBtn,
    BalanceBtn,
    BalanceSlider(usize),
    AdvTestBtn,
    ListenCheck,
    ThroughCombo,
    OkBtn,
    CancelBtn,
    ApplyBtn,
}

#[derive(Debug, Clone)]
pub struct PropsState {
    pub device_key: String,
    pub direction: Direction,
    pub card_name: Option<String>,
    pub title: String,
    pub tab: PropsTab,
    pub dirty: HashSet<&'static str>,
    pub gone: bool,
    pub message: String,
    pub applied: usize,
    pub selected_port: String,
    pub selected_profile: String,
    pub usage_enabled: bool,
    pub slider_val: i32,
    pub real_levels: Vec<i32>,
    pub vol_text: String,
    pub vol_focused: bool,
    pub muted: bool,
    pub balance_open: bool,
    pub dragging_master: bool,
    pub dragging_chan: Option<usize>,
    pub listen_checked: bool,
    pub through_sink: String,
    pub hover_hit: Option<PropsHit>,
    pub pressed_hit: Option<PropsHit>,
}

impl PropsState {
    pub fn from_device(dev: &pa::Device, snap: &Snapshot) -> Self {
        let card = dev.card_name.as_ref().and_then(|cn| snap.cards.get(cn));
        let real_levels: Vec<i32> = if dev.channels.is_empty() {
            vec![dev.volume()]
        } else {
            dev.channels.iter().map(|(_, v)| *v).collect()
        };
        let vol = dev.volume();
        let active_prof = card.map(|c| c.active_profile.clone()).unwrap_or_default();
        let usage_on = card
            .map(|c| c.has(dev.direction, Some(&active_prof)))
            .unwrap_or(!dev.disabled);
        let lb = snap.loopback(&dev.name);
        let listen_checked = lb.is_some();
        let through_sink = lb
            .and_then(|m| pa::arg_value(&m.argument, "sink"))
            .unwrap_or_default();
        Self {
            device_key: dev.key(),
            direction: dev.direction,
            card_name: dev.card_name.clone(),
            title: dev.title(&snap.cards),
            tab: PropsTab::General,
            dirty: HashSet::new(),
            gone: false,
            message: String::new(),
            applied: 0,
            selected_port: dev.active_port.clone(),
            selected_profile: active_prof,
            usage_enabled: usage_on,
            slider_val: vol.clamp(0, 100),
            real_levels,
            vol_text: vol.to_string(),
            vol_focused: false,
            muted: dev.mute,
            balance_open: false,
            dragging_master: false,
            dragging_chan: None,
            listen_checked,
            through_sink,
            hover_hit: None,
            pressed_hit: None,
        }
    }

    pub fn visible_tabs(&self, dev: Option<&pa::Device>) -> Vec<PropsTab> {
        let Some(d) = dev else {
            return vec![PropsTab::General];
        };
        if d.disabled {
            return vec![PropsTab::General];
        }
        let mut t = vec![PropsTab::General, PropsTab::Levels, PropsTab::Advanced];
        if d.direction == Direction::Recording {
            t.push(PropsTab::Listen);
        }
        t
    }

    pub fn balanced_for_master(&self, master: i32) -> Vec<i32> {
        let top = self.real_levels.iter().copied().max().unwrap_or(0);
        if self.real_levels.is_empty() {
            return vec![master];
        }
        if top <= 0 {
            return vec![master; self.real_levels.len()];
        }
        self.real_levels
            .iter()
            .map(|&x| ((x as f64) * (master as f64) / (top as f64)).round() as i32)
            .collect()
    }
}

#[derive(Debug, Clone, Default)]
pub struct PropsLayout {
    pub hits: Vec<(HitRect, PropsHit)>,
    pub master_slider_rect: Option<HitRect>,
    pub chan_slider_rects: Vec<(usize, HitRect)>,
    pub port_combo_rect: Option<HitRect>,
    pub profile_combo_rect: Option<HitRect>,
    pub usage_combo_rect: Option<HitRect>,
    pub through_combo_rect: Option<HitRect>,
}

impl PropsLayout {
    pub fn hit_test(&self, px: i32, py: i32) -> Option<PropsHit> {
        for (r, h) in self.hits.iter().rev() {
            if r.contains(px, py) {
                return Some(*h);
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------
// Fast Anti-Aliased Geometry & Typography Primitives
// ---------------------------------------------------------------------------

#[inline]
fn s(v: i32, scale: f32) -> i32 {
    ((v as f32) * scale).round() as i32
}

#[inline]
fn blend_px_bgra(buf: &mut [u8], stride: usize, px: i32, py: i32, bw: i32, bh: i32, rgb: Rgb, a: u32) {
    if px < 0 || py < 0 || px >= bw || py >= bh || a == 0 {
        return;
    }
    let off = ((py as usize) * stride + px as usize) * 4;
    if a >= 255 {
        buf[off] = rgb.2;
        buf[off + 1] = rgb.1;
        buf[off + 2] = rgb.0;
    } else {
        let inv = 255 - a;
        buf[off] = ((rgb.2 as u32 * a + buf[off] as u32 * inv + 127) / 255) as u8;
        buf[off + 1] = ((rgb.1 as u32 * a + buf[off + 1] as u32 * inv + 127) / 255) as u8;
        buf[off + 2] = ((rgb.0 as u32 * a + buf[off + 2] as u32 * inv + 127) / 255) as u8;
    }
    buf[off + 3] = 255;
}

fn fill_rounded_rect(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, r_in: i32, rgb: Rgb) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = r_in.clamp(0, (w / 2).min(h / 2));
    if r <= 1 {
        surf.fill_rect(x, y, w, h, rgb);
        return;
    }
    // Fast solid center & strips
    surf.fill_rect(x + r, y, w - 2 * r, h, rgb);
    surf.fill_rect(x, y + r, r, h - 2 * r, rgb);
    surf.fill_rect(x + w - r, y + r, r, h - 2 * r, rgb);

    // Anti-aliased 4 corners only
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let rf = r as f32;
    let corners = [
        (x, y, x as f32 + rf, y as f32 + rf),
        (x + w - r, y, (x + w) as f32 - rf, y as f32 + rf),
        (x, y + h - r, x as f32 + rf, (y + h) as f32 - rf),
        (x + w - r, y + h - r, (x + w) as f32 - rf, (y + h) as f32 - rf),
    ];
    for (bx, by, cx, cy) in corners {
        let x0 = bx.max(0);
        let y0 = by.max(0);
        let x1 = (bx + r).min(bw);
        let y1 = (by + r).min(bh);
        for py in y0..y1 {
            let dy = py as f32 + 0.5 - cy;
            for px in x0..x1 {
                let dx = px as f32 + 0.5 - cx;
                let d = dx.hypot(dy) - rf;
                if d < 0.75 {
                    let cov = (0.5 - d).clamp(0.0, 1.0);
                    let a = (cov * 255.0).round() as u32;
                    blend_px_bgra(buf, stride, px, py, bw, bh, rgb, a);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stroke_rounded_rect(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, r_in: i32, thick: i32, rgb: Rgb) {
    if w <= 0 || h <= 0 || thick <= 0 {
        return;
    }
    let r = r_in.clamp(0, (w / 2).min(h / 2));
    if r <= 1 {
        surf.stroke_rect(x, y, w, h, thick, rgb);
        return;
    }
    let t = thick.max(1);
    // Straight segments
    surf.fill_rect(x + r, y, (w - 2 * r).max(0), t, rgb);
    surf.fill_rect(x + r, y + h - t, (w - 2 * r).max(0), t, rgb);
    surf.fill_rect(x, y + r, t, (h - 2 * r).max(0), rgb);
    surf.fill_rect(x + w - t, y + r, t, (h - 2 * r).max(0), rgb);

    // Anti-aliased corner arcs
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let tf = t as f32;
    let rf_mid = (r as f32) - tf * 0.5;
    let hw = tf * 0.5;
    let corners = [
        (x, y, x as f32 + r as f32, y as f32 + r as f32),
        (x + w - r, y, (x + w) as f32 - r as f32, y as f32 + r as f32),
        (x, y + h - r, x as f32 + r as f32, (y + h) as f32 - r as f32),
        (x + w - r, y + h - r, (x + w) as f32 - r as f32, (y + h) as f32 - r as f32),
    ];
    for (bx, by, cx, cy) in corners {
        let x0 = bx.max(0);
        let y0 = by.max(0);
        let x1 = (bx + r).min(bw);
        let y1 = (by + r).min(bh);
        for py in y0..y1 {
            let dy = py as f32 + 0.5 - cy;
            for px in x0..x1 {
                let dx = px as f32 + 0.5 - cx;
                let d = (dx.hypot(dy) - rf_mid).abs() - hw;
                if d < 0.75 {
                    let cov = (0.5 - d).clamp(0.0, 1.0);
                    let a = (cov * 255.0).round() as u32;
                    blend_px_bgra(buf, stride, px, py, bw, bh, rgb, a);
                }
            }
        }
    }
}

fn fill_circle_aa(surf: &mut ShmSurface, cx: f32, cy: f32, r: f32, rgb: Rgb) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let x0 = ((cx - r).floor() as i32 - 1).max(0);
    let y0 = ((cy - r).floor() as i32 - 1).max(0);
    let x1 = ((cx + r).ceil() as i32 + 1).min(bw - 1);
    let y1 = ((cy + r).ceil() as i32 + 1).min(bh - 1);
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    for py in y0..=y1 {
        let dy = py as f32 + 0.5 - cy;
        for px in x0..=x1 {
            let dx = px as f32 + 0.5 - cx;
            let d = dx.hypot(dy) - r;
            if d < 0.75 {
                let cov = (0.5 - d).clamp(0.0, 1.0);
                let a = (cov * 255.0).round() as u32;
                blend_px_bgra(buf, stride, px, py, bw, bh, rgb, a);
            }
        }
    }
}

fn stroke_circle_aa(surf: &mut ShmSurface, cx: f32, cy: f32, r: f32, thick: f32, rgb: Rgb) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let hw = thick * 0.5;
    let x0 = ((cx - r - hw).floor() as i32 - 1).max(0);
    let y0 = ((cy - r - hw).floor() as i32 - 1).max(0);
    let x1 = ((cx + r + hw).ceil() as i32 + 1).min(bw - 1);
    let y1 = ((cy + r + hw).ceil() as i32 + 1).min(bh - 1);
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    for py in y0..=y1 {
        let dy = py as f32 + 0.5 - cy;
        for px in x0..=x1 {
            let dx = px as f32 + 0.5 - cx;
            let d = (dx.hypot(dy) - r).abs() - hw;
            if d < 0.75 {
                let cov = (0.5 - d).clamp(0.0, 1.0);
                let a = (cov * 255.0).round() as u32;
                blend_px_bgra(buf, stride, px, py, bw, bh, rgb, a);
            }
        }
    }
}

fn elide_text(text: &mut TextEngine, s_in: &str, max_w: i32, pt: f32, scale: f32, role: FontRole) -> String {
    if max_w <= 0 || text.measure_width(s_in, pt, scale, role) <= max_w {
        return s_in.to_string();
    }
    let ell = "...";
    let ell_w = text.measure_width(ell, pt, scale, role);
    if ell_w >= max_w {
        return String::new();
    }
    let mut out = String::new();
    for ch in s_in.chars() {
        let mut cand = out.clone();
        cand.push(ch);
        if text.measure_width(&cand, pt, scale, role) + ell_w > max_w {
            break;
        }
        out = cand;
    }
    out.push_str(ell);
    out
}

fn wrap_lines(text: &mut TextEngine, src: &str, max_w: i32, pt: f32, scale: f32, role: FontRole) -> Vec<String> {
    let mut lines = Vec::new();
    for para in src.split('\n') {
        if para.trim().is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            if !cur.is_empty() && text.measure_width(&cand, pt, scale, role) > max_w {
                lines.push(cur);
                cur = word.to_string();
            } else {
                cur = cand;
            }
        }
        if !cur.is_empty() {
            lines.push(cur);
        }
    }
    lines
}

#[allow(clippy::too_many_arguments)]
fn draw_wrapped(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    src: &str,
    pt: f32,
    scale: f32,
    col: Rgb,
) -> i32 {
    let (asc, _desc, lh) = text.line_metrics(pt, scale, FontRole::UiRegular);
    let step = lh.max(s(16, scale));
    let lines = wrap_lines(text, src, max_w, pt, scale, FontRole::UiRegular);
    let mut cy = y;
    for ln in &lines {
        if !ln.is_empty() {
            surf.draw_text(
                text,
                x,
                cy + asc,
                x + max_w + s(4, scale),
                ln,
                pt,
                scale,
                FontRole::UiRegular,
                col,
            );
        }
        cy += step;
    }
    cy
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PillStyle {
    Primary,
    Secondary,
    Emerald,
    Danger,
    Ghost,
}

#[allow(clippy::too_many_arguments)]
fn draw_pill_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rect: HitRect,
    label: &str,
    pal: &Palette,
    scale: f32,
    style: PillStyle,
    enabled: bool,
    hovered: bool,
    pressed: bool,
) {
    let px1 = s(1, scale).max(1);
    let rx = s(6, scale);
    let (bg, border, fg) = if !enabled {
        (pal.surface_alt, pal.border, pal.text_disabled)
    } else {
        match style {
            PillStyle::Primary => {
                let bg = if pressed || hovered { pal.accent_hover } else { pal.accent };
                (bg, bg, (255, 255, 255))
            }
            PillStyle::Emerald => {
                let bg = if pressed {
                    pal.emerald_border
                } else {
                    pal.emerald_bg
                };
                let fg = if pressed { (255, 255, 255) } else { pal.emerald };
                (bg, pal.emerald_border, fg)
            }
            PillStyle::Danger => {
                (pal.danger_bg, pal.danger_border, pal.danger)
            }
            PillStyle::Secondary => {
                let bg = if pressed {
                    pal.pill_pressed
                } else if hovered {
                    pal.pill_hover
                } else {
                    pal.pill_bg
                };
                let bdr = if hovered || pressed { pal.border_strong } else { pal.border };
                (bg, bdr, pal.text)
            }
            PillStyle::Ghost => {
                let bg = if pressed {
                    pal.pill_pressed
                } else if hovered {
                    pal.pill_bg
                } else {
                    pal.card
                };
                let bdr = if hovered || pressed { pal.border_strong } else { pal.border };
                (bg, bdr, if hovered { pal.text } else { pal.text_muted })
            }
        }
    };

    fill_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, rx, bg);
    stroke_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, rx, px1, border);

    let pt = 11.0;
    let role = if matches!(style, PillStyle::Primary | PillStyle::Emerald) && enabled {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let shown = elide_text(text, label, (rect.w - s(10, scale)).max(8), pt, scale, role);
    let tw = text.measure_width(&shown, pt, scale, role);
    let (asc, desc, _) = text.line_metrics(pt, scale, role);
    let tx = rect.x + ((rect.w - tw) / 2).max(s(4, scale));
    let ty = rect.y + (rect.h + asc - desc) / 2;
    surf.draw_text(
        text,
        tx,
        ty,
        rect.x + rect.w - s(4, scale),
        &shown,
        pt,
        scale,
        role,
        fg,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_badge_pill(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    label: &str,
    bg: Rgb,
    border: Rgb,
    fg: Rgb,
    scale: f32,
) -> i32 {
    let pt = 9.5;
    let tw = text.measure_width(label, pt, scale, FontRole::UiBold);
    let (asc, desc, _) = text.line_metrics(pt, scale, FontRole::UiBold);
    let pad_x = s(7, scale);
    let h = s(18, scale);
    let w = tw + 2 * pad_x;
    let rx = h / 2;
    let px1 = s(1, scale).max(1);
    fill_rounded_rect(surf, x, y, w, h, rx, bg);
    stroke_rounded_rect(surf, x, y, w, h, rx, px1, border);
    let ty = y + (h + asc - desc) / 2;
    surf.draw_text(text, x + pad_x, ty, x + w - pad_x + 2, label, pt, scale, FontRole::UiBold, fg);
    w
}

fn draw_chevron_down(surf: &mut ShmSurface, cx: i32, cy: i32, scale: f32, col: Rgb) {
    let arm = s(4, scale).max(3);
    let thick = (1.3 * scale).round().max(1.0) as i32;
    for i in 0..=arm {
        surf.fill_rect(cx - arm + i, cy - arm / 2 + i, thick, thick, col);
        surf.fill_rect(cx + arm - i, cy - arm / 2 + i, thick, thick, col);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_combobox(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rect: HitRect,
    value: &str,
    pal: &Palette,
    scale: f32,
    enabled: bool,
    hovered: bool,
) {
    let px1 = s(1, scale).max(1);
    let rx = s(6, scale);
    let bg = if enabled { pal.field } else { pal.surface_alt };
    let border = if !enabled {
        pal.border
    } else if hovered {
        pal.field_border_hover
    } else {
        pal.field_border
    };
    let fg = if enabled { pal.text } else { pal.text_disabled };
    fill_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, rx, bg);
    stroke_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, rx, px1, border);
    let arrow_w = s(22, scale);
    let pad_l = s(9, scale);
    let max_tw = (rect.w - pad_l - arrow_w - s(2, scale)).max(8);
    let shown = elide_text(text, value, max_tw, 11.5, scale, FontRole::UiRegular);
    let (asc, desc, _) = text.line_metrics(11.5, scale, FontRole::UiRegular);
    let ty = rect.y + (rect.h + asc - desc) / 2;
    surf.draw_text(
        text,
        rect.x + pad_l,
        ty,
        rect.x + rect.w - arrow_w,
        &shown,
        11.5,
        scale,
        FontRole::UiRegular,
        fg,
    );
    let chev_col = if enabled { pal.text_muted } else { pal.text_disabled };
    draw_chevron_down(
        surf,
        rect.x + rect.w - arrow_w / 2,
        rect.y + rect.h / 2,
        scale,
        chev_col,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_line_edit(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rect: HitRect,
    value: &str,
    pal: &Palette,
    scale: f32,
    read_only: bool,
    enabled: bool,
    focused: bool,
    centered: bool,
) {
    let px1 = s(1, scale).max(1);
    let rx = s(6, scale);
    let bg = if !enabled || read_only { pal.surface_alt } else { pal.field };
    let border = if !enabled {
        pal.border
    } else if focused {
        pal.accent
    } else {
        pal.field_border
    };
    let fg = if enabled { pal.text } else { pal.text_disabled };
    fill_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, rx, bg);
    stroke_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, rx, px1, border);
    let pad = s(8, scale);
    let shown = elide_text(text, value, rect.w - 2 * pad, 11.5, scale, FontRole::UiRegular);
    let (asc, desc, _) = text.line_metrics(11.5, scale, FontRole::UiRegular);
    let ty = rect.y + (rect.h + asc - desc) / 2;
    let tw = text.measure_width(&shown, 11.5, scale, FontRole::UiRegular);
    let tx = if centered {
        rect.x + ((rect.w - tw) / 2).max(s(2, scale))
    } else {
        rect.x + pad
    };
    surf.draw_text(
        text,
        tx,
        ty,
        rect.x + rect.w - s(3, scale),
        &shown,
        11.5,
        scale,
        FontRole::UiRegular,
        fg,
    );
    if focused && enabled && !read_only {
        let cx = (tx + tw + s(1, scale)).min(rect.x + rect.w - s(4, scale));
        surf.fill_rect(cx, rect.y + s(5, scale), px1, rect.h - s(10, scale), fg);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_checkbox(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    label: &str,
    checked: bool,
    enabled: bool,
    hovered: bool,
    pal: &Palette,
    scale: f32,
) -> HitRect {
    let px1 = s(1, scale).max(1);
    let bsz = s(16, scale);
    let rx = s(4, scale);
    let row_h = s(22, scale).max(bsz);
    let by = y + (row_h - bsz) / 2;
    if !enabled {
        fill_rounded_rect(surf, x, by, bsz, bsz, rx, pal.surface_alt);
        stroke_rounded_rect(surf, x, by, bsz, bsz, rx, px1, pal.border);
    } else if checked {
        fill_rounded_rect(surf, x, by, bsz, bsz, rx, pal.accent);
        let t = s(1, scale).max(1) + if scale >= 1.5 { 1 } else { 0 };
        let cx = x + (bsz as f32 * 0.40).round() as i32;
        let cy = by + (bsz as f32 * 0.68).round() as i32;
        let leg1 = (bsz as f32 * 0.20).round() as i32;
        let leg2 = (bsz as f32 * 0.40).round() as i32;
        for i in 0..=leg1 {
            surf.fill_rect(cx - i, cy - i, t, t, (255, 255, 255));
        }
        for i in 0..=leg2 {
            surf.fill_rect(cx + i, cy - i, t, t, (255, 255, 255));
        }
    } else {
        fill_rounded_rect(surf, x, by, bsz, bsz, rx, pal.field);
        stroke_rounded_rect(
            surf,
            x,
            by,
            bsz,
            bsz,
            rx,
            px1,
            if hovered { pal.accent } else { pal.field_border },
        );
    }
    let lx = x + bsz + s(8, scale);
    let (asc, desc, _) = text.line_metrics(11.5, scale, FontRole::UiRegular);
    let ty = y + (row_h + asc - desc) / 2;
    let fg = if enabled { pal.text } else { pal.text_disabled };
    let tw = text.measure_width(label, 11.5, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        lx,
        ty,
        lx + tw + s(8, scale),
        label,
        11.5,
        scale,
        FontRole::UiRegular,
        fg,
    );
    HitRect::new(x, y, bsz + s(8, scale) + tw + s(4, scale), row_h)
}

#[allow(clippy::too_many_arguments)]
fn draw_radio(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    label: &str,
    checked: bool,
    enabled: bool,
    pal: &Palette,
    scale: f32,
) -> HitRect {
    let dsz = s(16, scale);
    let row_h = s(22, scale).max(dsz);
    let cx = x as f32 + dsz as f32 * 0.5;
    let cy = y as f32 + row_h as f32 * 0.5;
    let r = dsz as f32 * 0.46;
    let sw = (1.25 * scale).max(1.0);
    if !enabled {
        fill_circle_aa(surf, cx, cy, r, pal.surface_alt);
        stroke_circle_aa(surf, cx, cy, r, sw, pal.border);
    } else if checked {
        fill_circle_aa(surf, cx, cy, r, pal.field);
        stroke_circle_aa(surf, cx, cy, r, (1.6 * scale).max(1.4), pal.accent);
        fill_circle_aa(surf, cx, cy, r * 0.48, pal.accent);
    } else {
        fill_circle_aa(surf, cx, cy, r, pal.field);
        stroke_circle_aa(surf, cx, cy, r, sw, pal.field_border);
    }
    let lx = x + dsz + s(8, scale);
    let (asc, desc, _) = text.line_metrics(11.5, scale, FontRole::UiRegular);
    let ty = y + (row_h + asc - desc) / 2;
    let fg = if enabled { pal.text } else { pal.text_disabled };
    let tw = text.measure_width(label, 11.5, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        lx,
        ty,
        lx + tw + s(8, scale),
        label,
        11.5,
        scale,
        FontRole::UiRegular,
        fg,
    );
    HitRect::new(x, y, dsz + s(8, scale) + tw + s(4, scale), row_h)
}

#[allow(clippy::too_many_arguments)]
fn draw_modern_slider(
    surf: &mut ShmSurface,
    rect: HitRect,
    value: i32,
    pal: &Palette,
    scale: f32,
    enabled: bool,
    muted: bool,
    hovered: bool,
    compact: bool,
) {
    let v = value.clamp(0, 100);
    let thumb_r = if compact {
        ((if hovered { 5.5 } else { 4.8 }) * scale).max(4.0)
    } else {
        ((if hovered { 6.8 } else { 5.8 }) * scale).max(5.0)
    };
    let pad = s(6, scale).max(thumb_r.ceil() as i32);
    let track_x = rect.x + pad;
    let track_w = (rect.w - 2 * pad).max(4);
    let track_h = s(if compact { 4 } else { 5 }, scale).max(3);
    let track_y = rect.y + (rect.h - track_h) / 2;
    let track_rx = track_h / 2;

    fill_rounded_rect(surf, track_x, track_y, track_w, track_h, track_rx, pal.slider_track);

    let frac = v as f32 / 100.0;
    let fill_w = (track_w as f32 * frac).round() as i32;
    let fill_col = if !enabled {
        pal.text_disabled
    } else if muted {
        pal.text_muted
    } else {
        pal.accent
    };
    if fill_w > 0 {
        fill_rounded_rect(surf, track_x, track_y, fill_w.min(track_w), track_h, track_rx, fill_col);
    }

    let cx = (track_x as f32 + track_w as f32 * frac)
        .clamp(track_x as f32, (track_x + track_w) as f32);
    let cy = rect.y as f32 + rect.h as f32 * 0.5;
    let ring_w = (1.5 * scale).max(1.0);
    let thumb_col = if !enabled {
        pal.text_disabled
    } else if muted {
        pal.text_muted
    } else if hovered {
        pal.accent_hover
    } else {
        pal.accent
    };
    fill_circle_aa(surf, cx, cy, thumb_r + ring_w, pal.slider_thumb_ring);
    fill_circle_aa(surf, cx, cy, thumb_r, thumb_col);
}

pub fn slider_value_from_x(rect: HitRect, px: i32, scale: f32) -> i32 {
    let pad = s(6, scale).max(4);
    let track_x = rect.x + pad;
    let track_w = (rect.w - 2 * pad).max(1);
    let frac = ((px - track_x) as f32 / track_w as f32).clamp(0.0, 1.0);
    (frac * 100.0).round() as i32
}

#[allow(clippy::too_many_arguments)]
fn draw_vu_bar(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, level: f32, pal: &Palette) {
    if w <= 0 || h <= 0 {
        return;
    }
    let rx = (h / 2).max(1);
    fill_rounded_rect(surf, x, y, w, h, rx, pal.vu_track);
    let lv = level.clamp(0.0, 1.0);
    let fill_w = (w as f32 * lv).round() as i32;
    if fill_w <= 1 {
        return;
    }
    let z1 = ((w as f32) * 0.70).round() as i32;
    let z2 = ((w as f32) * 0.88).round() as i32;
    let w1 = fill_w.min(z1);
    if w1 > 0 {
        fill_rounded_rect(surf, x, y, w1, h, rx, pal.emerald);
    }
    if fill_w > z1 {
        let w2 = (fill_w.min(z2) - z1).max(0);
        if w2 > 0 {
            surf.fill_rect(x + z1, y, w2, h, pal.amber);
        }
    }
    if fill_w > z2 {
        let w3 = (fill_w - z2).max(0);
        if w3 > 0 {
            fill_rounded_rect(surf, x + z2, y, w3, h, rx, pal.danger);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_scrollbar(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scroll: i32,
    content_h: i32,
    view_h: i32,
    pal: &Palette,
    scale: f32,
    hovered: bool,
) -> Option<VScrollbar> {
    let min_hit_w = (14.0 * scale).round() as i32;
    let sb = VScrollbar::compute(
        x,
        y,
        w,
        h,
        view_h,
        content_h,
        scroll,
        s(28, scale),
        min_hit_w,
    )?;
    surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll_track);
    let pad = s(2, scale).max(1);
    let tw = (sb.track_w - 2 * pad).max(4);
    let col = if hovered {
        pal.scroll_handle_hover
    } else {
        pal.scroll_handle
    };
    fill_rounded_rect(surf, sb.track_x + pad, sb.thumb_y, tw, sb.thumb_h, tw / 2, col);
    Some(sb)
}

#[allow(clippy::too_many_arguments)]
fn draw_segmented_pills<T: Copy + PartialEq>(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    items: &[(T, &str, i32)], // (id, label, min_logical_w)
    active: T,
    hovered: Option<T>,
    tray_x: i32,
    tray_y: i32,
    tray_h: i32,
    pal: &Palette,
    scale: f32,
) -> (HitRect, Vec<(HitRect, T)>) {
    let px1 = s(1, scale).max(1);
    let pad = s(3, scale);
    let gap = s(2, scale);
    let pill_h = (tray_h - 2 * pad).max(s(22, scale));
    let pill_y = tray_y + pad;

    let mut widths = Vec::with_capacity(items.len());
    let mut total_w = 2 * pad;
    for (i, &(_, lbl, min_lw)) in items.iter().enumerate() {
        let tw = text.measure_width(lbl, 11.0, scale, FontRole::UiBold);
        let pw = s(min_lw, scale).max(tw + s(16, scale));
        widths.push(pw);
        total_w += pw;
        if i + 1 < items.len() {
            total_w += gap;
        }
    }

    let tray_r = HitRect::new(tray_x, tray_y, total_w, tray_h);
    fill_rounded_rect(surf, tray_r.x, tray_r.y, tray_r.w, tray_r.h, s(8, scale), pal.surface_alt);
    stroke_rounded_rect(surf, tray_r.x, tray_r.y, tray_r.w, tray_r.h, s(8, scale), px1, pal.border);

    let (asc, desc, _) = text.line_metrics(11.0, scale, FontRole::UiBold);
    let mut cx = tray_x + pad;
    let mut out = Vec::with_capacity(items.len());

    for (&(id, lbl, _), &pw) in items.iter().zip(widths.iter()) {
        let pr = HitRect::new(cx, pill_y, pw, pill_h);
        let is_act = id == active;
        let is_hov = !is_act && hovered == Some(id);
        let role = if is_act { FontRole::UiBold } else { FontRole::UiRegular };
        if is_act {
            fill_rounded_rect(surf, pr.x, pr.y, pr.w, pr.h, s(6, scale), pal.accent);
        } else if is_hov {
            fill_rounded_rect(surf, pr.x, pr.y, pr.w, pr.h, s(6, scale), pal.pill_hover);
        }
        let fg = if is_act {
            (255, 255, 255)
        } else if is_hov {
            pal.text
        } else {
            pal.text_muted
        };
        let tw = text.measure_width(lbl, 11.0, scale, role);
        let tx = pr.x + ((pr.w - tw) / 2).max(s(4, scale));
        let ty = pr.y + (pr.h + asc - desc) / 2;
        surf.draw_text(text, tx, ty, pr.x + pr.w - s(4, scale), lbl, 11.0, scale, role, fg);
        out.push((pr, id));
        cx += pw + gap;
    }

    (tray_r, out)
}

#[allow(clippy::too_many_arguments)]
fn draw_filter_chip(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    label: &str,
    active: bool,
    hovered: bool,
    pal: &Palette,
    scale: f32,
) -> HitRect {
    let pt = 10.0;
    let h = s(22, scale);
    let pad_l = s(8, scale);
    let pad_r = s(9, scale);
    let dot_d = s(6, scale);
    let tw = text.measure_width(label, pt, scale, FontRole::UiRegular);
    let w = pad_l + dot_d + s(6, scale) + tw + pad_r;
    let rx = h / 2;
    let px1 = s(1, scale).max(1);

    let (bg, border, fg, dot_col) = if active {
        (
            if hovered { pal.pill_hover } else { pal.card },
            if hovered { pal.accent } else { pal.border_strong },
            pal.text,
            pal.emerald,
        )
    } else {
        (
            if hovered { pal.pill_bg } else { pal.surface_alt },
            pal.border,
            pal.text_muted,
            pal.text_disabled,
        )
    };
    fill_rounded_rect(surf, x, y, w, h, rx, bg);
    stroke_rounded_rect(surf, x, y, w, h, rx, px1, border);
    fill_circle_aa(
        surf,
        x as f32 + pad_l as f32 + dot_d as f32 * 0.5,
        y as f32 + h as f32 * 0.5,
        dot_d as f32 * 0.5,
        dot_col,
    );
    let (asc, desc, _) = text.line_metrics(pt, scale, FontRole::UiRegular);
    let ty = y + (h + asc - desc) / 2;
    surf.draw_text(
        text,
        x + pad_l + dot_d + s(6, scale),
        ty,
        x + w - s(4, scale),
        label,
        pt,
        scale,
        FontRole::UiRegular,
        fg,
    );
    HitRect::new(x, y, w, h)
}

// ---------------------------------------------------------------------------
// Device Filtering & Subtitle Helpers
// ---------------------------------------------------------------------------

pub fn shown_devices<'a>(
    snap: &'a Snapshot,
    dir: Direction,
    settings: &SoundSettings,
) -> Vec<&'a pa::Device> {
    snap.devices(dir)
        .iter()
        .filter(|d| {
            if d.disabled && !settings.show_disabled {
                return false;
            }
            if d.unplugged() && !settings.show_disconnected {
                return false;
            }
            true
        })
        .collect()
}

fn device_subtitle(dev: &pa::Device, snap: &Snapshot) -> String {
    let ctrl = dev.controller(&snap.cards);
    let port_desc = dev
        .port(None)
        .map(|p| p.description.as_str())
        .filter(|s| !s.is_empty());
    match port_desc {
        Some(pd) if !ctrl.eq_ignore_ascii_case(pd) => format!("{ctrl} \u{00b7} {pd}"),
        _ => ctrl,
    }
}

// ---------------------------------------------------------------------------
// Main Audio Center Renderer
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn render_main_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut SoundIconCache,
    state: &MainViewState,
    snap: Option<&Snapshot>,
    settings: &SoundSettings,
    scheme_model: &SchemeModel,
    devmgr_available: bool,
    pal: &Palette,
    scale: f32,
) -> MainLayout {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let px1 = s(1, scale).max(1);
    let mut layout = MainLayout::default();

    surf.clear(pal.canvas);

    // -----------------------------------------------------------------------
    // 1. Sleek Top Header & Segmented Pill Navigation Bar
    // -----------------------------------------------------------------------
    let header_h = s(56, scale);
    surf.fill_rect(0, 0, w, header_h, pal.header);
    surf.fill_rect(0, header_h - px1, w, px1, pal.border);
    layout.hits.push((HitRect::new(0, 0, w, header_h), MainHit::TabBarBg));

    // Left brand mark (strict 90-deg NFUA 3x3 sharp squares) + title
    let logo_sz = s(18, scale);
    let logo_x = s(16, scale);
    let logo_y = (header_h - logo_sz) / 2;
    surf.draw_nfua_logo_3x3(logo_x, logo_y, logo_sz);

    let (asc_h, desc_h, _) = text.line_metrics(13.5, scale, FontRole::UiBold);
    let title_x = logo_x + logo_sz + s(9, scale);
    let title_y = (header_h + asc_h - desc_h) / 2;
    surf.draw_text(
        text,
        title_x,
        title_y,
        title_x + s(130, scale),
        "Audio Center",
        13.5,
        scale,
        FontRole::UiBold,
        pal.text,
    );

    // Right-aligned 5-pill segmented navigation bar
    let nav_spec = [
        (MainTab::Playback, "Output", 70),
        (MainTab::Recording, "Input", 62),
        (MainTab::Mixer, "Apps & Mixer", 102),
        (MainTab::Profiles, "Profiles & Cards", 124),
        (MainTab::Sounds, "Sounds", 70),
    ];
    let pad = s(3, scale);
    let gap = s(2, scale);
    let mut nav_total_w = 2 * pad;
    for (i, &(_, lbl, min_lw)) in nav_spec.iter().enumerate() {
        let tw = text.measure_width(lbl, 11.0, scale, FontRole::UiBold);
        nav_total_w += s(min_lw, scale).max(tw + s(16, scale));
        if i + 1 < nav_spec.len() {
            nav_total_w += gap;
        }
    }
    let tray_h = s(34, scale);
    let tray_y = (header_h - tray_h) / 2;
    let tray_x = (w - s(16, scale) - nav_total_w).max(title_x + s(106, scale));
    let hov_tab = match state.hover_hit {
        Some(MainHit::Tab(t)) => Some(t),
        _ => None,
    };
    let (_, tab_rects) = draw_segmented_pills(
        surf,
        text,
        &nav_spec,
        state.tab,
        hov_tab,
        tray_x,
        tray_y,
        tray_h,
        pal,
        scale,
    );
    for (r, tid) in tab_rects {
        layout.hits.push((r, MainHit::Tab(tid)));
    }

    // -----------------------------------------------------------------------
    // 2. Content Body Region
    // -----------------------------------------------------------------------
    let footer_h = s(44, scale);
    let body_x = s(16, scale);
    let body_y = header_h + s(12, scale);
    let body_w = (w - s(32, scale)).max(100);
    let body_bottom = h - footer_h - s(10, scale);
    let body_h = (body_bottom - body_y).max(60);

    let (asc, desc, lh_raw) = text.line_metrics(11.5, scale, FontRole::UiRegular);
    let lh = lh_raw.max(s(16, scale));

    match state.tab {
        MainTab::Playback | MainTab::Recording => {
            let dir = state.tab.direction().unwrap();
            let devs = snap
                .map(|sn| shown_devices(sn, dir, settings))
                .unwrap_or_default();

            // Sub-header: section title + filter chips
            let sub_h = s(24, scale);
            let sec_label = if dir == Direction::Playback {
                format!("Output Devices ({})", devs.len())
            } else {
                format!("Input Devices ({})", devs.len())
            };
            let (asc_s, desc_s, _) = text.line_metrics(11.5, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                body_x,
                body_y + (sub_h + asc_s - desc_s) / 2,
                body_x + body_w / 2,
                &sec_label,
                11.5,
                scale,
                FontRole::UiBold,
                pal.text_muted,
            );

            // Right-aligned filter chips
            let dis_lbl = "Show Disabled";
            let unp_lbl = "Show Disconnected";
            let unp_w = s(8 + 6 + 6 + 9, scale)
                + text.measure_width(unp_lbl, 10.0, scale, FontRole::UiRegular);
            let dis_w = s(8 + 6 + 6 + 9, scale)
                + text.measure_width(dis_lbl, 10.0, scale, FontRole::UiRegular);
            let unp_x = body_x + body_w - unp_w;
            let dis_x = unp_x - s(8, scale) - dis_w;
            let chip_y = body_y + (sub_h - s(22, scale)) / 2;
            let r_dis = draw_filter_chip(
                surf,
                text,
                dis_x,
                chip_y,
                dis_lbl,
                settings.show_disabled,
                state.hover_hit == Some(MainHit::ToggleShowDisabled),
                pal,
                scale,
            );
            let r_unp = draw_filter_chip(
                surf,
                text,
                unp_x,
                chip_y,
                unp_lbl,
                settings.show_disconnected,
                state.hover_hit == Some(MainHit::ToggleShowDisconnected),
                pal,
                scale,
            );
            layout.hits.push((r_dis, MainHit::ToggleShowDisabled));
            layout.hits.push((r_unp, MainHit::ToggleShowDisconnected));

            // Scrollable cards viewport (reserve bottom option card on Output tab for BT A2DP lock)
            let bt_card_h = if dir == Direction::Playback { s(38, scale) } else { 0 };
            let bt_gap = if dir == Direction::Playback { s(10, scale) } else { 0 };
            let list_y = body_y + sub_h + s(10, scale);
            let list_h = (body_bottom - list_y - bt_card_h - bt_gap).max(s(60, scale));
            let list_r = HitRect::new(body_x, list_y, body_w, list_h);
            layout.device_list_rect = Some(list_r);
            layout.hits.push((list_r, MainHit::DeviceListBg(dir)));

            let card_h = s(88, scale);
            let card_gap = s(10, scale);
            let stride = card_h + card_gap;
            let total_h = if devs.is_empty() {
                0
            } else {
                (devs.len() as i32) * stride - card_gap
            };
            let need_sb = total_h > list_h;
            let sb_w = if need_sb { s(12, scale) } else { 0 };
            let content_w = (body_w - sb_w - if need_sb { s(6, scale) } else { 0 }).max(100);
            let max_scroll = (total_h - list_h).max(0);
            layout.device_scroll_max = max_scroll;
            let scroll = match dir {
                Direction::Playback => state.scroll_playback,
                Direction::Recording => state.scroll_recording,
            }
            .clamp(0, max_scroll);

            if devs.is_empty() {
                let empty_h = s(110, scale).min(list_h);
                let ey = list_y + (list_h - empty_h) / 2;
                fill_rounded_rect(surf, body_x, ey, content_w, empty_h, s(8, scale), pal.card);
                stroke_rounded_rect(surf, body_x, ey, content_w, empty_h, s(8, scale), px1, pal.border);
                let msg = if let Some(ref err) = state.error {
                    format!("The sound server does not answer.\n{err}")
                } else if snap.is_some() {
                    "No audio devices match the current filters.".to_string()
                } else {
                    "Reading audio devices...".to_string()
                };
                let lines = wrap_lines(text, &msg, content_w - s(32, scale), 12.0, scale, FontRole::UiRegular);
                let block_h = (lines.len() as i32) * lh;
                let mut cy = ey + (empty_h - block_h) / 2;
                for ln in &lines {
                    let tw = text.measure_width(ln, 12.0, scale, FontRole::UiRegular);
                    surf.draw_text(
                        text,
                        body_x + ((content_w - tw) / 2).max(s(12, scale)),
                        cy + asc,
                        body_x + content_w - s(12, scale),
                        ln,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text_muted,
                    );
                    cy += lh;
                }
            } else if let Some(sn) = snap {
                let sel_key = state.selected_key(dir);
                let rx_card = s(8, scale);
                let tile_sz = s(44, scale);
                let icon_sz = s(28, scale) as u32;
                let col1_w = s(104, scale);
                let col2_w = s(78, scale);
                let btn_gap = s(6, scale);
                let btn_h = s(26, scale);
                let right_w = col1_w + btn_gap + col2_w;

                for (i, d) in devs.iter().enumerate() {
                    let cy = list_y + (i as i32) * stride - scroll;
                    if cy + card_h <= list_y || cy >= list_y + list_h {
                        continue;
                    }
                    // Skip partially clipped cards only if outside viewport bounds
                    if cy < list_y - s(2, scale) || cy + card_h > list_y + list_h + s(2, scale) {
                        // Draw clipped shell cleanly if partially visible
                        let vis_y0 = cy.max(list_y);
                        let vis_y1 = (cy + card_h).min(list_y + list_h);
                        let cr = HitRect::new(body_x, vis_y0, content_w, vis_y1 - vis_y0);
                        surf.fill_rect(cr.x, cr.y, cr.w, cr.h, pal.card);
                        surf.stroke_rect(cr.x, cr.y, cr.w, cr.h, px1, pal.border);
                        layout.hits.push((cr, MainHit::DeviceCard(dir, i)));
                        continue;
                    }

                    let key = d.key();
                    let is_sel = sel_key == Some(key.as_str());
                    let is_hov = state.hover_hit == Some(MainHit::DeviceCard(dir, i));
                    let cr = HitRect::new(body_x, cy, content_w, card_h);
                    layout.hits.push((cr, MainHit::DeviceCard(dir, i)));

                    let card_bg = if is_sel {
                        pal.card_sel
                    } else if is_hov {
                        pal.card_hover
                    } else {
                        pal.card
                    };
                    let card_bdr = if is_sel {
                        pal.accent
                    } else if d.default {
                        pal.emerald_border
                    } else if is_hov {
                        pal.border_strong
                    } else {
                        pal.border
                    };
                    fill_rounded_rect(surf, cr.x, cr.y, cr.w, cr.h, rx_card, card_bg);
                    stroke_rounded_rect(surf, cr.x, cr.y, cr.w, cr.h, rx_card, px1, card_bdr);

                    // Left icon tile
                    let tile_x = cr.x + s(14, scale);
                    let tile_y = cr.y + (card_h - tile_sz) / 2;
                    let tile_bg = if d.default { pal.emerald_bg } else { pal.surface_alt };
                    let tile_bdr = if d.default { pal.emerald_border } else { pal.border };
                    fill_rounded_rect(surf, tile_x, tile_y, tile_sz, tile_sz, s(8, scale), tile_bg);
                    stroke_rounded_rect(surf, tile_x, tile_y, tile_sz, tile_sz, s(8, scale), px1, tile_bdr);
                    let ic = icons.device(d.icon(), icon_sz, "");
                    surf.blit_icon(
                        tile_x + (tile_sz - icon_sz as i32) / 2,
                        tile_y + (tile_sz - icon_sz as i32) / 2,
                        ic,
                    );

                    // Right action buttons (2x2 sleek grid)
                    let right_x = cr.x + cr.w - s(14, scale) - right_w;
                    let row1_y = cr.y + s(14, scale);
                    let row2_y = cr.y + s(48, scale);

                    // Button 1: Set Default / ✓ Default / Enable
                    let sd_r = HitRect::new(right_x, row1_y, col1_w, btn_h);
                    if d.default {
                        draw_pill_button(
                            surf,
                            text,
                            sd_r,
                            "\u{2713} Default",
                            pal,
                            scale,
                            PillStyle::Emerald,
                            true,
                            false,
                            false,
                        );
                    } else if d.disabled && d.card_name.is_some() {
                        draw_pill_button(
                            surf,
                            text,
                            sd_r,
                            "Enable",
                            pal,
                            scale,
                            PillStyle::Primary,
                            true,
                            state.hover_hit == Some(MainHit::CardToggleEnable(dir, i)),
                            state.pressed_hit == Some(MainHit::CardToggleEnable(dir, i)),
                        );
                        layout.hits.push((sd_r, MainHit::CardToggleEnable(dir, i)));
                    } else {
                        let can_def = !d.disabled && !d.unplugged();
                        draw_pill_button(
                            surf,
                            text,
                            sd_r,
                            if d.unplugged() { "Unplugged" } else { "Set Default" },
                            pal,
                            scale,
                            PillStyle::Primary,
                            can_def,
                            state.hover_hit == Some(MainHit::CardSetDefault(dir, i)),
                            state.pressed_hit == Some(MainHit::CardSetDefault(dir, i)),
                        );
                        if can_def {
                            layout.hits.push((sd_r, MainHit::CardSetDefault(dir, i)));
                        }
                    }

                    // Button 2: Properties
                    let prop_r = HitRect::new(right_x + col1_w + btn_gap, row1_y, col2_w, btn_h);
                    draw_pill_button(
                        surf,
                        text,
                        prop_r,
                        "Properties",
                        pal,
                        scale,
                        PillStyle::Secondary,
                        true,
                        state.hover_hit == Some(MainHit::CardProperties(dir, i)),
                        state.pressed_hit == Some(MainHit::CardProperties(dir, i)),
                    );
                    layout.hits.push((prop_r, MainHit::CardProperties(dir, i)));

                    // Button 3: Test (Output) / Listen (Input)
                    let aux_r = HitRect::new(right_x, row2_y, col1_w, btn_h);
                    if dir == Direction::Playback {
                        let can_test = !d.disabled && !d.unplugged();
                        draw_pill_button(
                            surf,
                            text,
                            aux_r,
                            "Test",
                            pal,
                            scale,
                            PillStyle::Secondary,
                            can_test,
                            state.hover_hit == Some(MainHit::CardTest(i)),
                            state.pressed_hit == Some(MainHit::CardTest(i)),
                        );
                        if can_test {
                            layout.hits.push((aux_r, MainHit::CardTest(i)));
                        }
                    } else {
                        let can_listen = !d.disabled && !d.unplugged();
                        let listening = can_listen && sn.loopback(&d.name).is_some();
                        draw_pill_button(
                            surf,
                            text,
                            aux_r,
                            if listening { "Listen: On" } else { "Listen" },
                            pal,
                            scale,
                            if listening { PillStyle::Emerald } else { PillStyle::Secondary },
                            can_listen,
                            state.hover_hit == Some(MainHit::CardListenToggle(i)),
                            state.pressed_hit == Some(MainHit::CardListenToggle(i)),
                        );
                        if can_listen {
                            layout.hits.push((aux_r, MainHit::CardListenToggle(i)));
                        }
                    }

                    // Button 4: Disable / Enable (when card-backed)
                    let dis_r = HitRect::new(right_x + col1_w + btn_gap, row2_y, col2_w, btn_h);
                    let has_card = d.card_name.is_some();
                    draw_pill_button(
                        surf,
                        text,
                        dis_r,
                        if d.disabled { "Enable" } else { "Disable" },
                        pal,
                        scale,
                        PillStyle::Ghost,
                        has_card,
                        state.hover_hit == Some(MainHit::CardToggleEnable(dir, i)),
                        state.pressed_hit == Some(MainHit::CardToggleEnable(dir, i)),
                    );
                    if has_card {
                        layout.hits.push((dis_r, MainHit::CardToggleEnable(dir, i)));
                    }

                    // Middle section: Title + Badge, Subtitle, Inline Volume Slider + Mute + %, VU meter
                    let mid_x = tile_x + tile_sz + s(12, scale);
                    let mid_w = (right_x - s(16, scale) - mid_x).max(80);

                    // Line 1: Title + Status Badge
                    let badge_spec: Option<(&str, Rgb, Rgb, Rgb)> = if d.default {
                        Some(("Default", pal.emerald_bg, pal.emerald_border, pal.emerald))
                    } else if d.disabled {
                        Some(("Disabled", pal.surface_alt, pal.border, pal.text_disabled))
                    } else if d.unplugged() {
                        Some(("Unplugged", pal.danger_bg, pal.danger_border, pal.danger))
                    } else {
                        None
                    };
                    let badge_reserve = badge_spec
                        .map(|(lbl, _, _, _)| {
                            text.measure_width(lbl, 9.5, scale, FontRole::UiBold) + s(22, scale)
                        })
                        .unwrap_or(0);
                    let title_str = d.title(&sn.cards);
                    let title_el = elide_text(
                        text,
                        &title_str,
                        (mid_w - badge_reserve).max(40),
                        12.5,
                        scale,
                        FontRole::UiBold,
                    );
                    let (asc_t, _desc_t, _) = text.line_metrics(12.5, scale, FontRole::UiBold);
                    let title_col = if d.disabled { pal.text_disabled } else { pal.text };
                    surf.draw_text(
                        text,
                        mid_x,
                        cr.y + s(11, scale) + asc_t,
                        mid_x + mid_w,
                        &title_el,
                        12.5,
                        scale,
                        FontRole::UiBold,
                        title_col,
                    );
                    if let Some((blbl, bbg, bbdr, bfg)) = badge_spec {
                        let tw_title = text.measure_width(&title_el, 12.5, scale, FontRole::UiBold);
                        let bx = (mid_x + tw_title + s(8, scale)).min(mid_x + mid_w - badge_reserve + s(8, scale));
                        draw_badge_pill(surf, text, bx, cr.y + s(10, scale), blbl, bbg, bbdr, bfg, scale);
                    }

                    // Line 2: Controller · Active Port subtitle
                    let sub_str = device_subtitle(d, sn);
                    let sub_el = elide_text(text, &sub_str, mid_w, 10.5, scale, FontRole::UiRegular);
                    let (asc_sub, _, _) = text.line_metrics(10.5, scale, FontRole::UiRegular);
                    surf.draw_text(
                        text,
                        mid_x,
                        cr.y + s(31, scale) + asc_sub,
                        mid_x + mid_w,
                        &sub_el,
                        10.5,
                        scale,
                        FontRole::UiRegular,
                        if d.disabled { pal.text_disabled } else { pal.text_muted },
                    );

                    // Line 3: Mute button + Live Draggable Volume Slider + % Readout
                    let ctrl_y = cr.y + s(50, scale);
                    let ctrl_h = s(22, scale);
                    let mute_w = s(24, scale);
                    let pct_w = s(40, scale);
                    let mute_r = HitRect::new(mid_x, ctrl_y, mute_w, ctrl_h);
                    let sl_x = mid_x + mute_w + s(6, scale);
                    let sl_w = (mid_w - mute_w - s(6, scale) - pct_w - s(6, scale)).max(40);
                    let sl_r = HitRect::new(sl_x, ctrl_y, sl_w, ctrl_h);

                    let live_vol = match &state.dragging_device_vol {
                        Some((dk, v)) if dk == &key => *v,
                        _ => d.volume(),
                    };
                    let can_vol = !d.disabled;

                    // Mute icon button
                    let mute_hov = can_vol && state.hover_hit == Some(MainHit::DeviceMute(dir, i));
                    let mute_bg = if !can_vol {
                        pal.surface_alt
                    } else if d.mute {
                        pal.danger_bg
                    } else if mute_hov {
                        pal.pill_hover
                    } else {
                        pal.surface_alt
                    };
                    let mute_bdr = if !can_vol {
                        pal.border
                    } else if d.mute {
                        pal.danger_border
                    } else if mute_hov {
                        pal.border_strong
                    } else {
                        pal.border
                    };
                    fill_rounded_rect(surf, mute_r.x, mute_r.y, mute_r.w, mute_r.h, s(5, scale), mute_bg);
                    stroke_rounded_rect(surf, mute_r.x, mute_r.y, mute_r.w, mute_r.h, s(5, scale), px1, mute_bdr);
                    let gsz = s(15, scale) as u32;
                    let spk = icons.speaker_glyph(
                        gsz,
                        if !can_vol {
                            pal.text_disabled
                        } else if d.mute {
                            pal.danger
                        } else {
                            pal.text
                        },
                        d.mute,
                    );
                    surf.blit_icon(
                        mute_r.x + (mute_r.w - gsz as i32) / 2,
                        mute_r.y + (mute_r.h - gsz as i32) / 2,
                        spk,
                    );
                    if can_vol {
                        layout.hits.push((mute_r, MainHit::DeviceMute(dir, i)));
                    }

                    // Inline volume slider
                    let sl_hov = can_vol
                        && (state.hover_hit == Some(MainHit::DeviceSlider(dir, i))
                            || state.dragging_device_vol.as_ref().is_some_and(|(dk, _)| dk == &key));
                    draw_modern_slider(
                        surf,
                        sl_r,
                        live_vol.clamp(0, 100),
                        pal,
                        scale,
                        can_vol,
                        d.mute,
                        sl_hov,
                        true,
                    );
                    if can_vol {
                        layout.device_slider_rects.push((key.clone(), sl_r));
                        layout.hits.push((sl_r, MainHit::DeviceSlider(dir, i)));
                    }

                    // Percentage readout
                    let pct_txt = if d.disabled {
                        "\u{2014}".to_string()
                    } else if d.mute {
                        "Muted".to_string()
                    } else {
                        format!("{live_vol}%")
                    };
                    let pct_col = if d.disabled {
                        pal.text_disabled
                    } else if d.mute {
                        pal.danger
                    } else {
                        pal.text
                    };
                    let (asc_p, desc_p, _) = text.line_metrics(10.5, scale, FontRole::UiBold);
                    let ptw = text.measure_width(&pct_txt, 10.5, scale, FontRole::UiBold);
                    surf.draw_text(
                        text,
                        mid_x + mid_w - ptw,
                        ctrl_y + (ctrl_h + asc_p - desc_p) / 2,
                        mid_x + mid_w + s(2, scale),
                        &pct_txt,
                        10.5,
                        scale,
                        FontRole::UiBold,
                        pct_col,
                    );

                    // Line 4: Live horizontal peak VU meter bar right under slider
                    let vu_level = if d.disabled || d.mute {
                        0.0
                    } else {
                        state.levels.get(&key).copied().unwrap_or(0.0)
                    };
                    let vu_pad = s(6, scale);
                    draw_vu_bar(
                        surf,
                        sl_r.x + vu_pad,
                        cr.y + s(76, scale),
                        (sl_r.w - 2 * vu_pad).max(16),
                        s(4, scale).max(3),
                        vu_level,
                        pal,
                    );
                }
            }

            if need_sb {
                let sb_x = body_x + body_w - sb_w;
                if let Some(sb) = draw_scrollbar(
                    surf,
                    sb_x,
                    list_y,
                    sb_w,
                    list_h,
                    scroll,
                    total_h,
                    list_h,
                    pal,
                    scale,
                    state.hover_hit == Some(MainHit::DeviceScroll(dir))
                        || state.pressed_hit == Some(MainHit::DeviceScroll(dir)),
                ) {
                    layout.device_scroll_thumb = Some(sb);
                    layout.hits.push((
                        HitRect::new(sb.hit_x, sb.track_y, sb.hit_w, sb.track_h),
                        MainHit::DeviceScroll(dir),
                    ));
                }
            }

            if dir == Direction::Playback && bt_card_h > 0 {
                let bt_y = list_y + list_h + bt_gap;
                let bt_r = HitRect::new(body_x, bt_y, body_w, bt_card_h);
                let bt_hov = state.hover_hit == Some(MainHit::ToggleBtStereoLock);
                fill_rounded_rect(surf, bt_r.x, bt_r.y, bt_r.w, bt_r.h, s(8, scale), pal.card);
                stroke_rounded_rect(
                    surf,
                    bt_r.x,
                    bt_r.y,
                    bt_r.w,
                    bt_r.h,
                    s(8, scale),
                    px1,
                    if bt_hov { pal.accent } else { pal.border },
                );
                let cb_y = bt_y + (bt_card_h - s(22, scale)) / 2;
                let _ = draw_checkbox(
                    surf,
                    text,
                    body_x + s(12, scale),
                    cb_y,
                    "Lock Bluetooth headphones to High-Quality Stereo (don't drop to mono headset mic)",
                    state.bt_stereo_lock,
                    true,
                    bt_hov,
                    pal,
                    scale,
                );
                layout.hits.push((bt_r, MainHit::ToggleBtStereoLock));
            }
        }

        MainTab::Mixer => {
            let streams = snap.map(|sn| sn.sink_inputs.as_slice()).unwrap_or(&[]);
            let idle = snap.map(Snapshot::idle_routes).unwrap_or_default();
            let cards = streams.len() + idle.len();
            let sub_h = s(24, scale);
            let sec_label = format!("Active Audio Streams ({})", streams.len());
            let (asc_s, desc_s, _) = text.line_metrics(11.5, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                body_x,
                body_y + (sub_h + asc_s - desc_s) / 2,
                body_x + body_w / 2,
                &sec_label,
                11.5,
                scale,
                FontRole::UiBold,
                pal.text_muted,
            );
            let hint = "Per-app volume and mute; output choices are remembered";
            let hw = text.measure_width(hint, 10.5, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                body_x + body_w - hw,
                body_y + (sub_h + asc_s - desc_s) / 2,
                body_x + body_w,
                hint,
                10.5,
                scale,
                FontRole::UiRegular,
                pal.text_muted,
            );

            let list_y = body_y + sub_h + s(10, scale);
            let list_h = (body_bottom - list_y).max(s(60, scale));
            let list_r = HitRect::new(body_x, list_y, body_w, list_h);
            layout.mixer_list_rect = Some(list_r);

            let card_h = s(84, scale);
            let card_gap = s(10, scale);
            let stride = card_h + card_gap;
            let total_h = if cards == 0 {
                0
            } else {
                (cards as i32) * stride - card_gap
            };
            let need_sb = total_h > list_h;
            let sb_w = if need_sb { s(12, scale) } else { 0 };
            let content_w = (body_w - sb_w - if need_sb { s(6, scale) } else { 0 }).max(100);
            let max_scroll = (total_h - list_h).max(0);
            layout.mixer_scroll_max = max_scroll;
            let scroll = state.scroll_mixer.clamp(0, max_scroll);

            if cards == 0 {
                let empty_h = s(148, scale).min(list_h);
                let ey = list_y + (list_h - empty_h) / 2;
                fill_rounded_rect(surf, body_x, ey, content_w, empty_h, s(8, scale), pal.card);
                stroke_rounded_rect(surf, body_x, ey, content_w, empty_h, s(8, scale), px1, pal.border);
                let isz = s(32, scale) as u32;
                let app_ic = icons.device("app", isz, "");
                surf.blit_icon(body_x + (content_w - isz as i32) / 2, ey + s(20, scale), app_ic);
                let heading = "No applications are currently playing audio";
                let htw = text.measure_width(heading, 12.5, scale, FontRole::UiBold);
                let (ah, _, _) = text.line_metrics(12.5, scale, FontRole::UiBold);
                surf.draw_text(
                    text,
                    body_x + ((content_w - htw) / 2).max(s(12, scale)),
                    ey + s(62, scale) + ah,
                    body_x + content_w - s(12, scale),
                    heading,
                    12.5,
                    scale,
                    FontRole::UiBold,
                    pal.text,
                );
                let sub = "Start playback in a browser, media player, or game to adjust its per-app level or route it to any output device.";
                let lines = wrap_lines(text, sub, (content_w - s(64, scale)).min(s(480, scale)), 11.0, scale, FontRole::UiRegular);
                let mut cy = ey + s(88, scale);
                for ln in &lines {
                    let tw = text.measure_width(ln, 11.0, scale, FontRole::UiRegular);
                    surf.draw_text(
                        text,
                        body_x + ((content_w - tw) / 2).max(s(12, scale)),
                        cy + asc,
                        body_x + content_w - s(12, scale),
                        ln,
                        11.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text_muted,
                    );
                    cy += lh;
                }
            } else if let Some(sn) = snap {
                let rx_card = s(8, scale);
                let tile_sz = s(40, scale);
                let icon_sz = s(24, scale) as u32;
                let right_w = s(196, scale);

                for (i, si) in streams.iter().enumerate() {
                    let cy = list_y + (i as i32) * stride - scroll;
                    if cy + card_h <= list_y || cy >= list_y + list_h {
                        continue;
                    }
                    if cy < list_y - s(2, scale) || cy + card_h > list_y + list_h + s(2, scale) {
                        let vis_y0 = cy.max(list_y);
                        let vis_y1 = (cy + card_h).min(list_y + list_h);
                        surf.fill_rect(body_x, vis_y0, content_w, vis_y1 - vis_y0, pal.card);
                        surf.stroke_rect(body_x, vis_y0, content_w, vis_y1 - vis_y0, px1, pal.border);
                        continue;
                    }
                    let cr = HitRect::new(body_x, cy, content_w, card_h);
                    fill_rounded_rect(surf, cr.x, cr.y, cr.w, cr.h, rx_card, pal.card);
                    stroke_rounded_rect(surf, cr.x, cr.y, cr.w, cr.h, rx_card, px1, pal.border);

                    let tile_x = cr.x + s(14, scale);
                    let tile_y = cr.y + (card_h - tile_sz) / 2;
                    fill_rounded_rect(surf, tile_x, tile_y, tile_sz, tile_sz, s(8, scale), pal.surface_alt);
                    stroke_rounded_rect(surf, tile_x, tile_y, tile_sz, tile_sz, s(8, scale), px1, pal.border);
                    let ic = icons.device("app", icon_sz, "");
                    surf.blit_icon(
                        tile_x + (tile_sz - icon_sz as i32) / 2,
                        tile_y + (tile_sz - icon_sz as i32) / 2,
                        ic,
                    );

                    // Right output device routing dropdown
                    let right_x = cr.x + cr.w - s(14, scale) - right_w;
                    let (asc_lbl, _, _) = text.line_metrics(9.5, scale, FontRole::UiBold);
                    surf.draw_text(
                        text,
                        right_x,
                        cr.y + s(16, scale) + asc_lbl,
                        right_x + right_w,
                        if sn.routes.contains_key(&si.route_key) {
                            "Output Device (remembered)"
                        } else {
                            "Output Device"
                        },
                        9.5,
                        scale,
                        FontRole::UiBold,
                        pal.text_muted,
                    );
                    let sink_lbl = si
                        .sink_index
                        .and_then(|idx| sn.sink_by_index(idx))
                        .map(|d| d.title(&sn.cards))
                        .unwrap_or_else(|| "Default Output".to_string());
                    let combo_r = HitRect::new(right_x, cr.y + s(34, scale), right_w, s(28, scale));
                    draw_combobox(
                        surf,
                        text,
                        combo_r,
                        &sink_lbl,
                        pal,
                        scale,
                        !sn.playback.is_empty(),
                        state.hover_hit == Some(MainHit::StreamOutputCombo(si.index)),
                    );
                    layout.stream_combo_rects.push((si.index, combo_r));
                    layout.hits.push((combo_r, MainHit::StreamOutputCombo(si.index)));

                    // Middle: App name + media subtitle + volume slider
                    let mid_x = tile_x + tile_sz + s(12, scale);
                    let mid_w = (right_x - s(16, scale) - mid_x).max(80);
                    let title = si.display_title();
                    let badge_res = if si.corked { s(62, scale) } else { 0 };
                    let title_el = elide_text(text, &title, (mid_w - badge_res).max(40), 12.5, scale, FontRole::UiBold);
                    let (asc_t, _, _) = text.line_metrics(12.5, scale, FontRole::UiBold);
                    surf.draw_text(
                        text,
                        mid_x,
                        cr.y + s(12, scale) + asc_t,
                        mid_x + mid_w,
                        &title_el,
                        12.5,
                        scale,
                        FontRole::UiBold,
                        pal.text,
                    );
                    if si.corked {
                        let tw_t = text.measure_width(&title_el, 12.5, scale, FontRole::UiBold);
                        draw_badge_pill(
                            surf,
                            text,
                            mid_x + tw_t + s(8, scale),
                            cr.y + s(11, scale),
                            "Paused",
                            pal.surface_alt,
                            pal.border,
                            pal.text_muted,
                            scale,
                        );
                    }

                    let media_sub = if !si.media_name.is_empty() && si.media_name != title {
                        si.media_name.clone()
                    } else if !si.binary.is_empty() && si.binary != title {
                        si.binary.clone()
                    } else {
                        format!("Stream #{}", si.index)
                    };
                    let sub_el = elide_text(text, &media_sub, mid_w, 10.5, scale, FontRole::UiRegular);
                    let (asc_sub, _, _) = text.line_metrics(10.5, scale, FontRole::UiRegular);
                    surf.draw_text(
                        text,
                        mid_x,
                        cr.y + s(32, scale) + asc_sub,
                        mid_x + mid_w,
                        &sub_el,
                        10.5,
                        scale,
                        FontRole::UiRegular,
                        pal.text_muted,
                    );

                    // Stream Mute + Volume Slider + %
                    let ctrl_y = cr.y + s(52, scale);
                    let ctrl_h = s(22, scale);
                    let mute_w = s(24, scale);
                    let pct_w = s(40, scale);
                    let mute_r = HitRect::new(mid_x, ctrl_y, mute_w, ctrl_h);
                    let sl_x = mid_x + mute_w + s(6, scale);
                    let sl_w = (mid_w - mute_w - s(6, scale) - pct_w - s(6, scale)).max(40);
                    let sl_r = HitRect::new(sl_x, ctrl_y, sl_w, ctrl_h);

                    let live_vol = match state.dragging_stream_vol {
                        Some((idx, v)) if idx == si.index => v,
                        _ => si.volume(),
                    };

                    let mute_hov = state.hover_hit == Some(MainHit::StreamMute(si.index));
                    fill_rounded_rect(
                        surf,
                        mute_r.x,
                        mute_r.y,
                        mute_r.w,
                        mute_r.h,
                        s(5, scale),
                        if si.mute {
                            pal.danger_bg
                        } else if mute_hov {
                            pal.pill_hover
                        } else {
                            pal.surface_alt
                        },
                    );
                    stroke_rounded_rect(
                        surf,
                        mute_r.x,
                        mute_r.y,
                        mute_r.w,
                        mute_r.h,
                        s(5, scale),
                        px1,
                        if si.mute { pal.danger_border } else { pal.border },
                    );
                    let gsz = s(15, scale) as u32;
                    let spk = icons.speaker_glyph(
                        gsz,
                        if si.mute { pal.danger } else { pal.text },
                        si.mute,
                    );
                    surf.blit_icon(
                        mute_r.x + (mute_r.w - gsz as i32) / 2,
                        mute_r.y + (mute_r.h - gsz as i32) / 2,
                        spk,
                    );
                    layout.hits.push((mute_r, MainHit::StreamMute(si.index)));

                    let sl_hov = state.hover_hit == Some(MainHit::StreamSlider(si.index))
                        || state.dragging_stream_vol.is_some_and(|(idx, _)| idx == si.index);
                    draw_modern_slider(
                        surf,
                        sl_r,
                        live_vol.clamp(0, 100),
                        pal,
                        scale,
                        true,
                        si.mute,
                        sl_hov,
                        true,
                    );
                    layout.stream_slider_rects.push((si.index, sl_r));
                    layout.hits.push((sl_r, MainHit::StreamSlider(si.index)));

                    let pct_txt = if si.mute {
                        "Muted".to_string()
                    } else {
                        format!("{live_vol}%")
                    };
                    let (asc_p, desc_p, _) = text.line_metrics(10.5, scale, FontRole::UiBold);
                    let ptw = text.measure_width(&pct_txt, 10.5, scale, FontRole::UiBold);
                    surf.draw_text(
                        text,
                        mid_x + mid_w - ptw,
                        ctrl_y + (ctrl_h + asc_p - desc_p) / 2,
                        mid_x + mid_w + s(2, scale),
                        &pct_txt,
                        10.5,
                        scale,
                        FontRole::UiBold,
                        if si.mute { pal.danger } else { pal.text },
                    );
                }

                // Remembered outputs of apps that play nothing right now
                for (i, (key, sink)) in idle.iter().enumerate() {
                    let cy = list_y + ((streams.len() + i) as i32) * stride - scroll;
                    if cy + card_h <= list_y || cy >= list_y + list_h {
                        continue;
                    }
                    if cy < list_y - s(2, scale) || cy + card_h > list_y + list_h + s(2, scale) {
                        let vis_y0 = cy.max(list_y);
                        let vis_y1 = (cy + card_h).min(list_y + list_h);
                        surf.fill_rect(body_x, vis_y0, content_w, vis_y1 - vis_y0, pal.card);
                        surf.stroke_rect(body_x, vis_y0, content_w, vis_y1 - vis_y0, px1, pal.border);
                        continue;
                    }
                    fill_rounded_rect(surf, body_x, cy, content_w, card_h, rx_card, pal.card);
                    stroke_rounded_rect(surf, body_x, cy, content_w, card_h, rx_card, px1, pal.border);
                    let tile_x = body_x + s(14, scale);
                    let tile_y = cy + (card_h - tile_sz) / 2;
                    fill_rounded_rect(surf, tile_x, tile_y, tile_sz, tile_sz, s(8, scale), pal.surface_alt);
                    stroke_rounded_rect(surf, tile_x, tile_y, tile_sz, tile_sz, s(8, scale), px1, pal.border);
                    let off = (tile_sz - icon_sz as i32) / 2;
                    let ic = icons.device("app", icon_sz, "");
                    surf.blit_icon(tile_x + off, tile_y + off, ic);

                    let right_x = body_x + content_w - s(14, scale) - right_w;
                    let (asc_lbl, _, _) = text.line_metrics(9.5, scale, FontRole::UiBold);
                    surf.draw_text(
                        text,
                        right_x,
                        cy + s(16, scale) + asc_lbl,
                        right_x + right_w,
                        "Output Device (remembered)",
                        9.5,
                        scale,
                        FontRole::UiBold,
                        pal.text_muted,
                    );
                    let connected = sn.sink_title(sink);
                    let combo_r = HitRect::new(right_x, cy + s(34, scale), right_w, s(28, scale));
                    draw_combobox(
                        surf,
                        text,
                        combo_r,
                        connected.as_deref().unwrap_or("Not connected"),
                        pal,
                        scale,
                        true,
                        state.hover_hit == Some(MainHit::IdleRouteCombo(i)),
                    );
                    layout.idle_combo_rects.push((i, combo_r));
                    layout.hits.push((combo_r, MainHit::IdleRouteCombo(i)));

                    let forget_r = HitRect::new(
                        right_x - s(12, scale) - s(72, scale),
                        combo_r.y,
                        s(72, scale),
                        combo_r.h,
                    );
                    draw_pill_button(
                        surf,
                        text,
                        forget_r,
                        "Forget",
                        pal,
                        scale,
                        PillStyle::Secondary,
                        true,
                        state.hover_hit == Some(MainHit::IdleRouteForget(i)),
                        state.pressed_hit == Some(MainHit::IdleRouteForget(i)),
                    );
                    layout.hits.push((forget_r, MainHit::IdleRouteForget(i)));

                    let mid_x = tile_x + tile_sz + s(12, scale);
                    let mid_w = (forget_r.x - s(12, scale) - mid_x).max(60);
                    let sub = if connected.is_some() {
                        "Not playing; used when it plays again"
                    } else {
                        "Plays on the default output until this device is back"
                    };
                    for (line, y, pt, role, col) in [
                        (key.as_str(), 22, 12.5, FontRole::UiBold, pal.text),
                        (sub, 44, 10.5, FontRole::UiRegular, pal.text_muted),
                    ] {
                        let el = elide_text(text, line, mid_w, pt, scale, role);
                        let (asc_l, _, _) = text.line_metrics(pt, scale, role);
                        surf.draw_text(text, mid_x, cy + s(y, scale) + asc_l, mid_x + mid_w, &el, pt, scale, role, col);
                    }
                }
            }

            if need_sb {
                let sb_x = body_x + body_w - sb_w;
                if let Some(sb) = draw_scrollbar(
                    surf,
                    sb_x,
                    list_y,
                    sb_w,
                    list_h,
                    scroll,
                    total_h,
                    list_h,
                    pal,
                    scale,
                    state.hover_hit == Some(MainHit::MixerScroll)
                        || state.pressed_hit == Some(MainHit::MixerScroll),
                ) {
                    layout.mixer_scroll_thumb = Some(sb);
                    layout.hits.push((
                        HitRect::new(sb.hit_x, sb.track_y, sb.hit_w, sb.track_h),
                        MainHit::MixerScroll,
                    ));
                }
            }
        }

        MainTab::Profiles => {
            let cards_count = snap.map(|sn| sn.card_order.len()).unwrap_or(0);
            let sub_h = s(24, scale);
            let sec_label = format!("Audio Hardware & Profiles ({cards_count})");
            let (asc_s, desc_s, _) = text.line_metrics(11.5, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                body_x,
                body_y + (sub_h + asc_s - desc_s) / 2,
                body_x + body_w / 2,
                &sec_label,
                11.5,
                scale,
                FontRole::UiBold,
                pal.text_muted,
            );
            let hint = "Click any profile pill to switch immediately";
            let hw = text.measure_width(hint, 10.5, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                body_x + body_w - hw,
                body_y + (sub_h + asc_s - desc_s) / 2,
                body_x + body_w,
                hint,
                10.5,
                scale,
                FontRole::UiRegular,
                pal.text_muted,
            );

            let list_y = body_y + sub_h + s(10, scale);
            let list_h = (body_bottom - list_y).max(s(60, scale));
            let list_r = HitRect::new(body_x, list_y, body_w, list_h);
            layout.profiles_list_rect = Some(list_r);

            if let Some(sn) = snap {
                let card_gap = s(12, scale);
                let pill_h = s(26, scale);
                let pill_gap_x = s(6, scale);
                let pill_gap_y = s(6, scale);
                let pad_x = s(14, scale);
                let hdr_h = s(48, scale);

                // Pre-calculate card heights for exact scrolling
                let calc_card_h = |card: &pa::Card, cw: i32, text: &mut TextEngine| -> i32 {
                    let inner_w = (cw - 2 * pad_x).max(80);
                    let mut rx = 0;
                    let mut rows = 1;
                    for p in &card.profiles {
                        let lbl = if p.name == card.active_profile {
                            format!("\u{2713} {}", p.description)
                        } else if !p.available {
                            format!("{} (unavail.)", p.description)
                        } else {
                            p.description.clone()
                        };
                        let pw = (text.measure_width(&lbl, 11.0, scale, FontRole::UiBold) + s(20, scale))
                            .min(inner_w);
                        if rx > 0 && rx + pw > inner_w {
                            rows += 1;
                            rx = 0;
                        }
                        rx += pw + pill_gap_x;
                    }
                    hdr_h + s(10, scale) + rows * pill_h + (rows - 1) * pill_gap_y + s(14, scale)
                };

                let mut heights_pass1 = Vec::with_capacity(sn.card_order.len());
                let mut total_h_p1 = 0;
                for cname in &sn.card_order {
                    if let Some(c) = sn.cards.get(cname) {
                        let ch = calc_card_h(c, body_w, text);
                        heights_pass1.push(ch);
                        total_h_p1 += ch + card_gap;
                    }
                }
                if total_h_p1 > 0 {
                    total_h_p1 -= card_gap;
                }
                let need_sb = total_h_p1 > list_h;
                let sb_w = if need_sb { s(12, scale) } else { 0 };
                let content_w = (body_w - sb_w - if need_sb { s(6, scale) } else { 0 }).max(100);

                let mut card_heights = Vec::with_capacity(sn.card_order.len());
                let mut total_h = 0;
                for cname in &sn.card_order {
                    if let Some(c) = sn.cards.get(cname) {
                        let ch = if need_sb {
                            calc_card_h(c, content_w, text)
                        } else {
                            heights_pass1[card_heights.len()]
                        };
                        card_heights.push(ch);
                        total_h += ch + card_gap;
                    }
                }
                if total_h > 0 {
                    total_h -= card_gap;
                }

                let max_scroll = (total_h - list_h).max(0);
                layout.profiles_scroll_max = max_scroll;
                let scroll = state.scroll_profiles.clamp(0, max_scroll);

                if sn.card_order.is_empty() {
                    let empty_h = s(100, scale).min(list_h);
                    let ey = list_y + (list_h - empty_h) / 2;
                    fill_rounded_rect(surf, body_x, ey, content_w, empty_h, s(8, scale), pal.card);
                    stroke_rounded_rect(surf, body_x, ey, content_w, empty_h, s(8, scale), px1, pal.border);
                    let msg = "No physical audio cards detected.";
                    let tw = text.measure_width(msg, 12.0, scale, FontRole::UiRegular);
                    surf.draw_text(
                        text,
                        body_x + (content_w - tw) / 2,
                        ey + (empty_h + asc - desc) / 2,
                        body_x + content_w - s(12, scale),
                        msg,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text_muted,
                    );
                } else {
                    let mut cy = list_y - scroll;
                    for (ci, cname) in sn.card_order.iter().enumerate() {
                        let Some(card) = sn.cards.get(cname) else {
                            continue;
                        };
                        let ch = card_heights.get(ci).copied().unwrap_or(s(100, scale));
                        let next_y = cy + ch + card_gap;
                        if cy + ch <= list_y || cy >= list_y + list_h {
                            cy = next_y;
                            continue;
                        }
                        if cy < list_y - s(2, scale) || cy + ch > list_y + list_h + s(2, scale) {
                            let vis_y0 = cy.max(list_y);
                            let vis_y1 = (cy + ch).min(list_y + list_h);
                            surf.fill_rect(body_x, vis_y0, content_w, vis_y1 - vis_y0, pal.card);
                            surf.stroke_rect(body_x, vis_y0, content_w, vis_y1 - vis_y0, px1, pal.border);
                            cy = next_y;
                            continue;
                        }

                        fill_rounded_rect(surf, body_x, cy, content_w, ch, s(8, scale), pal.card);
                        stroke_rounded_rect(surf, body_x, cy, content_w, ch, s(8, scale), px1, pal.border);

                        // Card header
                        let is_hdmi = card.ports.values().any(|p| {
                            let t = p.port_type.to_ascii_lowercase();
                            t == "hdmi" || t == "displayport"
                        });
                        let icon_name = if is_hdmi { "hdmi" } else { "speakers" };
                        let tile_sz = s(32, scale);
                        let tile_x = body_x + pad_x;
                        let tile_y = cy + s(10, scale);
                        fill_rounded_rect(surf, tile_x, tile_y, tile_sz, tile_sz, s(6, scale), pal.surface_alt);
                        let isz = s(20, scale) as u32;
                        let ic = icons.device(icon_name, isz, "");
                        surf.blit_icon(
                            tile_x + (tile_sz - isz as i32) / 2,
                            tile_y + (tile_sz - isz as i32) / 2,
                            ic,
                        );

                        let dm_btn_w = if devmgr_available && card.sysfs_path.is_some() {
                            s(112, scale)
                        } else {
                            0
                        };
                        let tx = tile_x + tile_sz + s(10, scale);
                        let tw_max = (content_w - (tx - body_x) - pad_x - dm_btn_w - s(8, scale)).max(60);
                        let (asc_t, _, _) = text.line_metrics(12.0, scale, FontRole::UiBold);
                        let desc_el = elide_text(text, &card.description, tw_max, 12.0, scale, FontRole::UiBold);
                        surf.draw_text(
                            text,
                            tx,
                            cy + s(10, scale) + asc_t,
                            tx + tw_max,
                            &desc_el,
                            12.0,
                            scale,
                            FontRole::UiBold,
                            pal.text,
                        );

                        let mut meta_parts = Vec::new();
                        if let Some(ref v) = card.vendor_name {
                            if !v.is_empty() {
                                meta_parts.push(v.as_str());
                            }
                        }
                        if let Some(ref a) = card.alsa_card_name {
                            if !a.is_empty() && a != &card.description {
                                meta_parts.push(a.as_str());
                            }
                        }
                        let meta_line = if meta_parts.is_empty() {
                            card.name.clone()
                        } else {
                            meta_parts.join(" \u{00b7} ")
                        };
                        let meta_el = elide_text(text, &meta_line, tw_max, 10.0, scale, FontRole::UiRegular);
                        let (asc_m, _, _) = text.line_metrics(10.0, scale, FontRole::UiRegular);
                        surf.draw_text(
                            text,
                            tx,
                            cy + s(28, scale) + asc_m,
                            tx + tw_max,
                            &meta_el,
                            10.0,
                            scale,
                            FontRole::UiRegular,
                            pal.text_muted,
                        );

                        if dm_btn_w > 0 {
                            let dm_r = HitRect::new(
                                body_x + content_w - pad_x - dm_btn_w,
                                cy + s(12, scale),
                                dm_btn_w,
                                s(26, scale),
                            );
                            draw_pill_button(
                                surf,
                                text,
                                dm_r,
                                "Device Manager",
                                pal,
                                scale,
                                PillStyle::Ghost,
                                true,
                                state.hover_hit == Some(MainHit::CardDevMgr(ci)),
                                state.pressed_hit == Some(MainHit::CardDevMgr(ci)),
                            );
                            layout.hits.push((dm_r, MainHit::CardDevMgr(ci)));
                        }

                        // Divider
                        surf.fill_rect(body_x + pad_x, cy + hdr_h, content_w - 2 * pad_x, px1, pal.line);

                        // Wrapped clickable profile pills
                        let inner_w = (content_w - 2 * pad_x).max(80);
                        let mut px_cur = body_x + pad_x;
                        let mut py_cur = cy + hdr_h + s(10, scale);
                        for (pi, prof) in card.profiles.iter().enumerate() {
                            let is_active = prof.name == card.active_profile;
                            let lbl = if is_active {
                                format!("\u{2713} {}", prof.description)
                            } else if !prof.available {
                                format!("{} (unavail.)", prof.description)
                            } else {
                                prof.description.clone()
                            };
                            let pw = (text.measure_width(&lbl, 11.0, scale, FontRole::UiBold) + s(20, scale))
                                .min(inner_w);
                            if px_cur > body_x + pad_x && px_cur + pw > body_x + pad_x + inner_w {
                                px_cur = body_x + pad_x;
                                py_cur += pill_h + pill_gap_y;
                            }
                            let pr = HitRect::new(px_cur, py_cur, pw, pill_h);
                            let style = if is_active {
                                if prof.name == "off" {
                                    PillStyle::Danger
                                } else {
                                    PillStyle::Emerald
                                }
                            } else {
                                PillStyle::Secondary
                            };
                            draw_pill_button(
                                surf,
                                text,
                                pr,
                                &lbl,
                                pal,
                                scale,
                                style,
                                prof.available,
                                state.hover_hit == Some(MainHit::CardProfilePill(ci, pi)),
                                state.pressed_hit == Some(MainHit::CardProfilePill(ci, pi)),
                            );
                            if prof.available && !is_active {
                                layout.hits.push((pr, MainHit::CardProfilePill(ci, pi)));
                            }
                            px_cur += pw + pill_gap_x;
                        }

                        cy = next_y;
                    }
                }

                if need_sb {
                    let sb_x = body_x + body_w - sb_w;
                    if let Some(sb) = draw_scrollbar(
                        surf,
                        sb_x,
                        list_y,
                        sb_w,
                        list_h,
                        scroll,
                        total_h,
                        list_h,
                        pal,
                        scale,
                        state.hover_hit == Some(MainHit::ProfilesScroll)
                            || state.pressed_hit == Some(MainHit::ProfilesScroll),
                    ) {
                        layout.profiles_scroll_thumb = Some(sb);
                        layout.hits.push((
                            HitRect::new(sb.hit_x, sb.track_y, sb.hit_w, sb.track_h),
                            MainHit::ProfilesScroll,
                        ));
                    }
                }
            }
        }

        MainTab::Sounds => {
            // Card 1: Event Sound Scheme controls
            let top_card_h = s(86, scale);
            let top_r = HitRect::new(body_x, body_y, body_w, top_card_h);
            fill_rounded_rect(surf, top_r.x, top_r.y, top_r.w, top_r.h, s(8, scale), pal.card);
            stroke_rounded_rect(surf, top_r.x, top_r.y, top_r.w, top_r.h, s(8, scale), px1, pal.border);

            let pad_c = s(14, scale);
            let cb_r = draw_checkbox(
                surf,
                text,
                top_r.x + pad_c,
                top_r.y + s(14, scale),
                "Enable desktop event sounds",
                settings.enable_event_sounds,
                true,
                state.hover_hit == Some(MainHit::EnableEventSounds),
                pal,
                scale,
            );
            layout.hits.push((cb_r, MainHit::EnableEventSounds));

            // Right-aligned Sound Scheme selector
            let schemes = sounds::available_schemes();
            let cur_scheme_title = schemes
                .iter()
                .find(|(id, _)| id == &scheme_model.scheme)
                .map(|(_, t)| t.as_str())
                .unwrap_or(&scheme_model.scheme);
            let combo_w = s(220, scale).min(body_w / 2);
            let combo_h = s(28, scale);
            let combo_r = HitRect::new(
                top_r.x + top_r.w - pad_c - combo_w,
                top_r.y + s(11, scale),
                combo_w,
                combo_h,
            );
            let slbl = "Sound Scheme:";
            let slbl_w = text.measure_width(slbl, 11.0, scale, FontRole::UiRegular);
            let (asc_sl, desc_sl, _) = text.line_metrics(11.0, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                combo_r.x - s(8, scale) - slbl_w,
                combo_r.y + (combo_h + asc_sl - desc_sl) / 2,
                combo_r.x - s(4, scale),
                slbl,
                11.0,
                scale,
                FontRole::UiRegular,
                pal.text_muted,
            );
            draw_combobox(
                surf,
                text,
                combo_r,
                cur_scheme_title,
                pal,
                scale,
                true,
                state.hover_hit == Some(MainHit::SchemeCombo),
            );
            layout.scheme_combo_rect = Some(combo_r);
            layout.hits.push((combo_r, MainHit::SchemeCombo));

            let note_txt = if !scheme_model.enabled {
                "Event sounds are turned off."
            } else if scheme_model.scheme == "none" {
                "All desktop event sounds are muted (No Sounds)."
            } else if scheme_model.scheme == "custom" {
                "Custom event sound overrides active."
            } else {
                "Select any program event below to preview or customize its sound."
            };
            surf.draw_text(
                text,
                top_r.x + pad_c,
                top_r.y + s(54, scale) + asc,
                top_r.x + top_r.w - s(160, scale),
                note_txt,
                10.5,
                scale,
                FontRole::UiRegular,
                pal.text_muted,
            );

            // Subtle Communications link button on bottom-right of top card
            let comm_w = s(134, scale);
            let comm_r = HitRect::new(
                top_r.x + top_r.w - pad_c - comm_w,
                top_r.y + s(50, scale),
                comm_w,
                s(24, scale),
            );
            draw_pill_button(
                surf,
                text,
                comm_r,
                "Call Ducking...",
                pal,
                scale,
                PillStyle::Ghost,
                true,
                state.hover_hit == Some(MainHit::OpenCommunications),
                state.pressed_hit == Some(MainHit::OpenCommunications),
            );
            layout.hits.push((comm_r, MainHit::OpenCommunications));

            // Card 2: Program Events list + Action bar
            let ev_card_y = top_r.y + top_r.h + s(12, scale);
            let ev_card_h = (body_bottom - ev_card_y).max(s(140, scale));
            let ev_card_r = HitRect::new(body_x, ev_card_y, body_w, ev_card_h);
            fill_rounded_rect(surf, ev_card_r.x, ev_card_r.y, ev_card_r.w, ev_card_r.h, s(8, scale), pal.card);
            stroke_rounded_rect(surf, ev_card_r.x, ev_card_r.y, ev_card_r.w, ev_card_r.h, s(8, scale), px1, pal.border);

            let (asc_hdr, _, _) = text.line_metrics(11.5, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                ev_card_r.x + pad_c,
                ev_card_r.y + s(11, scale) + asc_hdr,
                ev_card_r.x + ev_card_r.w - pad_c,
                "Program Events",
                11.5,
                scale,
                FontRole::UiBold,
                pal.text_muted,
            );

            let bar_h = s(44, scale);
            let list_x = ev_card_r.x + pad_c;
            let list_y = ev_card_r.y + s(34, scale);
            let list_w = ev_card_r.w - 2 * pad_c;
            let list_h = (ev_card_r.h - s(34, scale) - bar_h - s(6, scale)).max(s(60, scale));
            let ev_list_r = HitRect::new(list_x, list_y, list_w, list_h);
            layout.events_list_rect = Some(ev_list_r);

            fill_rounded_rect(surf, ev_list_r.x, ev_list_r.y, ev_list_r.w, ev_list_r.h, s(6, scale), pal.surface_alt);
            stroke_rounded_rect(surf, ev_list_r.x, ev_list_r.y, ev_list_r.w, ev_list_r.h, s(6, scale), px1, pal.border);

            let inner_x = ev_list_r.x + px1;
            let inner_y = ev_list_r.y + px1;
            let inner_w = (ev_list_r.w - 2 * px1).max(1);
            let inner_h = (ev_list_r.h - 2 * px1).max(1);
            let row_h = s(26, scale);
            let total_h = (scheme_model.events.len() as i32) * row_h;
            let need_sb = total_h > inner_h;
            let sb_w = if need_sb { s(12, scale) } else { 0 };
            let content_w = (inner_w - sb_w).max(1);
            let max_scroll = (total_h - inner_h).max(0);
            layout.events_scroll_max = max_scroll;
            let scroll = state.scroll_events.clamp(0, max_scroll);

            for (i, ev) in scheme_model.events.iter().enumerate() {
                let ry = inner_y + (i as i32) * row_h - scroll;
                if ry + row_h <= inner_y || ry >= inner_y + inner_h {
                    continue;
                }
                let vis_y0 = ry.max(inner_y);
                let vis_y1 = (ry + row_h).min(inner_y + inner_h);
                let rr = HitRect::new(inner_x, vis_y0, content_w, vis_y1 - vis_y0);
                layout.hits.push((rr, MainHit::EventRow(i)));
                if state.selected_event == Some(i) {
                    surf.fill_rect(rr.x, rr.y, rr.w, rr.h, pal.accent_soft);
                } else if state.hover_hit == Some(MainHit::EventRow(i)) {
                    surf.fill_rect(rr.x, rr.y, rr.w, rr.h, pal.card_hover);
                }
                let ty = ry + (row_h + asc - desc) / 2;
                if ty >= inner_y + s(6, scale) && ty <= inner_y + inner_h - s(2, scale) {
                    let fname = match &ev.path {
                        Some(p) => std::path::Path::new(p)
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| p.clone()),
                        None => "(None)".to_string(),
                    };
                    let fn_w = text.measure_width(&fname, 10.5, scale, FontRole::UiRegular).min(content_w / 2);
                    let el_lbl = elide_text(
                        text,
                        &ev.label,
                        (content_w - fn_w - s(28, scale)).max(40),
                        11.5,
                        scale,
                        FontRole::UiRegular,
                    );
                    surf.draw_text(
                        text,
                        inner_x + s(10, scale),
                        ty,
                        inner_x + content_w - fn_w - s(14, scale),
                        &el_lbl,
                        11.5,
                        scale,
                        FontRole::UiRegular,
                        pal.text,
                    );
                    let el_fn = elide_text(text, &fname, fn_w + s(4, scale), 10.5, scale, FontRole::UiRegular);
                    let actual_fnw = text.measure_width(&el_fn, 10.5, scale, FontRole::UiRegular);
                    surf.draw_text(
                        text,
                        inner_x + content_w - s(10, scale) - actual_fnw,
                        ty,
                        inner_x + content_w - s(6, scale),
                        &el_fn,
                        10.5,
                        scale,
                        FontRole::UiRegular,
                        if ev.path.is_some() { pal.text_muted } else { pal.text_disabled },
                    );
                }
            }
            if need_sb {
                let sb_x = inner_x + content_w;
                if let Some(sb) = draw_scrollbar(
                    surf,
                    sb_x,
                    inner_y,
                    sb_w,
                    inner_h,
                    scroll,
                    total_h,
                    inner_h,
                    pal,
                    scale,
                    state.hover_hit == Some(MainHit::EventScroll)
                        || state.pressed_hit == Some(MainHit::EventScroll),
                ) {
                    layout.events_scroll_thumb = Some(sb);
                    layout.hits.push((
                        HitRect::new(sb.hit_x, sb.track_y, sb.hit_w, sb.track_h),
                        MainHit::EventScroll,
                    ));
                }
            }

            // Bottom action strip inside Program Events card
            let sel_ev = state.selected_event.and_then(|idx| scheme_model.events.get(idx));
            let has_path = sel_ev.and_then(|e| e.path.as_ref()).is_some();
            let has_ev = sel_ev.is_some();
            let act_y = ev_card_r.y + ev_card_r.h - s(36, scale);
            let act_h = s(26, scale);
            let b_w = s(84, scale);
            let browse_r = HitRect::new(ev_card_r.x + ev_card_r.w - pad_c - b_w, act_y, b_w, act_h);
            let none_r = HitRect::new(browse_r.x - s(8, scale) - b_w, act_y, b_w, act_h);
            let test_r = HitRect::new(none_r.x - s(8, scale) - b_w, act_y, b_w, act_h);

            let file_txt = match sel_ev {
                None => "Select an event above".to_string(),
                Some(ev) => match &ev.path {
                    Some(p) => std::path::Path::new(p)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| p.clone()),
                    None => "(None)".to_string(),
                },
            };
            let field_r = HitRect::new(list_x, act_y, (test_r.x - s(10, scale) - list_x).max(60), act_h);
            draw_line_edit(surf, text, field_r, &file_txt, pal, scale, true, has_ev, false, false);

            draw_pill_button(
                surf,
                text,
                test_r,
                "Test",
                pal,
                scale,
                PillStyle::Primary,
                has_path,
                state.hover_hit == Some(MainHit::TestEvent),
                state.pressed_hit == Some(MainHit::TestEvent),
            );
            draw_pill_button(
                surf,
                text,
                none_r,
                "(None)",
                pal,
                scale,
                PillStyle::Secondary,
                has_ev && has_path,
                state.hover_hit == Some(MainHit::NoneEvent),
                state.pressed_hit == Some(MainHit::NoneEvent),
            );
            draw_pill_button(
                surf,
                text,
                browse_r,
                "Browse...",
                pal,
                scale,
                PillStyle::Secondary,
                has_ev,
                state.hover_hit == Some(MainHit::BrowseEvent),
                state.pressed_hit == Some(MainHit::BrowseEvent),
            );
            layout.hits.push((test_r, MainHit::TestEvent));
            layout.hits.push((none_r, MainHit::NoneEvent));
            layout.hits.push((browse_r, MainHit::BrowseEvent));
        }

        MainTab::Communications => {
            let card_h = s(310, scale).min(body_h);
            let cr = HitRect::new(body_x, body_y, body_w, card_h);
            fill_rounded_rect(surf, cr.x, cr.y, cr.w, cr.h, s(8, scale), pal.card);
            stroke_rounded_rect(surf, cr.x, cr.y, cr.w, cr.h, s(8, scale), px1, pal.border);

            let pad_c = s(18, scale);
            let ix = cr.x + pad_c;
            let mut cy = cr.y + pad_c;
            let iw = cr.w - 2 * pad_c;

            let isz = s(32, scale) as u32;
            let phone_ic = icons.device("phone", isz, "");
            surf.blit_icon(ix, cy, phone_ic);
            let tx = ix + isz as i32 + s(12, scale);
            let back_w = s(122, scale);
            let back_r = HitRect::new(cr.x + cr.w - pad_c - back_w, cy, back_w, s(26, scale));
            draw_pill_button(
                surf,
                text,
                back_r,
                "\u{2190} Back to Sounds",
                pal,
                scale,
                PillStyle::Secondary,
                true,
                state.hover_hit == Some(MainHit::BackToSounds),
                state.pressed_hit == Some(MainHit::BackToSounds),
            );
            layout.hits.push((back_r, MainHit::BackToSounds));

            let tw = (back_r.x - s(12, scale) - tx).max(60);
            let after_intro = draw_wrapped(
                surf,
                text,
                tx,
                cy,
                tw,
                "Communications & Call Ducking: control how other audio behaves while you make or take voice calls.",
                11.5,
                scale,
                pal.text,
            );
            cy = after_intro.max(cy + isz as i32) + s(14, scale);

            let opts = [
                "Mute all other sounds",
                "Reduce the volume of other sounds by 80%",
                "Reduce the volume of other sounds by 50%",
                "Do nothing",
            ];
            for (i, lbl) in opts.iter().enumerate() {
                let rr = draw_radio(surf, text, ix, cy, lbl, i == 3, i == 3, pal, scale);
                layout.hits.push((rr, MainHit::CommRadio(i)));
                cy += rr.h + s(6, scale);
            }
            cy += s(10, scale);
            draw_wrapped(
                surf,
                text,
                ix,
                cy,
                iw,
                "Only \u{201c}Do nothing\u{201d} is active on this sound server: PipeWire has no automatic role-ducking module enabled and exposes one default device per direction.",
                11.0,
                scale,
                pal.text_muted,
            );
        }
    }

    // -----------------------------------------------------------------------
    // 3. Clean Bottom Status Bar + Refresh + Close
    // -----------------------------------------------------------------------
    let fy = h - footer_h;
    surf.fill_rect(0, fy, w, footer_h, pal.header);
    surf.fill_rect(0, fy, w, px1, pal.border);

    let fbtn_h = s(28, scale);
    let fbtn_y = fy + (footer_h - fbtn_h) / 2;
    let close_w = s(76, scale);
    let ref_w = s(82, scale);
    let close_r = HitRect::new(w - s(16, scale) - close_w, fbtn_y, close_w, fbtn_h);
    let ref_r = HitRect::new(close_r.x - s(8, scale) - ref_w, fbtn_y, ref_w, fbtn_h);

    draw_pill_button(
        surf,
        text,
        ref_r,
        "Refresh",
        pal,
        scale,
        PillStyle::Secondary,
        true,
        state.hover_hit == Some(MainHit::RefreshBtn),
        state.pressed_hit == Some(MainHit::RefreshBtn),
    );
    draw_pill_button(
        surf,
        text,
        close_r,
        "Close",
        pal,
        scale,
        PillStyle::Primary,
        true,
        state.hover_hit == Some(MainHit::CloseBtn),
        state.pressed_hit == Some(MainHit::CloseBtn),
    );
    layout.hits.push((ref_r, MainHit::RefreshBtn));
    layout.hits.push((close_r, MainHit::CloseBtn));

    // Left status dot + live summary or message
    let dot_r = s(4, scale).max(3) as f32;
    let dot_cx = s(20, scale) as f32;
    let dot_cy = fy as f32 + footer_h as f32 * 0.5;
    let dot_col = if state.error.is_some() {
        pal.danger
    } else if snap.is_some() {
        pal.emerald
    } else {
        pal.amber
    };
    fill_circle_aa(surf, dot_cx, dot_cy, dot_r, dot_col);

    let status_txt = if !state.message.is_empty() {
        state.message.clone()
    } else if let Some(ref err) = state.error {
        err.clone()
    } else if let Some(sn) = snap {
        let srv = if sn.server.is_empty() {
            "Audio Server"
        } else if sn.server.contains("PipeWire") {
            "PipeWire"
        } else {
            sn.server.as_str()
        };
        let outs = sn.playback.iter().filter(|d| !d.disabled).count();
        let ins = sn.recording.iter().filter(|d| !d.disabled).count();
        let apps = sn.sink_inputs.len();
        format!(
            "{srv} \u{00b7} {outs} output{} \u{00b7} {ins} input{} \u{00b7} {apps} stream{}",
            if outs == 1 { "" } else { "s" },
            if ins == 1 { "" } else { "s" },
            if apps == 1 { "" } else { "s" },
        )
    } else {
        "Connecting to audio server...".to_string()
    };
    let st_x = s(32, scale);
    let st_max_w = (ref_r.x - s(12, scale) - st_x).max(60);
    let st_el = elide_text(text, &status_txt, st_max_w, 10.5, scale, FontRole::UiRegular);
    let (asc_st, desc_st, _) = text.line_metrics(10.5, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        st_x,
        fy + (footer_h + asc_st - desc_st) / 2,
        ref_r.x - s(10, scale),
        &st_el,
        10.5,
        scale,
        FontRole::UiRegular,
        if !state.message.is_empty() || state.error.is_some() {
            pal.amber
        } else {
            pal.text_muted
        },
    );

    // -----------------------------------------------------------------------
    // 4. Optional F1 Help / About Modal
    // -----------------------------------------------------------------------
    if state.show_about {
        surf.dim_all(120);
        let mw = s(380, scale).min(w - s(28, scale));
        let mh = s(292, scale).min(h - s(28, scale));
        let mx = (w - mw) / 2;
        let my = (h - mh) / 2;
        fill_rounded_rect(surf, mx, my, mw, mh, s(10, scale), pal.card);
        stroke_rounded_rect(surf, mx, my, mw, mh, s(10, scale), px1, pal.border_strong);

        let alogo = s(36, scale);
        surf.draw_nfua_logo_3x3(mx + s(18, scale), my + s(18, scale), alogo);
        surf.draw_text(
            text,
            mx + s(66, scale),
            my + s(20, scale) + asc_h,
            mx + mw - s(16, scale),
            "Audio Center — NFUA OS",
            13.5,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        surf.draw_text(
            text,
            mx + s(66, scale),
            my + s(40, scale) + asc,
            mx + mw - s(16, scale),
            "Native PipeWire / PulseAudio Audio Center",
            11.0,
            scale,
            FontRole::UiRegular,
            pal.text_muted,
        );
        let mut cy = my + s(68, scale);
        surf.fill_rect(mx + s(18, scale), cy, mw - s(36, scale), px1, pal.line);
        cy += s(12, scale);
        let shortcuts = [
            ("1 \u{2013} 5 / Ctrl+Tab", "Switch Audio Center tabs"),
            ("Up / Down", "Select device or sound event"),
            ("Enter / Double-Click", "Open Device Properties"),
            ("Right-Click", "Test, Disable/Enable, Default, Theme"),
            ("F5", "Refresh devices & streams"),
            ("F1 / Esc", "Toggle Help / Close window"),
        ];
        for (k, dsc) in shortcuts {
            surf.draw_text(
                text,
                mx + s(18, scale),
                cy + asc,
                mx + s(164, scale),
                k,
                11.0,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            surf.draw_text(
                text,
                mx + s(170, scale),
                cy + asc,
                mx + mw - s(16, scale),
                dsc,
                11.0,
                scale,
                FontRole::UiRegular,
                pal.text_muted,
            );
            cy += s(22, scale);
        }
        let aok_w = s(84, scale);
        let aok_h = s(28, scale);
        let aok = HitRect::new(mx + mw - s(18, scale) - aok_w, my + mh - s(16, scale) - aok_h, aok_w, aok_h);
        draw_pill_button(
            surf,
            text,
            aok,
            "OK",
            pal,
            scale,
            PillStyle::Primary,
            true,
            state.hover_hit == Some(MainHit::AboutOk),
            state.pressed_hit == Some(MainHit::AboutOk),
        );
        layout.hits.clear();
        layout.hits.push((aok, MainHit::AboutOk));
    }

    layout
}

// ---------------------------------------------------------------------------
// Modernized Properties Sub-Dialog Renderer
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn render_props_dialog(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut SoundIconCache,
    ps: &PropsState,
    dev: Option<&pa::Device>,
    snap: Option<&Snapshot>,
    devmgr_available: bool,
    pal: &Palette,
    scale: f32,
) -> PropsLayout {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let px1 = s(1, scale).max(1);
    let mut layout = PropsLayout::default();

    surf.clear(pal.canvas);

    // Top Header with segmented pill tabs
    let header_h = s(52, scale);
    surf.fill_rect(0, 0, w, header_h, pal.header);
    surf.fill_rect(0, header_h - px1, w, px1, pal.border);

    let vis_tabs = ps.visible_tabs(dev);
    let tabs_spec: Vec<(PropsTab, &str, i32)> = vis_tabs.iter().map(|&t| (t, t.title(), 88)).collect();
    let active_tab = if vis_tabs.contains(&ps.tab) {
        ps.tab
    } else {
        PropsTab::General
    };
    let hov_tab = match ps.hover_hit {
        Some(PropsHit::Tab(t)) => Some(t),
        _ => None,
    };
    let tray_h = s(34, scale);
    let tray_y = (header_h - tray_h) / 2;
    let (_, tab_rects) = draw_segmented_pills(
        surf,
        text,
        &tabs_spec,
        active_tab,
        hov_tab,
        s(16, scale),
        tray_y,
        tray_h,
        pal,
        scale,
    );
    for (r, tid) in tab_rects {
        layout.hits.push((r, PropsHit::Tab(tid)));
    }

    // Bottom footer bar
    let footer_h = s(48, scale);
    let fy = h - footer_h;
    surf.fill_rect(0, fy, w, footer_h, pal.header);
    surf.fill_rect(0, fy, w, px1, pal.border);

    let btn_h = s(28, scale);
    let btn_w = s(80, scale);
    let btn_gap = s(8, scale);
    let btn_y = fy + (footer_h - btn_h) / 2;
    let apply_r = HitRect::new(w - s(16, scale) - btn_w, btn_y, btn_w, btn_h);
    let cancel_r = HitRect::new(apply_r.x - btn_gap - btn_w, btn_y, btn_w, btn_h);
    let ok_r = HitRect::new(cancel_r.x - btn_gap - btn_w, btn_y, btn_w, btn_h);

    let ix = s(16, scale);
    let iy = header_h + s(16, scale);
    let iw = (w - s(32, scale)).max(120);
    let (asc, desc, lh_raw) = text.line_metrics(11.5, scale, FontRole::UiRegular);
    let lh = lh_raw.max(s(16, scale));
    let enabled = !ps.gone;
    let card = dev
        .and_then(|d| d.card_name.as_ref())
        .and_then(|cn| snap.and_then(|sn| sn.cards.get(cn)));

    match active_tab {
        PropsTab::General => {
            let mut cy = iy;
            // Device identity card
            let id_h = s(58, scale);
            fill_rounded_rect(surf, ix, cy, iw, id_h, s(8, scale), pal.card);
            stroke_rounded_rect(surf, ix, cy, iw, id_h, s(8, scale), px1, pal.border);
            let isz = s(32, scale) as u32;
            let icon_name = dev.map(pa::Device::icon).unwrap_or("speakers");
            let status = dev.map(pa::Device::status).unwrap_or("");
            let ic = icons.device(icon_name, isz, status);
            surf.blit_icon(ix + s(14, scale), cy + (id_h - isz as i32) / 2, ic);
            let name_r = HitRect::new(
                ix + s(58, scale),
                cy + (id_h - s(28, scale)) / 2,
                iw - s(72, scale),
                s(28, scale),
            );
            draw_line_edit(surf, text, name_r, &ps.title, pal, scale, true, enabled, false, false);
            cy += id_h + s(12, scale);

            // Controller Information card
            let ctrl_name = dev
                .and_then(|d| snap.map(|sn| d.controller(&sn.cards)))
                .unwrap_or_default();
            let mut vendor_lines = Vec::new();
            if let Some(c) = card {
                if let Some(ref v) = c.vendor_name {
                    if !v.is_empty() {
                        vendor_lines.push(v.clone());
                    }
                }
                if let Some(ref a) = c.alsa_card_name {
                    if !a.is_empty() {
                        vendor_lines.push(format!("ALSA: {a}"));
                    }
                }
            }
            let c1_h = s(76, scale) + if vendor_lines.len() >= 2 { s(14, scale) } else { 0 };
            fill_rounded_rect(surf, ix, cy, iw, c1_h, s(8, scale), pal.card);
            stroke_rounded_rect(surf, ix, cy, iw, c1_h, s(8, scale), px1, pal.border);
            let gx = ix + s(14, scale);
            let mut gy = cy + s(10, scale);
            let (asc_b, _, _) = text.line_metrics(10.5, scale, FontRole::UiBold);
            surf.draw_text(text, gx, gy + asc_b, ix + iw - s(14, scale), "Controller Information", 10.5, scale, FontRole::UiBold, pal.text_muted);
            gy += s(20, scale);

            let dm_btn = HitRect::new(ix + iw - s(14, scale) - s(86, scale), gy, s(86, scale), s(26, scale));
            let dm_en = enabled && card.and_then(|c| c.sysfs_path.as_ref()).is_some() && devmgr_available;
            draw_pill_button(
                surf,
                text,
                dm_btn,
                "Properties",
                pal,
                scale,
                PillStyle::Secondary,
                dm_en,
                state_eq(ps.hover_hit, PropsHit::DevMgrProps),
                state_eq(ps.pressed_hit, PropsHit::DevMgrProps),
            );
            layout.hits.push((dm_btn, PropsHit::DevMgrProps));
            let tw_max = (dm_btn.x - s(10, scale) - gx).max(40);
            let el_ctrl = elide_text(text, &ctrl_name, tw_max, 11.5, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                gx,
                gy + asc,
                gx + tw_max,
                &el_ctrl,
                11.5,
                scale,
                FontRole::UiRegular,
                if enabled { pal.text } else { pal.text_disabled },
            );
            let mut vy = gy + lh + s(2, scale);
            for vl in &vendor_lines {
                let el = elide_text(text, vl, tw_max, 10.5, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    gx,
                    vy + asc,
                    gx + tw_max,
                    &el,
                    10.5,
                    scale,
                    FontRole::UiRegular,
                    if enabled { pal.text_muted } else { pal.text_disabled },
                );
                vy += lh;
            }
            cy += c1_h + s(12, scale);

            // Jack Information card
            let c2_h = s(96, scale);
            fill_rounded_rect(surf, ix, cy, iw, c2_h, s(8, scale), pal.card);
            stroke_rounded_rect(surf, ix, cy, iw, c2_h, s(8, scale), px1, pal.border);
            surf.draw_text(text, gx, cy + s(10, scale) + asc_b, ix + iw - s(14, scale), "Jack Information", 10.5, scale, FontRole::UiBold, pal.text_muted);
            let j_r = HitRect::new(gx, cy + s(28, scale), iw - s(28, scale), s(56, scale));
            fill_rounded_rect(surf, j_r.x, j_r.y, j_r.w, j_r.h, s(6, scale), pal.surface_alt);
            stroke_rounded_rect(surf, j_r.x, j_r.y, j_r.w, j_r.h, s(6, scale), px1, pal.border);
            let mut jy = j_r.y + s(6, scale);
            let ports = dev.map(|d| d.ports.as_slice()).unwrap_or(&[]);
            if ports.is_empty() {
                surf.draw_text(
                    text,
                    j_r.x + s(8, scale),
                    jy + asc,
                    j_r.x + j_r.w - s(8, scale),
                    "No jack information",
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    if enabled { pal.text_muted } else { pal.text_disabled },
                );
            } else {
                for p in ports.iter().take(3) {
                    let mut line = format!("{} ({})", p.description, pa::avail_label(&p.availability));
                    if let Some(ref prod) = p.product_name {
                        if !prod.is_empty() {
                            line.push_str(": ");
                            line.push_str(prod);
                        }
                    }
                    let el = elide_text(text, &line, j_r.w - s(16, scale), 11.0, scale, FontRole::UiRegular);
                    surf.draw_text(
                        text,
                        j_r.x + s(8, scale),
                        jy + asc,
                        j_r.x + j_r.w - s(6, scale),
                        &el,
                        11.0,
                        scale,
                        FontRole::UiRegular,
                        if enabled { pal.text } else { pal.text_disabled },
                    );
                    jy += lh;
                }
            }
            cy += c2_h + s(12, scale);

            // Connector / Profile / Device usage dropdowns
            let lbl_w = s(92, scale);
            let combo_x = ix + lbl_w;
            let combo_w = (iw - lbl_w).max(80);
            let combo_h = s(28, scale);
            let row_gap = s(8, scale);

            let show_port = dev.is_some_and(|d| d.ports.len() > 1 && !d.disabled);
            if show_port {
                let d = dev.unwrap();
                surf.draw_text(
                    text,
                    ix,
                    cy + (combo_h + asc - desc) / 2,
                    combo_x - s(6, scale),
                    "Connector:",
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    if enabled { pal.text_muted } else { pal.text_disabled },
                );
                let plabel = d
                    .ports
                    .iter()
                    .find(|p| p.name == ps.selected_port)
                    .map(|p| {
                        if p.availability == "not available" {
                            format!("{} (unplugged)", p.description)
                        } else {
                            p.description.clone()
                        }
                    })
                    .unwrap_or_else(|| ps.selected_port.clone());
                let cr = HitRect::new(combo_x, cy, combo_w, combo_h);
                draw_combobox(
                    surf,
                    text,
                    cr,
                    &plabel,
                    pal,
                    scale,
                    enabled,
                    state_eq(ps.hover_hit, PropsHit::PortCombo),
                );
                layout.port_combo_rect = Some(cr);
                layout.hits.push((cr, PropsHit::PortCombo));
                cy += combo_h + row_gap;
            }

            if let Some(c) = card {
                surf.draw_text(
                    text,
                    ix,
                    cy + (combo_h + asc - desc) / 2,
                    combo_x - s(6, scale),
                    "Profile:",
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    if enabled { pal.text_muted } else { pal.text_disabled },
                );
                let prof_lbl = c
                    .profile(&ps.selected_profile)
                    .map(|p| p.description.as_str())
                    .unwrap_or(&ps.selected_profile);
                let pr = HitRect::new(combo_x, cy, combo_w, combo_h);
                draw_combobox(
                    surf,
                    text,
                    pr,
                    prof_lbl,
                    pal,
                    scale,
                    enabled,
                    state_eq(ps.hover_hit, PropsHit::ProfileCombo),
                );
                layout.profile_combo_rect = Some(pr);
                layout.hits.push((pr, PropsHit::ProfileCombo));
                cy += combo_h + row_gap;

                surf.draw_text(
                    text,
                    ix,
                    cy + (combo_h + asc - desc) / 2,
                    combo_x - s(6, scale),
                    "Device usage:",
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    if enabled { pal.text_muted } else { pal.text_disabled },
                );
                let usage_lbl = if ps.usage_enabled {
                    "Use this device (enable)"
                } else {
                    "Don't use this device (disable)"
                };
                let ur = HitRect::new(combo_x, cy, combo_w, combo_h);
                draw_combobox(
                    surf,
                    text,
                    ur,
                    usage_lbl,
                    pal,
                    scale,
                    enabled,
                    state_eq(ps.hover_hit, PropsHit::UsageCombo),
                );
                layout.usage_combo_rect = Some(ur);
                layout.hits.push((ur, PropsHit::UsageCombo));
            }
        }

        PropsTab::Levels => {
            let mut cy = iy;
            let card_h = s(94, scale);
            fill_rounded_rect(surf, ix, cy, iw, card_h, s(8, scale), pal.card);
            stroke_rounded_rect(surf, ix, cy, iw, card_h, s(8, scale), px1, pal.border);

            let gx = ix + s(16, scale);
            let gw = iw - s(32, scale);
            let (asc_t, _, _) = text.line_metrics(12.5, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                gx,
                cy + s(14, scale) + asc_t,
                gx + gw,
                &ps.title,
                12.5,
                scale,
                FontRole::UiBold,
                if enabled { pal.text } else { pal.text_disabled },
            );

            let ctrl_y = cy + s(44, scale);
            let ctrl_h = s(28, scale);
            let bal_w = s(90, scale);
            let mute_w = s(32, scale);
            let val_w = s(46, scale);
            let gap = s(8, scale);
            let bal_r = HitRect::new(gx + gw - bal_w, ctrl_y, bal_w, ctrl_h);
            let mute_r = HitRect::new(bal_r.x - gap - mute_w, ctrl_y, mute_w, ctrl_h);
            let val_r = HitRect::new(mute_r.x - gap - val_w, ctrl_y, val_w, ctrl_h);
            let sl_r = HitRect::new(gx, ctrl_y, (val_r.x - gap - gx).max(40), ctrl_h);

            draw_modern_slider(
                surf,
                sl_r,
                ps.slider_val,
                pal,
                scale,
                enabled,
                ps.muted,
                ps.dragging_master || state_eq(ps.hover_hit, PropsHit::MasterSlider),
                false,
            );
            layout.master_slider_rect = Some(sl_r);
            layout.hits.push((sl_r, PropsHit::MasterSlider));

            draw_line_edit(
                surf,
                text,
                val_r,
                &ps.vol_text,
                pal,
                scale,
                false,
                enabled,
                ps.vol_focused,
                true,
            );
            layout.hits.push((val_r, PropsHit::VolEdit));

            // Mute pill button
            let m_hov = state_eq(ps.hover_hit, PropsHit::MuteBtn) && enabled;
            fill_rounded_rect(
                surf,
                mute_r.x,
                mute_r.y,
                mute_r.w,
                mute_r.h,
                s(6, scale),
                if !enabled {
                    pal.surface_alt
                } else if ps.muted {
                    pal.danger_bg
                } else if m_hov {
                    pal.pill_hover
                } else {
                    pal.pill_bg
                },
            );
            stroke_rounded_rect(
                surf,
                mute_r.x,
                mute_r.y,
                mute_r.w,
                mute_r.h,
                s(6, scale),
                px1,
                if ps.muted && enabled { pal.danger_border } else { pal.border },
            );
            let glyph_sz = s(18, scale) as u32;
            let spk = icons.speaker_glyph(
                glyph_sz,
                if !enabled {
                    pal.text_disabled
                } else if ps.muted {
                    pal.danger
                } else {
                    pal.text
                },
                ps.muted,
            );
            surf.blit_icon(
                mute_r.x + (mute_r.w - glyph_sz as i32) / 2,
                mute_r.y + (mute_r.h - glyph_sz as i32) / 2,
                spk,
            );
            layout.hits.push((mute_r, PropsHit::MuteBtn));

            let has_multi = dev.is_some_and(|d| d.channels.len() > 1);
            draw_pill_button(
                surf,
                text,
                bal_r,
                "Balance...",
                pal,
                scale,
                PillStyle::Secondary,
                enabled && has_multi,
                state_eq(ps.hover_hit, PropsHit::BalanceBtn),
                state_eq(ps.pressed_hit, PropsHit::BalanceBtn),
            );
            layout.hits.push((bal_r, PropsHit::BalanceBtn));
            cy += card_h + s(12, scale);

            if ps.balance_open {
                if let Some(d) = dev {
                    let nch = d.channels.len();
                    let row_step = s(28, scale);
                    let gb_h = s(36, scale) + (nch as i32) * row_step + s(10, scale);
                    fill_rounded_rect(surf, ix, cy, iw, gb_h, s(8, scale), pal.card);
                    stroke_rounded_rect(surf, ix, cy, iw, gb_h, s(8, scale), px1, pal.border);
                    let (asc_b, _, _) = text.line_metrics(10.5, scale, FontRole::UiBold);
                    surf.draw_text(
                        text,
                        gx,
                        cy + s(12, scale) + asc_b,
                        gx + gw,
                        "Channel Balance",
                        10.5,
                        scale,
                        FontRole::UiBold,
                        pal.text_muted,
                    );
                    let mut by = cy + s(34, scale);
                    let max_ch_w = d
                        .channels
                        .iter()
                        .map(|(cname, _)| {
                            let l = pa::channel_display_name(cname);
                            text.measure_width(&l, 11.5, scale, FontRole::UiRegular)
                        })
                        .max()
                        .unwrap_or(s(14, scale));
                    let ch_lbl_w = (max_ch_w + s(10, scale)).max(s(22, scale));
                    let ch_val_w = s(32, scale);
                    for (ci, (cname, _)) in d.channels.iter().enumerate() {
                        let ch_txt = pa::channel_display_name(cname);
                        let rv = ps.real_levels.get(ci).copied().unwrap_or(0);
                        surf.draw_text(
                            text,
                            gx,
                            by + (s(22, scale) + asc - desc) / 2,
                            gx + ch_lbl_w,
                            &ch_txt,
                            11.5,
                            scale,
                            FontRole::UiBold,
                            if enabled { pal.text } else { pal.text_disabled },
                        );
                        let csr = HitRect::new(
                            gx + ch_lbl_w,
                            by,
                            (gw - ch_lbl_w - ch_val_w - s(8, scale)).max(40),
                            s(22, scale),
                        );
                        draw_modern_slider(
                            surf,
                            csr,
                            rv.clamp(0, 100),
                            pal,
                            scale,
                            enabled,
                            ps.muted,
                            ps.dragging_chan == Some(ci)
                                || state_eq(ps.hover_hit, PropsHit::BalanceSlider(ci)),
                            true,
                        );
                        layout.chan_slider_rects.push((ci, csr));
                        layout.hits.push((csr, PropsHit::BalanceSlider(ci)));

                        let vstr = format!("{rv}%");
                        let vw = text.measure_width(&vstr, 11.0, scale, FontRole::UiRegular);
                        surf.draw_text(
                            text,
                            gx + gw - vw,
                            by + (s(22, scale) + asc - desc) / 2,
                            gx + gw + s(2, scale),
                            &vstr,
                            11.0,
                            scale,
                            FontRole::UiRegular,
                            if enabled { pal.text_muted } else { pal.text_disabled },
                        );
                        by += row_step;
                    }
                }
            }
        }

        PropsTab::Advanced => {
            let mut cy = iy;
            let gb_h = s(172, scale);
            fill_rounded_rect(surf, ix, cy, iw, gb_h, s(8, scale), pal.card);
            stroke_rounded_rect(surf, ix, cy, iw, gb_h, s(8, scale), px1, pal.border);
            let gx = ix + s(16, scale);
            let gw = iw - s(32, scale);
            let mut gy = cy + s(14, scale);
            let (asc_b, _, _) = text.line_metrics(10.5, scale, FontRole::UiBold);
            surf.draw_text(text, gx, gy + asc_b, gx + gw, "Default Format", 10.5, scale, FontRole::UiBold, pal.text_muted);
            gy += s(22, scale);
            surf.draw_text(
                text,
                gx,
                gy + asc,
                gx + gw,
                "The sample rate and bit depth used by the sound server:",
                11.5,
                scale,
                FontRole::UiRegular,
                if enabled { pal.text } else { pal.text_disabled },
            );
            gy += lh + s(8, scale);
            let show_test = dev.is_some_and(|d| d.direction == Direction::Playback);
            let test_en = enabled && dev.is_some_and(|d| !d.unplugged());
            let fmt_str = dev
                .map(|d| pa::format_text(&d.spec))
                .unwrap_or_else(|| "unknown".to_string());
            let fmt_w = if show_test { gw - s(84, scale) - s(8, scale) } else { gw };
            let fmt_r = HitRect::new(gx, gy, fmt_w, s(28, scale));
            draw_combobox(surf, text, fmt_r, &fmt_str, pal, scale, false, false);
            if show_test {
                let tr = HitRect::new(gx + gw - s(84, scale), gy, s(84, scale), s(28, scale));
                draw_pill_button(
                    surf,
                    text,
                    tr,
                    "Test",
                    pal,
                    scale,
                    PillStyle::Primary,
                    test_en,
                    state_eq(ps.hover_hit, PropsHit::AdvTestBtn),
                    state_eq(ps.pressed_hit, PropsHit::AdvTestBtn),
                );
                layout.hits.push((tr, PropsHit::AdvTestBtn));
            }
            gy += s(36, scale);
            draw_wrapped(
                surf,
                text,
                gx,
                gy,
                gw,
                "PipeWire runs every device at the graph's active rate and chooses the format dynamically.",
                10.5,
                scale,
                if enabled { pal.text_muted } else { pal.text_disabled },
            );
            cy += gb_h + s(12, scale);

            let info_h = s(92, scale);
            fill_rounded_rect(surf, ix, cy, iw, info_h, s(8, scale), pal.card);
            stroke_rounded_rect(surf, ix, cy, iw, info_h, s(8, scale), px1, pal.border);
            let dev_spec = dev
                .map(|d| if d.spec.is_empty() { "unknown" } else { d.spec.as_str() })
                .unwrap_or("unknown");
            let srv_spec = snap
                .map(|sn| if sn.spec.is_empty() { "unknown" } else { sn.spec.as_str() })
                .unwrap_or("unknown");
            let st_str = dev
                .map(|d| {
                    if d.state.is_empty() {
                        "unknown".to_string()
                    } else {
                        d.state.to_ascii_lowercase()
                    }
                })
                .unwrap_or_else(|| "unknown".to_string());
            let info = format!(
                "Device format: {dev_spec}\nServer default: {srv_spec}\nStream state: {st_str}"
            );
            draw_wrapped(
                surf,
                text,
                gx,
                cy + s(14, scale),
                gw,
                &info,
                11.0,
                scale,
                if enabled { pal.text_muted } else { pal.text_disabled },
            );
        }

        PropsTab::Listen => {
            let card_h = s(210, scale);
            fill_rounded_rect(surf, ix, iy, iw, card_h, s(8, scale), pal.card);
            stroke_rounded_rect(surf, ix, iy, iw, card_h, s(8, scale), px1, pal.border);

            let gx = ix + s(16, scale);
            let gw = iw - s(32, scale);
            let mut cy = iy + s(16, scale);

            let cb_r = draw_checkbox(
                surf,
                text,
                gx,
                cy,
                "Listen to this device",
                ps.listen_checked,
                enabled,
                state_eq(ps.hover_hit, PropsHit::ListenCheck),
                pal,
                scale,
            );
            layout.hits.push((cb_r, PropsHit::ListenCheck));
            cy += cb_r.h + s(14, scale);

            let thr_en = enabled && ps.listen_checked;
            surf.draw_text(
                text,
                gx,
                cy + asc,
                gx + gw,
                "Playback through this device:",
                11.5,
                scale,
                FontRole::UiRegular,
                if thr_en { pal.text } else { pal.text_disabled },
            );
            cy += lh + s(8, scale);

            let thr_lbl = if ps.through_sink.is_empty() {
                "Default Playback Device".to_string()
            } else if let Some(sn) = snap {
                sn.playback
                    .iter()
                    .find(|d| d.name == ps.through_sink)
                    .map(|d| format!("{} ({})", d.title(&sn.cards), d.controller(&sn.cards)))
                    .unwrap_or_else(|| ps.through_sink.clone())
            } else {
                ps.through_sink.clone()
            };
            let tr = HitRect::new(gx, cy, gw, s(28, scale));
            draw_combobox(
                surf,
                text,
                tr,
                &thr_lbl,
                pal,
                scale,
                thr_en,
                state_eq(ps.hover_hit, PropsHit::ThroughCombo),
            );
            layout.through_combo_rect = Some(tr);
            layout.hits.push((tr, PropsHit::ThroughCombo));
            cy += tr.h + s(14, scale);

            draw_wrapped(
                surf,
                text,
                gx,
                cy,
                gw,
                "Routes this input through a playback device via a tagged loopback module that this dialog manages cleanly (foreign modules are never touched).",
                10.5,
                scale,
                if enabled { pal.text_muted } else { pal.text_disabled },
            );
        }
    }

    // Optional feedback message above footer
    if !ps.message.is_empty() {
        let msg_y = fy - s(26, scale);
        let el = elide_text(text, &ps.message, iw, 10.5, scale, FontRole::UiRegular);
        surf.draw_text(text, ix, msg_y + asc, ix + iw, &el, 10.5, scale, FontRole::UiRegular, pal.amber);
    }

    // Bottom OK / Cancel / Apply pill buttons
    let apply_en = !ps.dirty.is_empty() && !ps.gone;
    draw_pill_button(
        surf,
        text,
        ok_r,
        "OK",
        pal,
        scale,
        PillStyle::Primary,
        true,
        state_eq(ps.hover_hit, PropsHit::OkBtn),
        state_eq(ps.pressed_hit, PropsHit::OkBtn),
    );
    draw_pill_button(
        surf,
        text,
        cancel_r,
        "Cancel",
        pal,
        scale,
        PillStyle::Secondary,
        true,
        state_eq(ps.hover_hit, PropsHit::CancelBtn),
        state_eq(ps.pressed_hit, PropsHit::CancelBtn),
    );
    draw_pill_button(
        surf,
        text,
        apply_r,
        "Apply",
        pal,
        scale,
        PillStyle::Secondary,
        apply_en,
        state_eq(ps.hover_hit, PropsHit::ApplyBtn),
        state_eq(ps.pressed_hit, PropsHit::ApplyBtn),
    );
    layout.hits.push((ok_r, PropsHit::OkBtn));
    layout.hits.push((cancel_r, PropsHit::CancelBtn));
    layout.hits.push((apply_r, PropsHit::ApplyBtn));

    layout
}

fn state_eq<T: PartialEq>(opt: Option<T>, target: T) -> bool {
    opt.as_ref() == Some(&target)
}
