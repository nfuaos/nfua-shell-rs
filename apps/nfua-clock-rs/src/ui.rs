//! Full 1:1 interactive UI & C6 — Titanium Neon renderer for `nfua-clock-rs`.

use crate::alerts::NoteKey;
use crate::draw::{self, Palette, Rgb};
use crate::durations;
use crate::engine::{self, Engine, FocusPhase, FocusRunState, Settings, TimerState};
use crate::typing::keysym_to_char;
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::{IconLoader, IconPixmap};
use nfua_common_rs::modern_ui::{
    draw_card, draw_toggle_switch, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    ShmSurface, XK_DELETE, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT,
    XK_TAB, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use serde_json::json;
use std::borrow::Cow;

pub const DEFAULT_W: i32 = 640;
pub const DEFAULT_H: i32 = 560;

const XK_BACKSPACE: u32 = 0xff08;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockTab {
    Timer,
    Stopwatch,
    Focus,
    Alarm,
}

impl ClockTab {
    pub const ALL: [Self; 4] = [Self::Timer, Self::Stopwatch, Self::Focus, Self::Alarm];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Timer => "timer",
            Self::Stopwatch => "stopwatch",
            Self::Focus => "focus",
            Self::Alarm => "alarm",
        }
    }

    pub fn title(self) -> &'static str {
        let key = match self {
            Self::Timer => "Timer",
            Self::Stopwatch => "Stopwatch",
            Self::Focus => "Focus",
            Self::Alarm => "Alarm",
        };
        i18n::tr(key)
    }

    pub fn index(self) -> usize {
        match self {
            Self::Timer => 0,
            Self::Stopwatch => 1,
            Self::Focus => 2,
            Self::Alarm => 3,
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "timer" => Some(Self::Timer),
            "stopwatch" => Some(Self::Stopwatch),
            "focus" => Some(Self::Focus),
            "alarm" => Some(Self::Alarm),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusField {
    None,
    TimerLength,
    TimerLabel,
    AlarmTimeHour,
    AlarmTimeMin,
    AlarmLabel,
    FocusSpin(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Popup {
    None,
    FileMenu(i32, i32),
    ViewMenu(i32, i32),
    HelpMenu(i32, i32),
    PresetCtx(i32, i32, u64),
    AlarmCtx(i32, i32, String),
    About,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HitId {
    MenuFile,
    MenuView,
    MenuHelp,
    MenuCloseWin,
    MenuTheme(&'static str),
    MenuAbout,
    AboutOk,
    Tab(ClockTab),
    Mic,
    // Timer tab
    Preset(u64),
    TimerLengthInput,
    TimerLabelInput,
    TimerStartBtn,
    TimerSavePresetBtn,
    CardMain(String),
    CardPlus(String),
    CardSnooze(String),
    CardReset(String),
    CardRestart(String),
    CardRemove(String),
    CardBodyRinging(String),
    // Stopwatch tab (fixed dedicated slots!)
    SwGo,
    SwLap,
    SwReset,
    SwCopy,
    // Focus tab (fixed dedicated slots!)
    FocusMain,
    FocusSkip,
    FocusStop,
    FocusSpinField(usize),
    FocusSpinUp(usize),
    FocusSpinDown(usize),
    FocusAutoCheck,
    FocusDndCheck,
    // Alarm tab
    AlarmHourField,
    AlarmHourUp,
    AlarmHourDown,
    AlarmMinField,
    AlarmMinUp,
    AlarmMinDown,
    AlarmLabelInput,
    AlarmDayToggle(u8),
    AlarmDayPreset(usize),
    AlarmSaveOrAddBtn,
    AlarmCancelEditBtn,
    AlarmToggle(String),
    AlarmEdit(String),
    AlarmRemove(String),
    AlarmRow(String),
    AlarmRingStop(String),
    AlarmRingSnooze(String),
    // Context menus
    CtxRemovePreset(u64),
    CtxEditAlarm(String),
    CtxRemoveAlarm(String),
}

#[derive(Debug, Clone)]
pub struct HitRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub id: HitId,
    pub enabled: bool,
}

impl HitRect {
    fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiEffect {
    None,
    CloseWindow,
    CopyClipboard(String),
    LaunchVoice,
    ThemeChanged,
    TabChanged,
    StateChanged,
    /// State changed AND silence sound/notification immediately (`None` = silence all).
    StateChangedSilence(Option<NoteKey>),
    SettingChanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BtnIcon {
    None,
    Play,
    Pause,
    Stop,
    Restart,
    Skip,
    Copy,
    Edit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BtnStyle {
    Primary,
    Danger,
    Secondary,
    Preset,
}

/// Longest name a timer or alarm takes from the keyboard (in characters, not bytes).
const MAX_LABEL_CHARS: usize = 60;

const DAY_SHORT: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const DAY_PRESETS: [(&str, &[u8]); 4] = [
    ("Once", &[]),
    ("Daily", &[0, 1, 2, 3, 4, 5, 6]),
    ("Weekdays", &[0, 1, 2, 3, 4]),
    ("Weekends", &[5, 6]),
];

/// Pixel rows just outside a scrolling list viewport, saved before the list paints and
/// put back afterwards. The surface has no clip rectangle, so this lets a row that has
/// scrolled partly out of view be painted whole and then clipped, instead of vanishing
/// and leaving an empty band.
struct ViewportClip {
    above_y0: i32,
    above: Vec<u8>,
    below_y0: i32,
    below: Vec<u8>,
}

impl ViewportClip {
    fn begin(surf: &ShmSurface, top: i32, bot: i32, overhang: i32) -> Self {
        let h = surf.height() as i32;
        let stride = surf.width() as usize * 4;
        let px = surf.pixels();
        let rows = |y0: i32, y1: i32| -> (i32, Vec<u8>) {
            let y0 = y0.clamp(0, h);
            let y1 = y1.clamp(y0, h);
            let (a, b) = (y0 as usize * stride, y1 as usize * stride);
            if b <= px.len() {
                (y0, px[a..b].to_vec())
            } else {
                (y0, Vec::new())
            }
        };
        let (above_y0, above) = rows(top - overhang.max(0), top);
        let (below_y0, below) = rows(bot, bot + overhang.max(0));
        Self {
            above_y0,
            above,
            below_y0,
            below,
        }
    }

    fn end(self, surf: &mut ShmSurface) {
        let stride = surf.width() as usize * 4;
        let px = surf.pixels_mut();
        for (y0, saved) in [(self.above_y0, &self.above), (self.below_y0, &self.below)] {
            let a = y0 as usize * stride;
            if let Some(dst) = px.get_mut(a..a + saved.len()) {
                dst.copy_from_slice(saved);
            }
        }
    }
}

pub struct ClockUi {
    pub tab: ClockTab,
    pub scale: f32,
    #[allow(dead_code)]
    pub tab_icons: [Option<IconPixmap>; 4],
    pub hover: Option<HitId>,
    pub pressed: Option<HitId>,
    pub focus: FocusField,
    pub popup: Popup,

    // Timer inputs
    pub timer_len_text: String,
    pub timer_label_text: String,
    pub timer_msg: String,

    // Alarm editor inputs (shared by New Alarm and Edit Existing Alarm!)
    pub alarm_hour: i32,
    pub alarm_min: i32,
    pub alarm_label_text: String,
    pub alarm_days: Vec<u8>,
    pub alarm_typing_fresh: bool,
    /// Digits typed so far into the focused Focus-tab spinbox (`None` = next digit starts over).
    pub spin_typed: Option<i64>,
    pub editing_alarm_id: Option<String>,
    pub editing_alarm_on: bool,

    // Scroll offsets (physical px) & interactive scrollbar state
    pub timer_scroll: i32,
    pub sw_scroll: i32,
    pub alarm_scroll: i32,
    active_sb: Option<VScrollbar>,
    sb_drag_grab: Option<i32>,
    sb_hovered: bool,

    // Cached hit targets from last render
    pub hits: Vec<HitRect>,
    pub popup_hits: Vec<HitRect>,
    pub voice_available: bool,
    pub dnd_available: bool,
    pub gated_reason: Option<String>,
}

impl ClockUi {
    pub fn new(
        tab: ClockTab,
        scale: f32,
        loader: &mut IconLoader,
        voice_available: bool,
        dnd_available: bool,
        gated_reason: Option<String>,
    ) -> Self {
        let icon_px = ((20.0 * scale).round() as u32).max(16);
        let tab_icons = draw::load_tab_icons(loader, icon_px);
        Self {
            tab,
            scale,
            tab_icons,
            hover: None,
            pressed: None,
            focus: FocusField::None,
            popup: Popup::None,
            timer_len_text: String::new(),
            timer_label_text: String::new(),
            timer_msg: String::new(),
            alarm_hour: 7,
            alarm_min: 0,
            alarm_label_text: String::new(),
            alarm_days: Vec::new(),
            alarm_typing_fresh: true,
            spin_typed: None,
            editing_alarm_id: None,
            editing_alarm_on: true,
            timer_scroll: 0,
            sw_scroll: 0,
            alarm_scroll: 0,
            active_sb: None,
            sb_drag_grab: None,
            sb_hovered: false,
            hits: Vec::new(),
            popup_hits: Vec::new(),
            voice_available,
            dnd_available,
            gated_reason,
        }
    }

    /// Deterministic fixed-slot button rects for a Timer card across ALL states:
    /// returns `(slot0_main, slot1_reset_or_restart, slot2_plus1m, slot3_snooze_x)`.
    pub fn timer_card_slots(&self, cx: i32, cy: i32, card_h: i32) -> (HitRect, HitRect, HitRect, i32) {
        let gap = self.px(6);
        let btn_h = self.px(28);
        let ring_d = self.px(92);
        let rx = cx + self.px(14);
        let col_x = rx + ring_d + self.px(16);
        let by = cy + card_h - self.px(14) - btn_h;
        let slot0_w = self.px(108);
        let slot1_w = self.px(104);
        let slot2_w = self.px(72);

        let slot0_x = col_x;
        let slot1_x = slot0_x + slot0_w + gap;
        let slot2_x = slot1_x + slot1_w + gap;
        let slot3_x = slot2_x + slot2_w + gap;

        (
            HitRect { x: slot0_x, y: by, w: slot0_w, h: btn_h, id: HitId::CardMain(String::new()), enabled: true },
            HitRect { x: slot1_x, y: by, w: slot1_w, h: btn_h, id: HitId::CardReset(String::new()), enabled: true },
            HitRect { x: slot2_x, y: by, w: slot2_w, h: btn_h, id: HitId::CardPlus(String::new()), enabled: true },
            slot3_x,
        )
    }

    pub fn reload_icons(&mut self, loader: &mut IconLoader) {
        let icon_px = ((20.0 * self.scale).round() as u32).max(16);
        self.tab_icons = draw::load_tab_icons(loader, icon_px);
    }

    #[inline]
    fn px(&self, logical: i32) -> i32 {
        ((logical as f32) * self.scale).round() as i32
    }

    #[inline]
    fn px1(&self) -> i32 {
        self.px(1).max(1)
    }

    pub fn window_title(&self, eng: &Engine, now: f64) -> String {
        let app_name = i18n::tr(engine::DISPLAY_NAME);
        let items = eng.live_items(now);
        for it in items {
            let paused = it.get("paused").and_then(|v| v.as_bool()).unwrap_or(false);
            if !paused {
                let raw_lbl = it.get("label").and_then(|v| v.as_str()).unwrap_or("Timer");
                let kind = it.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                let lbl: Cow<'_, str> = if kind == "focus" || raw_lbl == "Timer" || raw_lbl == "Alarm (snoozed)" {
                    i18n::tr_dyn(raw_lbl)
                } else {
                    Cow::Borrowed(raw_lbl)
                };
                let left = it.get("left").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let t = durations::clock_text(left, true);
                if i18n::current_locale() == "en" {
                    return format!("{lbl} · {t} left · {app_name}");
                }
                return format!("{lbl} · {t} · {app_name}");
            }
        }
        app_name.to_owned()
    }

    /// Begin editing an existing alarm in-place by loading its fields into the editor.
    pub fn begin_edit_alarm(&mut self, eng: &Engine, aid: &str) -> bool {
        let Some(a) = eng.alarms.iter().find(|a| a.id == aid) else {
            return false;
        };
        let mut parts = a.time.split(':');
        let h: i32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(7);
        let m: i32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        self.alarm_hour = h.clamp(0, 23);
        self.alarm_min = m.clamp(0, 59);
        self.alarm_label_text = a.label.clone();
        self.alarm_days = a.days.clone();
        self.editing_alarm_id = Some(a.id.clone());
        self.editing_alarm_on = a.on;
        self.focus = FocusField::AlarmTimeHour;
        self.alarm_typing_fresh = true;
        true
    }

    pub fn cancel_edit_alarm(&mut self) {
        self.editing_alarm_id = None;
        self.editing_alarm_on = true;
        self.alarm_hour = 7;
        self.alarm_min = 0;
        self.alarm_label_text.clear();
        self.alarm_days.clear();
        self.alarm_typing_fresh = true;
    }

    fn set_active_scroll(&mut self, val: i32) -> bool {
        let cur = match self.tab {
            ClockTab::Timer => &mut self.timer_scroll,
            ClockTab::Stopwatch => &mut self.sw_scroll,
            ClockTab::Alarm => &mut self.alarm_scroll,
            ClockTab::Focus => return false,
        };
        if *cur != val {
            *cur = val;
            true
        } else {
            false
        }
    }

    fn draw_vscrollbar(&self, surf: &mut ShmSurface, pal: &Palette, sb: VScrollbar) {
        let dragging = self.sb_drag_grab.is_some();
        if dragging || self.sb_hovered {
            let tr_col = mix_rgb(pal.window, pal.border_strong, 0.25);
            fill_rounded_rect(
                surf,
                sb.track_x,
                sb.track_y,
                sb.track_w,
                sb.track_h,
                sb.track_w / 2,
                tr_col,
            );
        }
        let col = if dragging {
            pal.accent
        } else if self.sb_hovered {
            mix_rgb(pal.border_strong, pal.accent, 0.5)
        } else {
            pal.border_strong
        };
        fill_rounded_rect(
            surf,
            sb.track_x,
            sb.thumb_y,
            sb.track_w,
            sb.thumb_h,
            sb.track_w / 2,
            col,
        );
    }

    /// Update hover state from pointer coordinates. Returns `true` ONLY when hover changed!
    pub fn on_motion(&mut self, px: i32, py: i32) -> bool {
        if let Some(grab) = self.sb_drag_grab {
            if let Some(sb) = self.active_sb {
                let ns = sb.drag_scroll(py, grab);
                return self.set_active_scroll(ns);
            }
            return false;
        }
        let nsb = self.popup == Popup::None && self.active_sb.is_some_and(|sb| sb.hit_track(px, py));
        let next = if nsb {
            None
        } else {
            self.hit_test(px, py).map(|h| h.id.clone())
        };
        if next != self.hover || nsb != self.sb_hovered {
            self.hover = next;
            self.sb_hovered = nsb;
            true
        } else {
            false
        }
    }

    pub fn on_leave(&mut self) -> bool {
        let changed = self.hover.is_some() || self.sb_hovered;
        self.hover = None;
        self.sb_hovered = false;
        changed
    }

    pub fn on_button_press(
        &mut self,
        px: i32,
        py: i32,
        button: u8,
        eng: &mut Engine,
        settings: &mut Settings,
        now: f64,
    ) -> (bool, UiEffect) {
        // Mouse wheel (buttons 4 = up, 5 = down)
        if button == 4 || button == 5 {
            if let Some(hit) = self.hit_test(px, py).cloned() {
                let step = if button == 4 { 1 } else { -1 };
                match hit.id {
                    HitId::FocusSpinField(idx)
                    | HitId::FocusSpinUp(idx)
                    | HitId::FocusSpinDown(idx) => {
                        return self.adjust_focus_spin(idx, step, settings);
                    }
                    HitId::AlarmHourField | HitId::AlarmHourUp | HitId::AlarmHourDown => {
                        self.focus = FocusField::AlarmTimeHour;
                        self.adjust_alarm_time(true, step as i32);
                        return (true, UiEffect::None);
                    }
                    HitId::AlarmMinField | HitId::AlarmMinUp | HitId::AlarmMinDown => {
                        self.focus = FocusField::AlarmTimeMin;
                        self.adjust_alarm_time(false, step as i32);
                        return (true, UiEffect::None);
                    }
                    _ => {}
                }
            }
            let dir = if button == 4 { -1 } else { 1 };
            let max_s = self.active_sb.map(|sb| sb.max_scroll).unwrap_or(0);
            match self.tab {
                ClockTab::Timer => {
                    let step = self.px(56);
                    self.timer_scroll = (self.timer_scroll + dir * step).clamp(0, max_s);
                }
                ClockTab::Stopwatch => {
                    let step = self.px(28);
                    self.sw_scroll = (self.sw_scroll + dir * step).clamp(0, max_s);
                }
                ClockTab::Alarm => {
                    let step = self.px(48);
                    self.alarm_scroll = (self.alarm_scroll + dir * step).clamp(0, max_s);
                }
                ClockTab::Focus => {}
            }
            return (true, UiEffect::None);
        }

        // Right-click (button 3) for Preset / Alarm context menus
        if button == 3 {
            self.popup = Popup::None;
            if let Some(hit) = self.hit_test(px, py).cloned() {
                match hit.id {
                    HitId::Preset(secs) => {
                        self.popup = Popup::PresetCtx(px, py, secs);
                        return (true, UiEffect::None);
                    }
                    HitId::AlarmRow(aid)
                    | HitId::AlarmToggle(aid)
                    | HitId::AlarmEdit(aid)
                    | HitId::AlarmRemove(aid) => {
                        self.popup = Popup::AlarmCtx(px, py, aid);
                        return (true, UiEffect::None);
                    }
                    _ => {}
                }
            }
            return (false, UiEffect::None);
        }

        if button != 1 {
            return (false, UiEffect::None);
        }

        // If a popup is open, test popup hits first
        if self.popup != Popup::None {
            if let Some(ph) = self
                .popup_hits
                .iter()
                .rev()
                .find(|h| h.enabled && h.contains(px, py))
                .cloned()
            {
                return self.activate_hit(&ph.id, eng, settings, now);
            }
            self.popup = Popup::None;
            if let Some(hit) = self
                .hits
                .iter()
                .rev()
                .find(|h| h.enabled && h.contains(px, py))
                .cloned()
            {
                if matches!(hit.id, HitId::MenuFile | HitId::MenuView | HitId::MenuHelp) {
                    return self.activate_hit(&hit.id, eng, settings, now);
                }
            }
            return (true, UiEffect::None);
        }

        // Interactive scrollbar drag & track click-jump
        if let Some(sb) = self.active_sb {
            if let Some((grab, jumped)) = sb.on_press(px, py) {
                self.sb_drag_grab = Some(grab);
                self.sb_hovered = true;
                if let Some(ns) = jumped {
                    self.set_active_scroll(ns);
                }
                return (true, UiEffect::None);
            }
        }

        if let Some(hit) = self
            .hits
            .iter()
            .rev()
            .find(|h| h.enabled && h.contains(px, py))
            .cloned()
        {
            self.pressed = Some(hit.id.clone());
            return self.activate_hit(&hit.id, eng, settings, now);
        }

        // Clicking empty area blurs text focus
        if self.focus != FocusField::None {
            self.focus = FocusField::None;
            return (true, UiEffect::None);
        }
        (false, UiEffect::None)
    }

    pub fn on_button_release(&mut self) -> bool {
        let mut changed = false;
        if self.sb_drag_grab.take().is_some() {
            changed = true;
        }
        if self.pressed.take().is_some() {
            changed = true;
        }
        changed
    }

    /// Whether the alarm editor's Once / Daily / Weekdays / Weekends chips need a row of
    /// their own at window width `w` (they never get silently dropped), plus their widths.
    fn alarm_preset_layout(&self, w: i32) -> (bool, [i32; 4]) {
        let pad = self.px(14);
        let ed_pad = self.px(12);
        let day_w = self.px(36);
        let day_gap = self.px(4);
        let widths = [self.px(46), self.px(46), self.px(68), self.px(68)];
        let days_end = pad + ed_pad + 7 * (day_w + day_gap);
        let presets_total: i32 = widths.iter().sum::<i32>() + 3 * day_gap;
        let ex_end = w - pad - ed_pad;
        (days_end + self.px(6) + presets_total > ex_end + self.px(2), widths)
    }

    fn alarm_preset_layout_measured(&self, w: i32, text: &mut TextEngine) -> (bool, [i32; 4]) {
        let (base_wrap, mut widths) = self.alarm_preset_layout(w);
        if i18n::current_locale() == "en" {
            return (base_wrap, widths);
        }
        let pad = self.px(14);
        let ed_pad = self.px(12);
        let day_w = self.px(36);
        let day_gap = self.px(4);
        for (i, (key, _)) in DAY_PRESETS.iter().enumerate() {
            let lbl = i18n::tr(key);
            let tw = text.measure_width(lbl, 12.0, self.scale, FontRole::UiBold);
            widths[i] = widths[i].max(tw + self.px(18));
        }
        let days_end = pad + ed_pad + 7 * (day_w + day_gap);
        let presets_total: i32 = widths.iter().sum::<i32>() + 3 * day_gap;
        let ex_end = w - pad - ed_pad;
        (days_end + self.px(6) + presets_total > ex_end + self.px(2), widths)
    }

    /// Width and gap of the seven M T W T F S S day chips in an alarm row with `avail`
    /// pixels: full size when they fit, squeezed when the window is narrow, and `None` when
    /// even squeezed chips would not fit (the row then shows the repeat text instead), so
    /// no weekday is ever silently cut off.
    fn day_chip_metrics(&self, avail: i32) -> Option<(i32, i32)> {
        let (full_w, full_gap) = (self.px(22), self.px(4));
        if 7 * full_w + 6 * full_gap <= avail {
            return Some((full_w, full_gap));
        }
        let gap = self.px(2);
        let w = (avail - 6 * gap) / 7;
        (w >= self.px(15)).then_some((w, gap))
    }

    /// Trim the hit areas pushed since `from` to the visible list band `top..bot`, so a row
    /// scrolled partly out of view never steals clicks from the controls above or below it.
    fn clip_hits_since(&mut self, from: usize, top: i32, bot: i32) {
        if from >= self.hits.len() {
            return;
        }
        let tail = self.hits.split_off(from);
        for mut hr in tail {
            let y0 = hr.y.max(top);
            let y1 = (hr.y + hr.h).min(bot);
            if y1 > y0 {
                hr.y = y0;
                hr.h = y1 - y0;
                self.hits.push(hr);
            }
        }
    }

    fn hit_test(&self, px: i32, py: i32) -> Option<&HitRect> {
        if self.popup != Popup::None {
            return self
                .popup_hits
                .iter()
                .rev()
                .find(|h| h.enabled && h.contains(px, py));
        }
        self.hits
            .iter()
            .rev()
            .find(|h| h.enabled && h.contains(px, py))
    }

    fn activate_hit(
        &mut self,
        id: &HitId,
        eng: &mut Engine,
        settings: &mut Settings,
        now: f64,
    ) -> (bool, UiEffect) {
        match id {
            HitId::MenuFile => {
                let mx = self
                    .hits
                    .iter()
                    .find(|h| h.id == HitId::MenuFile)
                    .map(|h| h.x)
                    .unwrap_or_else(|| self.px(10));
                self.popup = Popup::FileMenu(mx, self.px(24));
                (true, UiEffect::None)
            }
            HitId::MenuView => {
                let mx = self
                    .hits
                    .iter()
                    .find(|h| h.id == HitId::MenuView)
                    .map(|h| h.x)
                    .unwrap_or_else(|| self.px(48));
                self.popup = Popup::ViewMenu(mx, self.px(24));
                (true, UiEffect::None)
            }
            HitId::MenuHelp => {
                let mx = self
                    .hits
                    .iter()
                    .find(|h| h.id == HitId::MenuHelp)
                    .map(|h| h.x)
                    .unwrap_or_else(|| self.px(92));
                self.popup = Popup::HelpMenu(mx, self.px(24));
                (true, UiEffect::None)
            }
            HitId::MenuCloseWin => {
                self.popup = Popup::None;
                (true, UiEffect::CloseWindow)
            }
            HitId::MenuTheme(mode) => {
                self.popup = Popup::None;
                if self.gated_reason.is_some() {
                    return (true, UiEffect::None);
                }
                settings.theme = (*mode).to_string();
                let _ = settings.save_key("theme", json!(settings.theme));
                (true, UiEffect::ThemeChanged)
            }
            HitId::MenuAbout => {
                self.popup = Popup::About;
                (true, UiEffect::None)
            }
            HitId::AboutOk => {
                self.popup = Popup::None;
                (true, UiEffect::None)
            }
            HitId::Tab(t) => {
                let changed = self.tab != *t;
                self.tab = *t;
                self.focus = FocusField::None;
                self.popup = Popup::None;
                (true, if changed { UiEffect::TabChanged } else { UiEffect::None })
            }
            HitId::Mic => {
                if self.voice_available && self.gated_reason.is_none() {
                    (true, UiEffect::LaunchVoice)
                } else {
                    (false, UiEffect::None)
                }
            }
            // ---- Timer tab ----
            HitId::Preset(secs) => {
                if let Some(ref why) = self.gated_reason {
                    self.timer_msg = why.clone();
                    return (true, UiEffect::None);
                }
                let lbl = self.timer_label_text.trim().to_string();
                let reused = if lbl.is_empty() {
                    eng.timers
                        .iter()
                        .find(|t| {
                            (t.total - (*secs as f64)).abs() < 0.5
                                && matches!(
                                    t.state,
                                    TimerState::Done | TimerState::Idle | TimerState::Paused
                                )
                        })
                        .map(|t| t.id.clone())
                } else {
                    None
                };
                if let Some(tid) = reused {
                    let _ = eng.timer_restart(&tid, now);
                } else {
                    let opt = if lbl.is_empty() { None } else { Some(lbl.as_str()) };
                    eng.add_timer(*secs, opt, true, now);
                }
                self.timer_label_text.clear();
                self.timer_msg.clear();
                (true, UiEffect::StateChanged)
            }
            HitId::TimerLengthInput => {
                self.focus = FocusField::TimerLength;
                (true, UiEffect::None)
            }
            HitId::TimerLabelInput => {
                self.focus = FocusField::TimerLabel;
                (true, UiEffect::None)
            }
            HitId::TimerStartBtn => self.start_new_timer(eng, now),
            HitId::TimerSavePresetBtn => self.save_preset(settings),
            HitId::CardMain(tid) => {
                if let Some(ref why) = self.gated_reason {
                    self.timer_msg = why.clone();
                    return (true, UiEffect::None);
                }
                let is_ringing = eng.ringing_timers(now).iter().any(|t| &t.id == tid);
                if is_ringing {
                    let _ = eng.stop_item(Some(tid), now);
                } else if let Some(t) = eng.timers.iter().find(|t| &t.id == tid) {
                    match t.state {
                        TimerState::Running => {
                            let _ = eng.timer_pause(tid, now);
                        }
                        TimerState::Paused | TimerState::Idle => {
                            let _ = eng.timer_resume(tid, now);
                        }
                        TimerState::Done => {
                            let _ = eng.timer_restart(tid, now);
                        }
                    }
                }
                (true, UiEffect::StateChangedSilence(Some(NoteKey::Timer(tid.clone()))))
            }
            HitId::CardBodyRinging(tid) => {
                if self.gated_reason.is_none() {
                    let _ = eng.stop_item(Some(tid), now);
                    return (
                        true,
                        UiEffect::StateChangedSilence(Some(NoteKey::Timer(tid.clone()))),
                    );
                }
                (false, UiEffect::None)
            }
            HitId::CardPlus(tid) => {
                if self.gated_reason.is_none() {
                    let was_done = eng
                        .timers
                        .iter()
                        .find(|t| &t.id == tid)
                        .is_some_and(|t| t.state == TimerState::Done);
                    let _ = eng.timer_plus(tid, 60.0, now);
                    if was_done {
                        return (
                            true,
                            UiEffect::StateChangedSilence(Some(NoteKey::Timer(tid.clone()))),
                        );
                    }
                    return (true, UiEffect::StateChanged);
                }
                (false, UiEffect::None)
            }
            HitId::CardSnooze(tid) => {
                if self.gated_reason.is_none() {
                    let secs = (settings.snooze_minutes.max(1) * 60) as f64;
                    let _ = eng.timer_snooze(tid, secs, now);
                    return (
                        true,
                        UiEffect::StateChangedSilence(Some(NoteKey::Timer(tid.clone()))),
                    );
                }
                (false, UiEffect::None)
            }
            HitId::CardReset(tid) => {
                if self.gated_reason.is_none() {
                    let _ = eng.timer_reset(tid);
                    return (
                        true,
                        UiEffect::StateChangedSilence(Some(NoteKey::Timer(tid.clone()))),
                    );
                }
                (false, UiEffect::None)
            }
            HitId::CardRestart(tid) => {
                if self.gated_reason.is_none() {
                    let _ = eng.timer_restart(tid, now);
                    return (
                        true,
                        UiEffect::StateChangedSilence(Some(NoteKey::Timer(tid.clone()))),
                    );
                }
                (false, UiEffect::None)
            }
            HitId::CardRemove(tid) => {
                if self.gated_reason.is_none() {
                    let _ = eng.timer_remove(tid);
                    return (
                        true,
                        UiEffect::StateChangedSilence(Some(NoteKey::Timer(tid.clone()))),
                    );
                }
                (false, UiEffect::None)
            }
            HitId::CtxRemovePreset(secs) => {
                self.popup = Popup::None;
                if self.gated_reason.is_none() {
                    settings.presets.retain(|&s| s != *secs);
                    let _ = settings.save_key("presets", json!(settings.presets));
                    return (true, UiEffect::SettingChanged);
                }
                (true, UiEffect::None)
            }
            // ---- Stopwatch tab ----
            HitId::SwGo => {
                if self.gated_reason.is_none() {
                    let _ = eng.sw_action("toggle", now);
                    return (true, UiEffect::StateChanged);
                }
                (false, UiEffect::None)
            }
            HitId::SwLap => {
                if self.gated_reason.is_none() && eng.stopwatch.running {
                    let _ = eng.sw_action("lap", now);
                    return (true, UiEffect::StateChanged);
                }
                (false, UiEffect::None)
            }
            HitId::SwReset => {
                if self.gated_reason.is_none()
                    && (eng.stopwatch.running
                        || eng.stopwatch.base > 0.0
                        || !eng.stopwatch.laps.is_empty())
                {
                    let _ = eng.sw_action("reset", now);
                    self.sw_scroll = 0;
                    return (true, UiEffect::StateChanged);
                }
                (false, UiEffect::None)
            }
            HitId::SwCopy => {
                if !eng.stopwatch.laps.is_empty() {
                    return (true, UiEffect::CopyClipboard(eng.sw_laps_text()));
                }
                (false, UiEffect::None)
            }
            // ---- Focus tab ----
            HitId::FocusMain => {
                if self.gated_reason.is_none() {
                    let res = match eng.focus.state {
                        FocusRunState::Running => eng.focus_pause(now, settings),
                        FocusRunState::Paused => eng.focus_resume(now, settings),
                        FocusRunState::Waiting | FocusRunState::Idle => {
                            eng.focus_start(now, settings)
                        }
                    };
                    if res.is_ok() {
                        return (true, UiEffect::StateChangedSilence(Some(NoteKey::Focus)));
                    }
                }
                (false, UiEffect::None)
            }
            HitId::FocusSkip => {
                if self.gated_reason.is_none() && eng.focus_skip(now, settings).is_ok() {
                    return (true, UiEffect::StateChangedSilence(Some(NoteKey::Focus)));
                }
                (false, UiEffect::None)
            }
            HitId::FocusStop => {
                if self.gated_reason.is_none() {
                    eng.focus_stop();
                    return (true, UiEffect::StateChangedSilence(Some(NoteKey::Focus)));
                }
                (false, UiEffect::None)
            }
            HitId::FocusSpinField(idx) => {
                self.focus = FocusField::FocusSpin(*idx);
                self.spin_typed = None;
                (true, UiEffect::None)
            }
            HitId::FocusSpinUp(idx) => self.adjust_focus_spin(*idx, 1, settings),
            HitId::FocusSpinDown(idx) => self.adjust_focus_spin(*idx, -1, settings),
            HitId::FocusAutoCheck => {
                if self.gated_reason.is_none() {
                    settings.focus_auto_start = !settings.focus_auto_start;
                    let _ = settings.save_key("focus_auto_start", json!(settings.focus_auto_start));
                    return (true, UiEffect::SettingChanged);
                }
                (false, UiEffect::None)
            }
            HitId::FocusDndCheck => {
                if self.gated_reason.is_none() && (self.dnd_available || settings.focus_dnd) {
                    settings.focus_dnd = !settings.focus_dnd;
                    let _ = settings.save_key("focus_dnd", json!(settings.focus_dnd));
                    return (true, UiEffect::SettingChanged);
                }
                (false, UiEffect::None)
            }
            // ---- Alarm tab ----
            HitId::AlarmHourField => {
                self.focus = FocusField::AlarmTimeHour;
                self.alarm_typing_fresh = true;
                (true, UiEffect::None)
            }
            HitId::AlarmMinField => {
                self.focus = FocusField::AlarmTimeMin;
                self.alarm_typing_fresh = true;
                (true, UiEffect::None)
            }
            HitId::AlarmHourUp => {
                self.focus = FocusField::AlarmTimeHour;
                self.adjust_alarm_time(true, 1);
                (true, UiEffect::None)
            }
            HitId::AlarmHourDown => {
                self.focus = FocusField::AlarmTimeHour;
                self.adjust_alarm_time(true, -1);
                (true, UiEffect::None)
            }
            HitId::AlarmMinUp => {
                self.focus = FocusField::AlarmTimeMin;
                self.adjust_alarm_time(false, 1);
                (true, UiEffect::None)
            }
            HitId::AlarmMinDown => {
                self.focus = FocusField::AlarmTimeMin;
                self.adjust_alarm_time(false, -1);
                (true, UiEffect::None)
            }
            HitId::AlarmLabelInput => {
                self.focus = FocusField::AlarmLabel;
                (true, UiEffect::None)
            }
            HitId::AlarmDayToggle(d) => {
                if let Some(pos) = self.alarm_days.iter().position(|x| x == d) {
                    self.alarm_days.remove(pos);
                } else {
                    self.alarm_days.push(*d);
                    self.alarm_days.sort_unstable();
                }
                (true, UiEffect::None)
            }
            HitId::AlarmDayPreset(idx) => {
                if let Some((_, preset)) = DAY_PRESETS.get(*idx) {
                    self.alarm_days = preset.to_vec();
                }
                (true, UiEffect::None)
            }
            HitId::AlarmSaveOrAddBtn => self.commit_alarm_editor(eng, now),
            HitId::AlarmCancelEditBtn => {
                self.cancel_edit_alarm();
                self.focus = FocusField::None;
                (true, UiEffect::None)
            }
            HitId::AlarmToggle(aid) => {
                if self.gated_reason.is_none() {
                    if let Some(a) = eng.alarms.iter().find(|a| &a.id == aid) {
                        let next_on = !a.on;
                        let _ = eng.alarm_switch(aid, next_on, now);
                        if self.editing_alarm_id.as_deref() == Some(aid.as_str()) {
                            self.editing_alarm_on = next_on;
                        }
                        return (
                            true,
                            UiEffect::StateChangedSilence(Some(NoteKey::Alarm(aid.clone()))),
                        );
                    }
                }
                (false, UiEffect::None)
            }
            HitId::AlarmEdit(aid) | HitId::AlarmRow(aid) => {
                if self.begin_edit_alarm(eng, aid) {
                    return (true, UiEffect::None);
                }
                (false, UiEffect::None)
            }
            HitId::AlarmRemove(aid) => {
                if self.gated_reason.is_none() {
                    if self.editing_alarm_id.as_deref() == Some(aid.as_str()) {
                        self.cancel_edit_alarm();
                    }
                    let _ = eng.alarm_remove(aid);
                    return (
                        true,
                        UiEffect::StateChangedSilence(Some(NoteKey::Alarm(aid.clone()))),
                    );
                }
                (false, UiEffect::None)
            }
            HitId::CtxEditAlarm(aid) => {
                self.popup = Popup::None;
                self.begin_edit_alarm(eng, aid);
                (true, UiEffect::None)
            }
            HitId::CtxRemoveAlarm(aid) => {
                self.popup = Popup::None;
                if self.gated_reason.is_none() {
                    if self.editing_alarm_id.as_deref() == Some(aid.as_str()) {
                        self.cancel_edit_alarm();
                    }
                    let _ = eng.alarm_remove(aid);
                    return (
                        true,
                        UiEffect::StateChangedSilence(Some(NoteKey::Alarm(aid.clone()))),
                    );
                }
                (true, UiEffect::None)
            }
            HitId::AlarmRingStop(aid) => {
                if self.gated_reason.is_none() {
                    let _ = eng.stop_item(Some(aid), now);
                    return (
                        true,
                        UiEffect::StateChangedSilence(Some(NoteKey::Alarm(aid.clone()))),
                    );
                }
                (false, UiEffect::None)
            }
            HitId::AlarmRingSnooze(aid) => {
                if self.gated_reason.is_none() {
                    let op = json!({"op": "alarm_action", "what": "snooze", "ref": aid});
                    if eng.do_op(&op, settings, now).is_ok() {
                        return (
                            true,
                            UiEffect::StateChangedSilence(Some(NoteKey::Alarm(aid.clone()))),
                        );
                    }
                }
                (false, UiEffect::None)
            }
        }
    }

    fn commit_alarm_editor(&mut self, eng: &mut Engine, now: f64) -> (bool, UiEffect) {
        if self.gated_reason.is_some() {
            return (false, UiEffect::None);
        }
        let hhmm = format!("{:02}:{:02}", self.alarm_hour, self.alarm_min);
        let lbl = self.alarm_label_text.trim().to_string();
        let opt = if lbl.is_empty() { None } else { Some(lbl.as_str()) };
        let days = self.alarm_days.clone();

        if let Some(edit_id) = self.editing_alarm_id.clone() {
            let on = self.editing_alarm_on;
            if eng.alarm_update(&edit_id, &hhmm, opt, days, on, now).is_ok() {
                self.cancel_edit_alarm();
                self.focus = FocusField::None;
                return (
                    true,
                    UiEffect::StateChangedSilence(Some(NoteKey::Alarm(edit_id))),
                );
            }
            return (false, UiEffect::None);
        }

        if eng.add_alarm(&hhmm, opt, days, true, now).is_ok() {
            self.alarm_label_text.clear();
            self.alarm_typing_fresh = true;
            return (true, UiEffect::StateChanged);
        }
        (false, UiEffect::None)
    }

    fn adjust_focus_spin(
        &mut self,
        idx: usize,
        delta: i64,
        settings: &mut Settings,
    ) -> (bool, UiEffect) {
        let cur = focus_spin_value(idx, settings);
        self.set_focus_spin(idx, cur + delta, settings)
    }

    /// Store a Focus-tab spinbox value (clamped to its range) and save it.
    fn set_focus_spin(&mut self, idx: usize, value: i64, settings: &mut Settings) -> (bool, UiEffect) {
        if self.gated_reason.is_some() {
            return (false, UiEffect::None);
        }
        let (min, max) = focus_spin_range(idx);
        let val = value.clamp(min, max);
        let (key, slot) = match idx {
            0 => ("focus_minutes", &mut settings.focus_minutes),
            1 => ("short_break_minutes", &mut settings.short_break_minutes),
            2 => ("long_break_minutes", &mut settings.long_break_minutes),
            3 => ("rounds_before_long", &mut settings.rounds_before_long),
            _ => return (false, UiEffect::None),
        };
        if *slot == val {
            return (true, UiEffect::None);
        }
        *slot = val;
        let _ = settings.save_key(key, json!(val));
        (true, UiEffect::SettingChanged)
    }

    fn adjust_alarm_time(&mut self, is_hour: bool, delta: i32) {
        if is_hour {
            self.alarm_hour = (self.alarm_hour + delta).rem_euclid(24);
        } else {
            self.alarm_min = (self.alarm_min + delta).rem_euclid(60);
        }
        self.alarm_typing_fresh = true;
    }

    fn start_new_timer(&mut self, eng: &mut Engine, now: f64) -> (bool, UiEffect) {
        if let Some(ref why) = self.gated_reason {
            self.timer_msg = why.clone();
            return (true, UiEffect::None);
        }
        let text = self.timer_len_text.trim().to_string();
        if text.is_empty() {
            self.timer_msg = i18n::tr("Type a length first, e.g. 5m or 1:30.").to_owned();
            return (true, UiEffect::None);
        }
        match durations::parse(&text) {
            Ok(secs) => {
                let lbl = self.timer_label_text.trim().to_string();
                let opt = if lbl.is_empty() { None } else { Some(lbl.as_str()) };
                eng.add_timer(secs, opt, true, now);
                self.timer_len_text.clear();
                self.timer_label_text.clear();
                self.timer_msg.clear();
                (true, UiEffect::StateChanged)
            }
            Err(why) => {
                self.timer_msg = i18n::tr_dyn(&why).into_owned();
                (true, UiEffect::None)
            }
        }
    }

    fn save_preset(&mut self, settings: &mut Settings) -> (bool, UiEffect) {
        if let Some(ref why) = self.gated_reason {
            self.timer_msg = why.clone();
            return (true, UiEffect::None);
        }
        match durations::parse(self.timer_len_text.trim()) {
            Ok(secs) => {
                if !settings.presets.contains(&secs) {
                    if settings.presets.len() >= engine::MAX_PRESETS {
                        self.timer_msg = if i18n::current_locale() == "en" {
                            format!(
                                "At most {} presets: right-click one to remove it first.",
                                engine::MAX_PRESETS
                            )
                        } else {
                            format!(
                                "{} ({}) — {}",
                                i18n::tr("Presets"),
                                engine::MAX_PRESETS,
                                i18n::tr("Remove preset")
                            )
                        };
                        return (true, UiEffect::None);
                    }
                    settings.presets.push(secs);
                    settings.presets.sort_unstable();
                    let _ = settings.save_key("presets", json!(settings.presets));
                    self.timer_msg.clear();
                    return (true, UiEffect::SettingChanged);
                }
                self.timer_msg.clear();
                (true, UiEffect::None)
            }
            Err(why) => {
                self.timer_msg = i18n::tr_dyn(&why).into_owned();
                (true, UiEffect::None)
            }
        }
    }

    /// Key press as plain ASCII typing (the test harness's entry point).
    #[cfg(test)]
    pub fn on_key_press(
        &mut self,
        keysym: u32,
        eng: &mut Engine,
        settings: &mut Settings,
        now: f64,
    ) -> (bool, UiEffect) {
        self.on_key_press_typed(keysym, keysym_to_char(keysym), eng, settings, now)
    }

    /// Key press with the character it types in the active keyboard layout. `keysym` is
    /// the layout-independent (group 0) keysym used for shortcuts, lengths and times;
    /// `typed` goes into the free-text name fields.
    pub fn on_key_press_typed(
        &mut self,
        keysym: u32,
        typed: Option<char>,
        eng: &mut Engine,
        settings: &mut Settings,
        now: f64,
    ) -> (bool, UiEffect) {
        if keysym == XK_ESCAPE {
            if self.popup != Popup::None {
                self.popup = Popup::None;
                return (true, UiEffect::None);
            }
            if self.editing_alarm_id.is_some() {
                self.cancel_edit_alarm();
                self.focus = FocusField::None;
                return (true, UiEffect::None);
            }
            if self.gated_reason.is_none() {
                let had_ringing =
                    !eng.ringing_timers(now).is_empty() || !eng.ringing_alarms.is_empty();
                let _ = eng.stop_item(None, now);
                if had_ringing {
                    return (true, UiEffect::StateChangedSilence(None));
                }
                // Still let main.rs silence any stray playing sound / open note on Esc
                return (false, UiEffect::StateChangedSilence(None));
            }
            return (false, UiEffect::None);
        }

        if keysym == XK_TAB {
            self.focus = match self.focus {
                FocusField::TimerLength => FocusField::TimerLabel,
                FocusField::TimerLabel => FocusField::TimerLength,
                FocusField::AlarmTimeHour => {
                    self.alarm_typing_fresh = true;
                    FocusField::AlarmTimeMin
                }
                FocusField::AlarmTimeMin => FocusField::AlarmLabel,
                FocusField::AlarmLabel => {
                    self.alarm_typing_fresh = true;
                    FocusField::AlarmTimeHour
                }
                _ => self.focus,
            };
            return (true, UiEffect::None);
        }

        if keysym == XK_RETURN {
            match self.focus {
                FocusField::TimerLength | FocusField::TimerLabel => {
                    return self.start_new_timer(eng, now);
                }
                FocusField::AlarmLabel | FocusField::AlarmTimeHour | FocusField::AlarmTimeMin => {
                    return self.commit_alarm_editor(eng, now);
                }
                _ => {}
            }
        }

        match self.focus {
            FocusField::TimerLength => {
                if keysym == XK_BACKSPACE || keysym == XK_DELETE {
                    self.timer_len_text.pop();
                    return (true, UiEffect::None);
                }
                if let Some(ch) = keysym_to_char(keysym) {
                    if self.timer_len_text.len() < 32 {
                        self.timer_len_text.push(ch);
                        return (true, UiEffect::None);
                    }
                }
            }
            FocusField::TimerLabel => {
                if keysym == XK_BACKSPACE || keysym == XK_DELETE {
                    self.timer_label_text.pop();
                    return (true, UiEffect::None);
                }
                if let Some(ch) = typed {
                    if self.timer_label_text.chars().count() < MAX_LABEL_CHARS {
                        self.timer_label_text.push(ch);
                        return (true, UiEffect::None);
                    }
                }
            }
            FocusField::AlarmLabel => {
                if keysym == XK_BACKSPACE || keysym == XK_DELETE {
                    self.alarm_label_text.pop();
                    return (true, UiEffect::None);
                }
                if let Some(ch) = typed {
                    if self.alarm_label_text.chars().count() < MAX_LABEL_CHARS {
                        self.alarm_label_text.push(ch);
                        return (true, UiEffect::None);
                    }
                }
            }
            FocusField::AlarmTimeHour => {
                if keysym == XK_UP {
                    self.adjust_alarm_time(true, 1);
                    return (true, UiEffect::None);
                }
                if keysym == XK_DOWN {
                    self.adjust_alarm_time(true, -1);
                    return (true, UiEffect::None);
                }
                if keysym == XK_RIGHT || keysym == XK_END {
                    self.focus = FocusField::AlarmTimeMin;
                    self.alarm_typing_fresh = true;
                    return (true, UiEffect::None);
                }
                if keysym == XK_BACKSPACE {
                    self.alarm_hour /= 10;
                    self.alarm_typing_fresh = self.alarm_hour == 0;
                    return (true, UiEffect::None);
                }
                if keysym == XK_DELETE {
                    self.alarm_hour = 0;
                    self.alarm_typing_fresh = true;
                    return (true, UiEffect::None);
                }
                if let Some(ch) = keysym_to_char(keysym) {
                    if ch == ':' {
                        self.focus = FocusField::AlarmTimeMin;
                        self.alarm_typing_fresh = true;
                        return (true, UiEffect::None);
                    }
                    if let Some(d) = ch.to_digit(10) {
                        let d = d as i32;
                        if self.alarm_typing_fresh {
                            self.alarm_hour = d;
                            if d >= 3 {
                                // Only 0, 1, 2 can lead a valid 2-digit hour (00..23)
                                self.focus = FocusField::AlarmTimeMin;
                                self.alarm_typing_fresh = true;
                            } else {
                                self.alarm_typing_fresh = false;
                            }
                        } else {
                            let cand = self.alarm_hour * 10 + d;
                            if cand <= 23 {
                                self.alarm_hour = cand;
                                self.focus = FocusField::AlarmTimeMin;
                                self.alarm_typing_fresh = true;
                            } else {
                                // Start fresh with the typed digit instead of getting stuck!
                                self.alarm_hour = d;
                                if d >= 3 {
                                    self.focus = FocusField::AlarmTimeMin;
                                    self.alarm_typing_fresh = true;
                                } else {
                                    self.alarm_typing_fresh = false;
                                }
                            }
                        }
                        return (true, UiEffect::None);
                    }
                }
            }
            FocusField::AlarmTimeMin => {
                if keysym == XK_UP {
                    self.adjust_alarm_time(false, 1);
                    return (true, UiEffect::None);
                }
                if keysym == XK_DOWN {
                    self.adjust_alarm_time(false, -1);
                    return (true, UiEffect::None);
                }
                if keysym == XK_LEFT || keysym == XK_HOME {
                    self.focus = FocusField::AlarmTimeHour;
                    self.alarm_typing_fresh = true;
                    return (true, UiEffect::None);
                }
                if keysym == XK_BACKSPACE {
                    self.alarm_min /= 10;
                    self.alarm_typing_fresh = self.alarm_min == 0;
                    return (true, UiEffect::None);
                }
                if keysym == XK_DELETE {
                    self.alarm_min = 0;
                    self.alarm_typing_fresh = true;
                    return (true, UiEffect::None);
                }
                if let Some(ch) = keysym_to_char(keysym) {
                    if let Some(d) = ch.to_digit(10) {
                        let d = d as i32;
                        if self.alarm_typing_fresh {
                            self.alarm_min = d;
                            self.alarm_typing_fresh = d >= 6;
                        } else {
                            let cand = self.alarm_min * 10 + d;
                            if cand <= 59 {
                                self.alarm_min = cand;
                                self.alarm_typing_fresh = true;
                            } else {
                                self.alarm_min = d;
                                self.alarm_typing_fresh = d >= 6;
                            }
                        }
                        return (true, UiEffect::None);
                    }
                }
            }
            FocusField::FocusSpin(idx) => {
                if keysym == XK_UP {
                    self.spin_typed = None;
                    return self.adjust_focus_spin(idx, 1, settings);
                }
                if keysym == XK_DOWN {
                    self.spin_typed = None;
                    return self.adjust_focus_spin(idx, -1, settings);
                }
                if keysym == XK_BACKSPACE || keysym == XK_DELETE {
                    let raw = if keysym == XK_DELETE {
                        0
                    } else {
                        self.spin_typed.unwrap_or_else(|| focus_spin_value(idx, settings)) / 10
                    };
                    self.spin_typed = Some(raw);
                    return self.set_focus_spin(idx, raw, settings);
                }
                if let Some(d) = keysym_to_char(keysym).and_then(|c| c.to_digit(10)) {
                    let d = i64::from(d);
                    let (_, max) = focus_spin_range(idx);
                    let mut raw = self.spin_typed.map_or(d, |r| r * 10 + d);
                    if raw > max {
                        raw = d;
                    }
                    // Once another digit could only overflow, the next one starts a new number.
                    self.spin_typed = if raw * 10 > max { None } else { Some(raw) };
                    return self.set_focus_spin(idx, raw, settings);
                }
            }
            FocusField::None => {}
        }
        (false, UiEffect::None)
    }

    // -----------------------------------------------------------------------
    // C6 — Titanium Neon Modern Renderer
    // -----------------------------------------------------------------------

    pub fn render(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        eng: &mut Engine,
        settings: &Settings,
        pal: &Palette,
        now: f64,
    ) {
        self.hits.clear();
        self.popup_hits.clear();
        self.active_sb = None;

        let w = surf.width() as i32;
        let h = surf.height() as i32;
        surf.clear(pal.window);

        let b1 = self.px1();
        let (asc12, desc12, _lh12) = text.line_metrics(12.0, self.scale, FontRole::UiRegular);
        let text_mid_y = |ry: i32, rh: i32| -> i32 { ry + (rh + asc12 - desc12) / 2 };

        // ---- Top Chrome Band (Menu Bar + Segmented Pill Navigation Header) ----
        let mb_h = self.px(24);
        let nav_y = mb_h + self.px(2);
        let nav_h = self.px(38);
        let header_h = nav_y + nav_h + self.px(8);
        let div_y = header_h - b1;
        surf.fill_rect(0, 0, w, div_y, pal.header_bg);

        // ---- 1. Slim Menu Bar (y = 0..24 logical) ----
        let mut mx = self.px(8);
        for (lbl_key, id, active_popup) in [
            ("File", HitId::MenuFile, matches!(self.popup, Popup::FileMenu(_, _))),
            ("View", HitId::MenuView, matches!(self.popup, Popup::ViewMenu(_, _))),
            ("Help", HitId::MenuHelp, matches!(self.popup, Popup::HelpMenu(_, _))),
        ] {
            let lbl = i18n::tr(lbl_key);
            let tw = text.measure_width(lbl, 11.5, self.scale, FontRole::UiRegular);
            let mw = tw + self.px(16);
            let is_hov = self.hover.as_ref() == Some(&id) || active_popup;
            if is_hov {
                let mr = ModernTokens::radius_px(6, mw, mb_h - self.px(4), self.scale);
                fill_rounded_rect(surf, mx, self.px(2), mw, mb_h - self.px(4), mr, pal.hover);
            }
            let (ma, md, _) = text.line_metrics(11.5, self.scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                mx + self.px(8),
                (mb_h + ma - md) / 2,
                mx + mw,
                lbl,
                11.5,
                self.scale,
                FontRole::UiRegular,
                if is_hov { pal.text } else { pal.text_dim },
            );
            self.hits.push(HitRect {
                x: mx,
                y: 0,
                w: mw,
                h: mb_h,
                id,
                enabled: true,
            });
            mx += mw + self.px(2);
        }

        // ---- 2. Segmented Pill Navigation Bar ----
        let pad_x = self.px(14);
        let rail_pad = self.px(3);
        let pill_h = nav_h - 2 * rail_pad;
        let tab_gap = self.px(4);
        let icon_sz = self.px(16);
        let bar_w = self.px(pal.tok.accent_bar_w).max(3);
        let bar_h = self.px(14).min(pill_h - self.px(10)).max(self.px(8));

        let mut tab_widths = [0i32; 4];
        for (i, t) in ClockTab::ALL.iter().enumerate() {
            let role = if self.tab == *t {
                FontRole::UiBold
            } else {
                FontRole::UiRegular
            };
            let title = t.title();
            let lw = text.measure_width(title, 12.0, self.scale, role);
            tab_widths[i] = self.px(14) + icon_sz + self.px(6) + lw + self.px(14);
        }
        let mic_sz = self.px(32);
        let mic_x = w - pad_x - mic_sz;
        let mic_y = nav_y + (nav_h - mic_sz) / 2;

        let raw_rail_w: i32 = tab_widths.iter().sum::<i32>() + 3 * tab_gap + 2 * rail_pad;
        let max_rail_w = (mic_x - pad_x - self.px(10)).max(self.px(200));
        let scale_tabs = if raw_rail_w > max_rail_w {
            (max_rail_w - 2 * rail_pad - 3 * tab_gap) as f32
                / (tab_widths.iter().sum::<i32>().max(1) as f32)
        } else {
            1.0
        };
        if scale_tabs < 0.999 {
            for tw in &mut tab_widths {
                *tw = ((*tw as f32) * scale_tabs).floor().max(self.px(48) as f32) as i32;
            }
        }
        let rail_w: i32 = tab_widths.iter().sum::<i32>() + 3 * tab_gap + 2 * rail_pad;
        let rail_x = pad_x;
        let rail_r = ModernTokens::radius_px(pal.tok.r_pill, rail_w, nav_h, self.scale);
        fill_rounded_rect(surf, rail_x, nav_y, rail_w, nav_h, rail_r, pal.card);
        stroke_rounded_rect(surf, rail_x, nav_y, rail_w, nav_h, rail_r, b1, pal.border);

        let mut tx = rail_x + rail_pad;
        let ty = nav_y + rail_pad;
        for (i, t) in ClockTab::ALL.iter().enumerate() {
            let id = HitId::Tab(*t);
            let tw = tab_widths[i];
            let selected = self.tab == *t;
            let hovered = !selected && self.hover.as_ref() == Some(&id);
            let pill_r = ModernTokens::radius_px(pal.tok.r_pill, tw, pill_h, self.scale);

            if selected {
                fill_rounded_rect(surf, tx, ty, tw, pill_h, pill_r, pal.accent_soft);
                let sel_bdr = mix_rgb(
                    pal.border,
                    pal.accent,
                    if pal.tok.is_light { 0.34 } else { 0.50 },
                );
                stroke_rounded_rect(surf, tx, ty, tw, pill_h, pill_r, b1, sel_bdr);
                // Crisp 4px accent indicator pill bar on left edge of active tab
                let bx = tx + self.px(7);
                let by = ty + (pill_h - bar_h) / 2;
                fill_rounded_rect(surf, bx, by, bar_w, bar_h, bar_w / 2, pal.accent);
            } else if hovered {
                fill_rounded_rect(surf, tx, ty, tw, pill_h, pill_r, pal.hover);
            }

            let ix = tx + if selected { self.px(14) } else { self.px(12) };
            let iy = ty + (pill_h - icon_sz) / 2;
            let icon_col = if selected {
                pal.accent
            } else if hovered {
                pal.text
            } else {
                pal.text_dim
            };
            draw::draw_tab_icon(surf, t.index(), ix, iy, icon_sz, icon_col);

            let role = if selected {
                FontRole::UiBold
            } else {
                FontRole::UiRegular
            };
            let (ta, td, _) = text.line_metrics(12.0, self.scale, role);
            let title = t.title();
            surf.draw_text(
                text,
                ix + icon_sz + self.px(6),
                ty + (pill_h + ta - td) / 2,
                tx + tw - self.px(6),
                title,
                12.0,
                self.scale,
                role,
                if selected || hovered {
                    pal.text
                } else {
                    pal.text_dim
                },
            );

            self.hits.push(HitRect {
                x: tx,
                y: ty,
                w: tw,
                h: pill_h,
                id,
                enabled: true,
            });
            tx += tw + tab_gap;
        }

        // Right-corner circular Voice Microphone pill button
        let mic_en = self.voice_available && self.gated_reason.is_none();
        let mic_hov = mic_en && self.hover.as_ref() == Some(&HitId::Mic);
        let mic_r = ModernTokens::radius_px(pal.tok.r_pill, mic_sz, mic_sz, self.scale);
        fill_rounded_rect(
            surf,
            mic_x,
            mic_y,
            mic_sz,
            mic_sz,
            mic_r,
            if mic_hov { pal.hover } else { pal.card2 },
        );
        stroke_rounded_rect(
            surf,
            mic_x,
            mic_y,
            mic_sz,
            mic_sz,
            mic_r,
            b1,
            if mic_hov { pal.border_strong } else { pal.border },
        );
        let mic_ic = self.px(16);
        draw::draw_mic_icon(
            surf,
            mic_x + (mic_sz - mic_ic) / 2,
            mic_y + (mic_sz - mic_ic) / 2,
            mic_ic,
            if mic_en { pal.text } else { pal.text_disabled },
        );
        self.hits.push(HitRect {
            x: mic_x,
            y: mic_y,
            w: mic_sz,
            h: mic_sz,
            id: HitId::Mic,
            enabled: mic_en,
        });

        // Header bottom hairline
        surf.fill_rect(0, div_y, w, b1, pal.line);

        // Optional automation-gate notice banner
        let mut page_y = div_y + b1;
        if let Some(ref why) = self.gated_reason {
            let bh = self.px(28);
            let bx = pad_x;
            let by = page_y + self.px(8);
            let bw = w - 2 * pad_x;
            let br = ModernTokens::radius_px(pal.tok.r_input, bw, bh, self.scale);
            fill_rounded_rect(surf, bx, by, bw, bh, br, pal.warning_soft);
            stroke_rounded_rect(surf, bx, by, bw, bh, br, b1, pal.ring_done);
            surf.draw_text(
                text,
                bx + self.px(10),
                text_mid_y(by, bh),
                bx + bw - self.px(10),
                why,
                11.0,
                self.scale,
                FontRole::UiRegular,
                pal.warn,
            );
            page_y = by + bh;
        }

        // ---- 3. Active Page ----
        match self.tab {
            ClockTab::Timer => self.render_timer_tab(surf, text, eng, settings, pal, now, page_y, w, h),
            ClockTab::Stopwatch => self.render_stopwatch_tab(surf, text, eng, pal, now, page_y, w, h),
            ClockTab::Focus => self.render_focus_tab(surf, text, eng, settings, pal, now, page_y, w, h),
            ClockTab::Alarm => self.render_alarm_tab(surf, text, eng, settings, pal, now, page_y, w, h),
        }

        // ---- 4. Open Popups / Menus / About Modal ----
        self.render_popup(surf, text, settings, pal, w, h);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_button(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &Palette,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        label: &str,
        id: HitId,
        style: BtnStyle,
        bold: bool,
        enabled: bool,
    ) {
        self.draw_button_with_icon(
            surf,
            text,
            pal,
            x,
            y,
            w,
            h,
            BtnIcon::None,
            label,
            id,
            style,
            bold,
            enabled,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_button_with_icon(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &Palette,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        icon: BtnIcon,
        label: &str,
        id: HitId,
        style: BtnStyle,
        bold: bool,
        enabled: bool,
    ) {
        let b1 = self.px1();
        let hov = enabled && self.hover.as_ref() == Some(&id);
        let prs = enabled && self.pressed.as_ref() == Some(&id);
        let r = ModernTokens::radius_px(pal.tok.r_pill, w, h, self.scale);

        let (bg, bdr, fg) = if !enabled {
            (
                pal.button_disabled_bg,
                pal.button_border_disabled,
                pal.text_disabled,
            )
        } else {
            match style {
                BtnStyle::Primary => {
                    let bg = if prs {
                        pal.accent_pressed
                    } else if hov {
                        pal.accent_hover
                    } else {
                        pal.accent_text_bg
                    };
                    (bg, bg, pal.accent_text)
                }
                BtnStyle::Danger => {
                    let bg = if prs {
                        mix_rgb(pal.danger, (0, 0, 0), 0.18)
                    } else if hov {
                        mix_rgb(pal.danger, (255, 255, 255), 0.12)
                    } else {
                        pal.danger
                    };
                    (bg, bg, (255, 255, 255))
                }
                BtnStyle::Preset => {
                    let bg = if prs {
                        pal.pressed
                    } else if hov {
                        pal.preset_hover
                    } else {
                        pal.preset
                    };
                    let bdr = if hov { pal.accent } else { pal.card_border };
                    (bg, bdr, pal.text)
                }
                BtnStyle::Secondary => {
                    let bg = if prs {
                        pal.pressed
                    } else if hov {
                        pal.button_hover
                    } else {
                        pal.button
                    };
                    let bdr = if hov {
                        pal.button_border_hover
                    } else {
                        pal.button_border
                    };
                    (bg, bdr, pal.text)
                }
            }
        };

        fill_rounded_rect(surf, x, y, w, h, r, bg);
        if bdr != bg {
            stroke_rounded_rect(surf, x, y, w, h, r, b1, bdr);
        }

        let role = if bold || matches!(style, BtnStyle::Primary | BtnStyle::Danger) {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let (asc, desc, _) = text.line_metrics(12.0, self.scale, role);
        let tw = if label.is_empty() {
            0
        } else {
            text.measure_width(label, 12.0, self.scale, role)
        };
        let ty = y + (h + asc - desc) / 2;

        if icon == BtnIcon::None {
            let tx = x + (w - tw) / 2;
            surf.draw_text(
                text,
                tx,
                ty,
                x + w - self.px(6),
                label,
                12.0,
                self.scale,
                role,
                fg,
            );
        } else {
            let ic_sz = self.px(12);
            let gap = if label.is_empty() { 0 } else { self.px(5) };
            let total_inner = ic_sz + gap + tw;
            let start_x = (x + (w - total_inner) / 2).max(x + self.px(6));
            let iy = y + (h - ic_sz) / 2;
            match icon {
                BtnIcon::Play => draw::draw_play_icon(surf, start_x, iy, ic_sz, fg),
                BtnIcon::Pause => draw::draw_pause_icon(surf, start_x, iy, ic_sz, fg),
                BtnIcon::Stop => draw::draw_stop_icon(surf, start_x, iy, ic_sz, fg),
                BtnIcon::Restart => draw::draw_restart_icon(surf, start_x, iy, ic_sz, fg),
                BtnIcon::Skip => draw::draw_skip_icon(surf, start_x, iy, ic_sz, fg),
                BtnIcon::Copy => draw::draw_copy_icon(surf, start_x, iy, ic_sz, fg),
                BtnIcon::Edit => draw::draw_edit_icon(surf, start_x, iy, ic_sz, fg),
                BtnIcon::None => {}
            }
            if !label.is_empty() {
                surf.draw_text(
                    text,
                    start_x + ic_sz + gap,
                    ty,
                    x + w - self.px(6),
                    label,
                    12.0,
                    self.scale,
                    role,
                    fg,
                );
            }
        }

        self.hits.push(HitRect {
            x,
            y,
            w,
            h,
            id,
            enabled,
        });
    }

    /// Draw a sleek Code C full-pill status badge with optional leading status dot.
    /// Returns the rendered badge width in physical pixels.
    #[allow(clippy::too_many_arguments)]
    fn draw_pill_badge(
        &self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        x: i32,
        y: i32,
        h: i32,
        label: &str,
        bg: Rgb,
        border_opt: Option<Rgb>,
        fg: Rgb,
        dot_opt: Option<Rgb>,
    ) -> i32 {
        let b1 = self.px1();
        let (asc, desc, _) = text.line_metrics(10.5, self.scale, FontRole::UiBold);
        let tw = text.measure_width(label, 10.5, self.scale, FontRole::UiBold);
        let dot_sz = self.px(6);
        let dot_space = if dot_opt.is_some() {
            dot_sz + self.px(5)
        } else {
            0
        };
        let pad_x = self.px(9);
        let bw = pad_x * 2 + dot_space + tw;
        let r = ModernTokens::radius_px(999, bw, h, self.scale);
        fill_rounded_rect(surf, x, y, bw, h, r, bg);
        if let Some(bdr) = border_opt {
            stroke_rounded_rect(surf, x, y, bw, h, r, b1, bdr);
        }
        if let Some(dot) = dot_opt {
            fill_rounded_rect(
                surf,
                x + pad_x,
                y + (h - dot_sz) / 2,
                dot_sz,
                dot_sz,
                dot_sz / 2,
                dot,
            );
        }
        surf.draw_text(
            text,
            x + pad_x + dot_space,
            y + (h + asc - desc) / 2,
            x + bw - self.px(4),
            label,
            10.5,
            self.scale,
            FontRole::UiBold,
            fg,
        );
        bw
    }

    /// Draw a circular full-pill Delete (`X`) icon button with danger hover highlight.
    #[allow(clippy::too_many_arguments)]
    fn draw_circle_x_button(
        &mut self,
        surf: &mut ShmSurface,
        pal: &Palette,
        x: i32,
        y: i32,
        sz: i32,
        id: HitId,
    ) {
        let b1 = self.px1();
        let hov = self.hover.as_ref() == Some(&id);
        let r = ModernTokens::radius_px(pal.tok.r_pill, sz, sz, self.scale);
        let (bg, bdr, fg) = if hov {
            (pal.danger_soft, pal.danger, pal.danger)
        } else {
            (pal.card2, pal.border, pal.text_dim)
        };
        fill_rounded_rect(surf, x, y, sz, sz, r, bg);
        stroke_rounded_rect(surf, x, y, sz, sz, r, b1, bdr);
        surf.draw_x_mark(x, y, sz, sz, self.px(7), self.px(1).max(2), fg);
        self.hits.push(HitRect {
            x,
            y,
            w: sz,
            h: sz,
            id,
            enabled: true,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text_field(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &Palette,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        value: &str,
        placeholder: &str,
        focused: bool,
        id: HitId,
    ) {
        let b1 = self.px1();
        let r = ModernTokens::radius_px(pal.tok.r_input, w, h, self.scale);
        fill_rounded_rect(surf, x, y, w, h, r, pal.field);
        stroke_rounded_rect(
            surf,
            x,
            y,
            w,
            h,
            r,
            if focused { (b1 * 2).min(self.px(2)) } else { b1 },
            if focused {
                pal.field_border_focus
            } else {
                pal.field_border
            },
        );
        let (asc, desc, _) = text.line_metrics(12.0, self.scale, FontRole::UiRegular);
        let ty = y + (h + asc - desc) / 2;
        let tx = x + self.px(10);
        let max_x = x + w - self.px(10);
        if value.is_empty() {
            surf.draw_text(
                text,
                tx,
                ty,
                max_x,
                placeholder,
                12.0,
                self.scale,
                FontRole::UiRegular,
                pal.text_faint,
            );
            if focused {
                surf.fill_rect(tx, y + self.px(6), b1.max(2), h - self.px(12), pal.accent);
            }
        } else {
            let drawn = surf.draw_text(
                text,
                tx,
                ty,
                max_x,
                value,
                12.0,
                self.scale,
                FontRole::UiRegular,
                pal.field_text,
            );
            if focused {
                let cx = (tx + drawn + self.px(1)).min(max_x);
                surf.fill_rect(cx, y + self.px(6), b1.max(2), h - self.px(12), pal.accent);
            }
        }
        self.hits.push(HitRect {
            x,
            y,
            w,
            h,
            id,
            enabled: true,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_spinbox(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &Palette,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        display: &str,
        focused: bool,
        highlight_digits: bool,
        enabled: bool,
        field_id: HitId,
        up_id: HitId,
        down_id: HitId,
    ) {
        let b1 = self.px1();
        let r = ModernTokens::radius_px(pal.tok.r_input, w, h, self.scale);
        let half_arrow = (self.px(5)).max(((10.0 * self.scale) * 0.50).round() as i32);
        let btn_w = self.px(20).max(2 * half_arrow + self.px(6));
        let field_w = (w - btn_w).max(self.px(20));

        // Rounded outer field fill
        fill_rounded_rect(surf, x, y, w, h, r, pal.field);

        // Text value (centered when highlight_digits, left-padded otherwise)
        let role = if highlight_digits {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };
        let font_sz = if highlight_digits { 13.0 } else { 12.0 };
        let (asc, desc, _) = text.line_metrics(font_sz, self.scale, role);
        let ty = y + (h + asc - desc) / 2;
        if highlight_digits {
            let tw = text.measure_width(display, font_sz, self.scale, role);
            let tx = x + (field_w - tw) / 2;
            if focused {
                let pad_x = self.px(5);
                let pad_y = self.px(4);
                let hx = (tx - pad_x).max(x + self.px(3));
                let hw = (tw + 2 * pad_x).min(field_w - self.px(6));
                let hh = h - 2 * pad_y;
                let hr = ModernTokens::radius_px(6, hw, hh, self.scale);
                fill_rounded_rect(surf, hx, y + pad_y, hw, hh, hr, pal.accent);
            }
            let fg = if !enabled {
                pal.text_disabled
            } else if focused {
                pal.accent_text
            } else {
                pal.field_text
            };
            surf.draw_text(
                text,
                tx,
                ty,
                x + field_w - self.px(2),
                display,
                font_sz,
                self.scale,
                role,
                fg,
            );
        } else {
            surf.draw_text(
                text,
                x + self.px(9),
                ty,
                x + field_w - self.px(4),
                display,
                font_sz,
                self.scale,
                role,
                if enabled {
                    pal.field_text
                } else {
                    pal.text_disabled
                },
            );
        }

        // Stacked Up / Down stepper area on right
        let bx = x + field_w;
        let up_h = h / 2;
        let dn_y = y + up_h;
        let dn_h = h - up_h;

        let up_hov = enabled && self.hover.as_ref() == Some(&up_id);
        let up_prs = enabled && self.pressed.as_ref() == Some(&up_id);
        let dn_hov = enabled && self.hover.as_ref() == Some(&down_id);
        let dn_prs = enabled && self.pressed.as_ref() == Some(&down_id);

        if up_prs || up_hov {
            let bg = if up_prs { pal.pressed } else { pal.button_hover };
            let ur = ModernTokens::radius_px(6, btn_w - self.px(2), up_h - self.px(2), self.scale);
            fill_rounded_rect(surf, bx + b1, y + b1, btn_w - 2 * b1, up_h - b1, ur, bg);
        }
        if dn_prs || dn_hov {
            let bg = if dn_prs { pal.pressed } else { pal.button_hover };
            let dr = ModernTokens::radius_px(6, btn_w - self.px(2), dn_h - self.px(2), self.scale);
            fill_rounded_rect(surf, bx + b1, dn_y, btn_w - 2 * b1, dn_h - b1, dr, bg);
        }
        let sep_col = if enabled {
            pal.border
        } else {
            pal.button_border_disabled
        };
        let arrow_col = if enabled {
            pal.text
        } else {
            pal.text_disabled
        };

        surf.fill_rect(bx, y + self.px(3), b1, h - self.px(6), sep_col);
        surf.fill_rect(bx + self.px(2), dn_y, btn_w - self.px(5), b1, sep_col);

        let arrow_h = (up_h / 2).min(half_arrow / 2 + self.px(2)).max(self.px(3));
        draw::draw_spin_triangle(surf, bx + btn_w / 2, y + up_h / 2, arrow_h, true, arrow_col);
        draw::draw_spin_triangle(surf, bx + btn_w / 2, dn_y + dn_h / 2, arrow_h, false, arrow_col);

        stroke_rounded_rect(
            surf,
            x,
            y,
            w,
            h,
            r,
            if focused { (b1 * 2).min(self.px(2)) } else { b1 },
            if focused {
                pal.field_border_focus
            } else {
                pal.field_border
            },
        );

        self.hits.push(HitRect {
            x,
            y,
            w: field_w,
            h,
            id: field_id,
            enabled,
        });
        self.hits.push(HitRect {
            x: bx,
            y,
            w: btn_w,
            h: up_h,
            id: up_id,
            enabled,
        });
        self.hits.push(HitRect {
            x: bx,
            y: dn_y,
            w: btn_w,
            h: dn_h,
            id: down_id,
            enabled,
        });
    }

    // ---- Tab 0: Timer ----

    #[allow(clippy::too_many_arguments)]
    fn render_timer_tab(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        eng: &Engine,
        settings: &Settings,
        pal: &Palette,
        now: f64,
        top_y: i32,
        w: i32,
        h: i32,
    ) {
        let pad = self.px(14);
        let gap = self.px(6);
        let card_pad = self.px(12);
        let inner_x = pad + card_pad;
        let inner_w = (w - 2 * pad - 2 * card_pad).max(self.px(160));
        let mut y = top_y + pad;

        // Precompute preset pill rows so the top control card sizes cleanly
        let preset_h = self.px(28);
        let mut preset_layout: Vec<(u64, String, i32, i32, i32)> = Vec::new();
        let mut p_x = 0i32;
        let mut p_y = 0i32;
        for &secs in &settings.presets {
            let lbl = durations::human_display(secs as f64);
            let pw = (text.measure_width(&lbl, 12.0, self.scale, FontRole::UiRegular)
                + self.px(26))
            .max(self.px(66));
            if p_x + pw > inner_w && p_x > 0 {
                p_x = 0;
                p_y += preset_h + gap;
            }
            preset_layout.push((secs, lbl, p_x, p_y, pw));
            p_x += pw + gap;
        }
        let presets_block_h = if preset_layout.is_empty() {
            0
        } else {
            p_y + preset_h + self.px(10)
        };

        let input_h = self.px(30);
        let msg_h = if self.timer_msg.is_empty() {
            0
        } else {
            let (_, _, lh) = text.line_metrics(11.5, self.scale, FontRole::UiRegular);
            lh + self.px(8)
        };
        let ctrl_h = card_pad + presets_block_h + input_h + msg_h + card_pad;
        draw_card(surf, pad, y, w - 2 * pad, ctrl_h, self.scale, &pal.tok);

        let mut cy_in = y + card_pad;
        if !preset_layout.is_empty() {
            for (secs, lbl, rx, ry, pw) in preset_layout {
                self.draw_button(
                    surf,
                    text,
                    pal,
                    inner_x + rx,
                    cy_in + ry,
                    pw,
                    preset_h,
                    &lbl,
                    HitId::Preset(secs),
                    BtnStyle::Preset,
                    false,
                    true,
                );
            }
            cy_in += presets_block_h;
        }

        // Row 2: Length + Name + Start + Save preset
        let start_lbl = i18n::tr("Start");
        let save_lbl = i18n::tr("Save preset");
        let start_w = (text.measure_width(start_lbl, 12.0, self.scale, FontRole::UiBold)
            + self.px(38))
        .max(self.px(86));
        let save_w = (text.measure_width(save_lbl, 12.0, self.scale, FontRole::UiRegular)
            + self.px(24))
        .max(self.px(100));
        let avail = (inner_w - start_w - save_w - 3 * gap).max(self.px(110));
        let len_w = (avail * 42) / 100;
        let lbl_w = avail - len_w;
        let len_val = self.timer_len_text.clone();
        let lbl_val = self.timer_label_text.clone();
        let len_ph = i18n::tr("Length: 5m, 1:30, 90s");
        let name_ph = i18n::tr("Name (optional)");
        self.draw_text_field(
            surf,
            text,
            pal,
            inner_x,
            cy_in,
            len_w,
            input_h,
            &len_val,
            len_ph,
            self.focus == FocusField::TimerLength,
            HitId::TimerLengthInput,
        );
        self.draw_text_field(
            surf,
            text,
            pal,
            inner_x + len_w + gap,
            cy_in,
            lbl_w,
            input_h,
            &lbl_val,
            name_ph,
            self.focus == FocusField::TimerLabel,
            HitId::TimerLabelInput,
        );
        self.draw_button_with_icon(
            surf,
            text,
            pal,
            inner_x + len_w + gap + lbl_w + gap,
            cy_in,
            start_w,
            input_h,
            BtnIcon::Play,
            start_lbl,
            HitId::TimerStartBtn,
            BtnStyle::Primary,
            true,
            true,
        );
        self.draw_button(
            surf,
            text,
            pal,
            inner_x + len_w + gap + lbl_w + gap + start_w + gap,
            cy_in,
            save_w,
            input_h,
            save_lbl,
            HitId::TimerSavePresetBtn,
            BtnStyle::Secondary,
            false,
            true,
        );
        cy_in += input_h;

        if !self.timer_msg.is_empty() {
            let (asc, _, _) = text.line_metrics(11.5, self.scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                inner_x,
                cy_in + self.px(6) + asc,
                inner_x + inner_w,
                &self.timer_msg,
                11.5,
                self.scale,
                FontRole::UiRegular,
                pal.warn,
            );
        }

        y += ctrl_h + self.px(12);

        if eng.timers.is_empty() {
            let empty_h = self.px(124);
            draw_card(surf, pad, y, w - 2 * pad, empty_h, self.scale, &pal.tok);
            let ic_sz = self.px(28);
            draw::draw_tab_icon(
                surf,
                0,
                (w - ic_sz) / 2,
                y + self.px(24),
                ic_sz,
                pal.text_faint,
            );
            let hint = i18n::tr("No timers yet. Pick a preset above or type a length.");
            let (asc, _, _) = text.line_metrics(12.5, self.scale, FontRole::UiRegular);
            let hw = text.measure_width(hint, 12.5, self.scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                ((w - hw) / 2).max(pad + self.px(12)),
                y + self.px(66) + asc,
                w - pad - self.px(12),
                hint,
                12.5,
                self.scale,
                FontRole::UiRegular,
                pal.note_text,
            );
            return;
        }

        let area_top = y;
        let area_bot = h - pad;
        let card_h = self.px(120);
        let card_gap = self.px(10);
        let cols: usize = if w >= self.px(1040) { 2 } else { 1 };
        let col_gap = self.px(12);
        let card_w = if cols == 2 {
            (w - 2 * pad - col_gap) / 2
        } else {
            w - 2 * pad
        };
        let row_step = card_h + card_gap;
        let num_rows = eng.timers.len().div_ceil(cols);
        let total_content = (num_rows as i32) * row_step - card_gap;
        let max_scroll = (total_content - (area_bot - area_top)).max(0);
        self.timer_scroll = self.timer_scroll.clamp(0, max_scroll);

        let ringing_ids: Vec<String> = eng
            .ringing_timers(now)
            .into_iter()
            .map(|t| t.id.clone())
            .collect();

        let ring_d = self.px(92);
        let ring_stroke = self.px(6).max(3);
        let (asc15, _, _) = text.line_metrics(15.0, self.scale, FontRole::UiBold);
        let (asc12, desc12, _) = text.line_metrics(12.0, self.scale, FontRole::UiRegular);

        let clip = ViewportClip::begin(surf, area_top, area_bot, card_h);
        let hits_from = self.hits.len();
        for (idx, t) in eng.timers.iter().enumerate() {
            let row = (idx / cols) as i32;
            let col = (idx % cols) as i32;
            let cx = pad + col * (card_w + col_gap);
            let cy = area_top + row * row_step - self.timer_scroll;
            if cy + card_h <= area_top || cy >= area_bot {
                continue;
            }

            let is_ringing = ringing_ids.iter().any(|id| id == &t.id);
            draw::draw_modern_card(
                surf,
                cx,
                cy,
                card_w,
                card_h,
                self.scale,
                &pal.tok,
                if is_ringing {
                    Some(pal.ring_done)
                } else {
                    None
                },
                is_ringing,
            );

            if is_ringing {
                self.hits.push(HitRect {
                    x: cx,
                    y: cy,
                    w: card_w,
                    h: card_h,
                    id: HitId::CardBodyRinging(t.id.clone()),
                    enabled: true,
                });
            }

            // Left smooth anti-aliased circular progress ring
            let rx = cx + self.px(14);
            let ry = cy + (card_h - ring_d) / 2;
            let left = Engine::timer_left(t, now);
            let total = t.total.max(1.0);
            let (frac, rtext, arc_col) = if t.state == TimerState::Done {
                (1.0f32, "0:00".to_string(), pal.ring_done)
            } else {
                let col = if t.state == TimerState::Running {
                    pal.accent
                } else {
                    pal.ring_paused
                };
                (
                    (1.0 - left / total) as f32,
                    durations::clock_text(left, true),
                    col,
                )
            };
            draw::draw_ring(
                surf,
                rx,
                ry,
                ring_d,
                ring_stroke,
                frac,
                pal.ring_track,
                arc_col,
            );

            let ring_pt = if rtext.len() > 5 { 16.5 } else { 19.5 };
            let (asc_r, desc_r, _) = text.line_metrics(ring_pt, self.scale, FontRole::UiBold);
            let rtw = text.measure_width(&rtext, ring_pt, self.scale, FontRole::UiBold);
            surf.draw_text(
                text,
                rx + (ring_d - rtw) / 2,
                ry + (ring_d + asc_r - desc_r) / 2,
                rx + ring_d,
                &rtext,
                ring_pt,
                self.scale,
                FontRole::UiBold,
                if is_ringing { pal.ring_done } else { pal.big_text },
            );

            // Right column
            let col_x = rx + ring_d + self.px(16);
            let col_r = cx + card_w - self.px(14);

            // Top-right circular Delete X pill button
            let rm_sz = self.px(26);
            let rm_x = col_r - rm_sz;
            let rm_y = cy + self.px(12);
            self.draw_circle_x_button(surf, pal, rm_x, rm_y, rm_sz, HitId::CardRemove(t.id.clone()));

            // Bold title
            let title_disp = if t.label == "Alarm (snoozed)" {
                i18n::tr("Alarm (snoozed)")
            } else {
                t.label.as_str()
            };
            let elided_title = text.elide_right(
                title_disp,
                (rm_x - col_x - self.px(10)).max(self.px(40)),
                15.0,
                self.scale,
                FontRole::UiBold,
            );
            surf.draw_text(
                text,
                col_x,
                cy + self.px(14) + asc15,
                rm_x - self.px(6),
                &elided_title,
                15.0,
                self.scale,
                FontRole::UiBold,
                pal.text,
            );

            // Status pill badge + muted metadata
            let badge_y = cy + self.px(44);
            let badge_h = self.px(20);
            let is_en = i18n::current_locale() == "en";
            let missed_sfx = if t.missed {
                i18n::tr(" (missed)")
            } else {
                ""
            };
            let (st_lbl, st_bg, st_fg, st_dot, meta_line) = match t.state {
                TimerState::Done if is_ringing => {
                    let at = t
                        .done_at
                        .map(|ts| engine::fmt_time_local(ts, false))
                        .unwrap_or_default();
                    let line = if is_en {
                        format!("Ended at {at}{missed_sfx}")
                    } else {
                        format!("{} {at}{missed_sfx}", i18n::tr("Ended"))
                    };
                    (
                        i18n::tr("Ringing"),
                        pal.warning_soft,
                        pal.ring_done,
                        Some(pal.ring_done),
                        line,
                    )
                }
                TimerState::Done => {
                    let at = t
                        .done_at
                        .map(|ts| engine::fmt_time_local(ts, false))
                        .unwrap_or_default();
                    let line = if is_en {
                        format!("Ended at {at}{missed_sfx}")
                    } else {
                        format!("{} {at}{missed_sfx}", i18n::tr("Ended"))
                    };
                    (
                        i18n::tr("Done"),
                        pal.card2,
                        pal.text_dim,
                        None,
                        line,
                    )
                }
                TimerState::Running => {
                    let at = t
                        .ends_at
                        .map(|ts| engine::fmt_time_local(ts, true))
                        .unwrap_or_default();
                    let line = if is_en {
                        format!("Ends at {at} · {}", durations::human(t.total))
                    } else {
                        format!("{at} · {}", durations::human_display(t.total))
                    };
                    (
                        i18n::tr("Running"),
                        pal.accent_soft,
                        pal.accent,
                        Some(pal.accent),
                        line,
                    )
                }
                TimerState::Paused => (
                    i18n::tr("Paused"),
                    pal.card2,
                    pal.text_dim,
                    Some(pal.ring_paused),
                    durations::human_display(t.total),
                ),
                TimerState::Idle => (
                    i18n::tr("Ready"),
                    pal.card2,
                    pal.text_dim,
                    None,
                    durations::human_display(t.total),
                ),
            };
            let bw = self.draw_pill_badge(
                surf,
                text,
                col_x,
                badge_y,
                badge_h,
                st_lbl,
                st_bg,
                None,
                st_fg,
                st_dot,
            );
            surf.draw_text(
                text,
                col_x + bw + self.px(8),
                badge_y + (badge_h + asc12 - desc12) / 2,
                col_r,
                &meta_line,
                12.0,
                self.scale,
                FontRole::UiRegular,
                pal.note_text,
            );

            // FIXED-POSITION ACTION SLOTS (NEVER jump or swap across states!)
            let (s0, s1, s2, slot3_x) = self.timer_card_slots(cx, cy, card_h);
            let by = s0.y;
            let btn_h = s0.h;

            let (main_icon, main_key, main_style) = if is_ringing {
                (BtnIcon::Stop, "Stop", BtnStyle::Danger)
            } else {
                match t.state {
                    TimerState::Running => (BtnIcon::Pause, "Pause", BtnStyle::Primary),
                    TimerState::Paused => (BtnIcon::Play, "Resume", BtnStyle::Primary),
                    TimerState::Idle => (BtnIcon::Play, "Start", BtnStyle::Primary),
                    TimerState::Done => (BtnIcon::Play, "Start", BtnStyle::Primary),
                }
            };
            let main_lbl = i18n::tr(main_key);
            self.draw_button_with_icon(
                surf,
                text,
                pal,
                s0.x,
                by,
                s0.w,
                btn_h,
                main_icon,
                main_lbl,
                HitId::CardMain(t.id.clone()),
                main_style,
                true,
                true,
            );

            // Slot 1: Restart (Running / Ringing) or Reset (Paused / Done / Idle-disabled)
            let (rst_key, rst_id, rst_en) = match t.state {
                TimerState::Idle => ("Reset", HitId::CardReset(t.id.clone()), false),
                TimerState::Running => ("Restart", HitId::CardRestart(t.id.clone()), true),
                TimerState::Paused => ("Reset", HitId::CardReset(t.id.clone()), true),
                TimerState::Done if is_ringing => {
                    ("Restart", HitId::CardRestart(t.id.clone()), true)
                }
                TimerState::Done => ("Reset", HitId::CardReset(t.id.clone()), true),
            };
            let rst_lbl = i18n::tr(rst_key);
            self.draw_button_with_icon(
                surf,
                text,
                pal,
                s1.x,
                by,
                s1.w,
                btn_h,
                BtnIcon::Restart,
                rst_lbl,
                rst_id,
                BtnStyle::Secondary,
                false,
                rst_en,
            );

            // Slot 2: +1 min (always fixed!)
            let plus1_lbl = i18n::tr("+1 min");
            self.draw_button(
                surf,
                text,
                pal,
                s2.x,
                by,
                s2.w,
                btn_h,
                plus1_lbl,
                HitId::CardPlus(t.id.clone()),
                BtnStyle::Secondary,
                false,
                true,
            );

            // Slot 3: Snooze N min (rightmost slot, visible when Done/Ringing)
            if t.state == TimerState::Done {
                let snz_lbl = if is_en {
                    format!("Snooze {}m", settings.snooze_minutes)
                } else {
                    format!("+{} {}", settings.snooze_minutes, durations::min_unit())
                };
                let avail_snz = col_r - slot3_x;
                if avail_snz >= self.px(64) {
                    let snz_w = (text.measure_width(&snz_lbl, 12.0, self.scale, FontRole::UiRegular)
                        + self.px(22))
                    .min(avail_snz)
                    .max(self.px(74));
                    self.draw_button(
                        surf,
                        text,
                        pal,
                        slot3_x,
                        by,
                        snz_w,
                        btn_h,
                        &snz_lbl,
                        HitId::CardSnooze(t.id.clone()),
                        BtnStyle::Secondary,
                        false,
                        true,
                    );
                }
            }
        }

        clip.end(surf);
        self.clip_hits_since(hits_from, area_top, area_bot);

        // Clean bottom margin mask
        if area_bot < h {
            surf.fill_rect(0, area_bot, w, h - area_bot, pal.window);
        }
        let area_h = (area_bot - area_top).max(1);
        let sb_w = self.px(6).max(4);
        self.active_sb = VScrollbar::compute(
            w - sb_w - self.px(4),
            area_top,
            sb_w,
            area_h,
            area_h,
            total_content,
            self.timer_scroll,
            self.px(24),
            (14.0 * self.scale).round() as i32,
        );
        if let Some(sb) = self.active_sb {
            self.draw_vscrollbar(surf, pal, sb);
        }
    }

    // ---- Tab 1: Stopwatch ----

    #[allow(clippy::too_many_arguments)]
    fn render_stopwatch_tab(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        eng: &Engine,
        pal: &Palette,
        now: f64,
        top_y: i32,
        w: i32,
        h: i32,
    ) {
        let pad = self.px(14);
        let b1 = self.px1();
        let card_w = w - 2 * pad;

        // ---- Hero Elevated Card ----
        let hero_y = top_y + pad;
        let hero_h = self.px(174);
        draw_card(surf, pad, hero_y, card_w, hero_h, self.scale, &pal.tok);

        let sw = &eng.stopwatch;
        let (st_key, st_bg, st_fg, st_dot) = if sw.running {
            ("Running", pal.success_soft, pal.best, Some(pal.break_col))
        } else if sw.base > 0.0 {
            ("Paused", pal.warning_soft, pal.ring_done, Some(pal.ring_done))
        } else {
            ("Ready", pal.card2, pal.text_dim, Some(pal.text_faint))
        };
        let st_lbl = i18n::tr(st_key);
        let badge_h = self.px(22);
        let est_w = text.measure_width(st_lbl, 10.5, self.scale, FontRole::UiBold)
            + self.px(29);
        self.draw_pill_badge(
            surf,
            text,
            (w - est_w) / 2,
            hero_y + self.px(16),
            badge_h,
            st_lbl,
            st_bg,
            None,
            st_fg,
            st_dot,
        );

        let big = durations::stopwatch_text(eng.sw_elapsed(now));
        let big_pt = if big.len() > 8 { 42.0 } else { 50.0 };
        let (asc_big, _desc_big, _lh_big) = text.line_metrics(big_pt, self.scale, FontRole::UiBold);
        let bw = text.measure_width(&big, big_pt, self.scale, FontRole::UiBold);
        let big_y = hero_y + self.px(48);
        surf.draw_text(
            text,
            (w - bw) / 2,
            big_y + asc_big,
            w - pad - self.px(10),
            &big,
            big_pt,
            self.scale,
            FontRole::UiBold,
            pal.big_text,
        );

        // 4 Fixed-slot full-pill buttons: [Start/Pause/Resume] [Lap] [Reset] [Copy laps]
        let btn_h = self.px(32);
        let btn_y = hero_y + hero_h - self.px(18) - btn_h;
        let gap = self.px(8);
        let go_max_w = ["Pause", "Resume", "Start"]
            .iter()
            .map(|k| text.measure_width(i18n::tr(k), 12.0, self.scale, FontRole::UiBold))
            .max()
            .unwrap_or(0)
            + self.px(38);
        let lap_lbl = i18n::tr("Lap");
        let rst_lbl = i18n::tr("Reset");
        let copy_lbl = i18n::tr("Copy laps");
        let mut w_go = go_max_w.max(self.px(102));
        let mut w_lap = (text.measure_width(lap_lbl, 12.0, self.scale, FontRole::UiRegular) + self.px(26)).max(self.px(80));
        let mut w_rst = (text.measure_width(rst_lbl, 12.0, self.scale, FontRole::UiRegular) + self.px(38)).max(self.px(92));
        let mut w_copy = (text.measure_width(copy_lbl, 12.0, self.scale, FontRole::UiRegular) + self.px(38)).max(self.px(114));
        let raw_total = w_go + w_lap + w_rst + w_copy + 3 * gap;
        let max_btn_row = (card_w - self.px(20)).max(self.px(240));
        if raw_total > max_btn_row {
            let sum_b = (w_go + w_lap + w_rst + w_copy).max(1) as f32;
            let avail_b = (max_btn_row - 3 * gap).max(self.px(160)) as f32;
            let f = avail_b / sum_b;
            w_go = ((w_go as f32) * f).floor() as i32;
            w_lap = ((w_lap as f32) * f).floor() as i32;
            w_rst = ((w_rst as f32) * f).floor() as i32;
            w_copy = (max_btn_row - 3 * gap - w_go - w_lap - w_rst).max(self.px(40));
        }
        let total_w = w_go + gap + w_lap + gap + w_rst + gap + w_copy;
        let bx0 = (w - total_w) / 2;

        let (go_icon, go_key) = if sw.running {
            (BtnIcon::Pause, "Pause")
        } else if sw.base > 0.0 {
            (BtnIcon::Play, "Resume")
        } else {
            (BtnIcon::Play, "Start")
        };
        let go_lbl = i18n::tr(go_key);
        let lap_en = sw.running;
        let rst_en = sw.running || sw.base > 0.0 || !sw.laps.is_empty();
        let copy_en = !sw.laps.is_empty();

        self.draw_button_with_icon(
            surf,
            text,
            pal,
            bx0,
            btn_y,
            w_go,
            btn_h,
            go_icon,
            go_lbl,
            HitId::SwGo,
            BtnStyle::Primary,
            true,
            true,
        );
        self.draw_button(
            surf,
            text,
            pal,
            bx0 + w_go + gap,
            btn_y,
            w_lap,
            btn_h,
            lap_lbl,
            HitId::SwLap,
            BtnStyle::Secondary,
            false,
            lap_en,
        );
        self.draw_button_with_icon(
            surf,
            text,
            pal,
            bx0 + w_go + gap + w_lap + gap,
            btn_y,
            w_rst,
            btn_h,
            BtnIcon::Restart,
            rst_lbl,
            HitId::SwReset,
            BtnStyle::Secondary,
            false,
            rst_en,
        );
        self.draw_button_with_icon(
            surf,
            text,
            pal,
            bx0 + w_go + gap + w_lap + gap + w_rst + gap,
            btn_y,
            w_copy,
            btn_h,
            BtnIcon::Copy,
            copy_lbl,
            HitId::SwCopy,
            BtnStyle::Secondary,
            false,
            copy_en,
        );

        // ---- Scrollable Lap-Splits Table Card ----
        let list_x = pad;
        let list_y = hero_y + hero_h + self.px(12);
        let list_w = card_w;
        let list_h = (h - pad - list_y).max(self.px(90));
        draw_card(surf, list_x, list_y, list_w, list_h, self.scale, &pal.tok);

        let card_r = ModernTokens::radius_px(pal.tok.r_card, list_w, list_h, self.scale);
        let hdr_h = self.px(32);
        // Subtle elevated header strip inside the top of the lap card
        let hdr_r = card_r.saturating_sub(b1).max(0);
        fill_rounded_rect(
            surf,
            list_x + b1,
            list_y + b1,
            list_w - 2 * b1,
            hdr_h,
            hdr_r,
            pal.card2,
        );
        if hdr_h > hdr_r {
            surf.fill_rect(
                list_x + b1,
                list_y + b1 + hdr_r,
                list_w - 2 * b1,
                hdr_h - hdr_r,
                pal.card2,
            );
        }
        // Re-apply dark top specular hairline over header strip
        if !pal.tok.is_light && list_w > card_r * 2 + 4 {
            let spec = mix_rgb(pal.card2, (255, 255, 255), 0.12);
            surf.fill_rect(list_x + card_r, list_y + b1, list_w - card_r * 2, b1, spec);
        }
        surf.fill_rect(list_x + b1, list_y + hdr_h, list_w - 2 * b1, b1, pal.line);

        let (asc11, desc11, _) = text.line_metrics(11.5, self.scale, FontRole::UiBold);
        let (asc12, desc12, _) = text.line_metrics(12.5, self.scale, FontRole::UiRegular);
        let col0 = list_x + self.px(16);
        let col1 = list_x + (list_w * 34) / 100;
        let col2 = list_x + (list_w * 66) / 100;
        let hdr_ty = list_y + (hdr_h + asc11 - desc11) / 2;
        let col_lap_lbl = i18n::tr("Lap");
        let col_split_lbl = i18n::tr("Split time");
        let col_tot_lbl = i18n::tr("Total");
        surf.draw_text(
            text,
            col0,
            hdr_ty,
            col1 - self.px(6),
            col_lap_lbl,
            11.5,
            self.scale,
            FontRole::UiBold,
            pal.text_dim,
        );
        surf.draw_text(
            text,
            col1,
            hdr_ty,
            col2 - self.px(6),
            col_split_lbl,
            11.5,
            self.scale,
            FontRole::UiBold,
            pal.text_dim,
        );
        surf.draw_text(
            text,
            col2,
            hdr_ty,
            list_x + list_w - self.px(12),
            col_tot_lbl,
            11.5,
            self.scale,
            FontRole::UiBold,
            pal.text_dim,
        );

        let (rows, best, worst) = eng.sw_laps();
        let row_h = self.px(28);
        let body_top = list_y + hdr_h + b1;
        let body_bot = list_y + list_h - self.px(6);

        if rows.is_empty() {
            let empty_msg = i18n::tr("Press Lap while running to record split times.");
            let ew = text.measure_width(empty_msg, 12.0, self.scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                (list_x + (list_w - ew) / 2).max(list_x + self.px(12)),
                body_top + ((body_bot - body_top) + asc12 - desc12) / 2,
                list_x + list_w - self.px(12),
                empty_msg,
                12.0,
                self.scale,
                FontRole::UiRegular,
                pal.note_text,
            );
            return;
        }

        let total_laps_h = (rows.len() as i32) * row_h;
        let body_h = (body_bot - body_top).max(1);
        let max_scroll = (total_laps_h - body_h).max(0);
        self.sw_scroll = self.sw_scroll.clamp(0, max_scroll);

        let mut ry = body_top - self.sw_scroll;
        let clip = ViewportClip::begin(surf, body_top, body_bot, row_h);
        for (idx, (n, lp, tot)) in rows.into_iter().rev().enumerate() {
            if ry + row_h > body_top && ry < body_bot {
                if idx > 0 {
                    surf.fill_rect(
                        list_x + self.px(12),
                        ry,
                        list_w - self.px(24),
                        b1,
                        mix_rgb(pal.card, pal.border, 0.55),
                    );
                }
                let rty = ry + (row_h + asc12 - desc12) / 2;
                let num_txt = format!("#{n}");
                let nw = surf.draw_text(
                    text,
                    col0,
                    rty,
                    col1 - self.px(8),
                    &num_txt,
                    12.5,
                    self.scale,
                    FontRole::UiBold,
                    pal.text,
                );
                let lap_col = if best == Some(n) {
                    let best_lbl = i18n::tr("Best");
                    self.draw_pill_badge(
                        surf,
                        text,
                        col0 + nw + self.px(8),
                        ry + (row_h - self.px(18)) / 2,
                        self.px(18),
                        best_lbl,
                        pal.success_soft,
                        None,
                        pal.best,
                        None,
                    );
                    pal.best
                } else if worst == Some(n) {
                    let worst_lbl = i18n::tr("Worst");
                    self.draw_pill_badge(
                        surf,
                        text,
                        col0 + nw + self.px(8),
                        ry + (row_h - self.px(18)) / 2,
                        self.px(18),
                        worst_lbl,
                        pal.danger_soft,
                        None,
                        pal.worst,
                        None,
                    );
                    pal.worst
                } else {
                    pal.text
                };
                surf.draw_text(
                    text,
                    col1,
                    rty,
                    col2 - self.px(6),
                    &durations::stopwatch_text(lp),
                    12.5,
                    self.scale,
                    FontRole::UiBold,
                    lap_col,
                );
                surf.draw_text(
                    text,
                    col2,
                    rty,
                    list_x + list_w - self.px(12),
                    &durations::stopwatch_text(tot),
                    12.5,
                    self.scale,
                    FontRole::UiRegular,
                    pal.note_text,
                );
            }
            ry += row_h;
        }
        clip.end(surf);
        let sb_w = self.px(5).max(4);
        self.active_sb = VScrollbar::compute(
            list_x + list_w - sb_w - self.px(4),
            body_top,
            sb_w,
            body_h,
            body_h,
            total_laps_h,
            self.sw_scroll,
            self.px(24),
            (14.0 * self.scale).round() as i32,
        );
        if let Some(sb) = self.active_sb {
            self.draw_vscrollbar(surf, pal, sb);
        }
    }

    // ---- Tab 2: Focus ----

    #[allow(clippy::too_many_arguments)]
    fn render_focus_tab(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        eng: &Engine,
        settings: &Settings,
        pal: &Palette,
        now: f64,
        top_y: i32,
        w: i32,
        h: i32,
    ) {
        let pad = self.px(14);
        let col_gap = self.px(14);
        let b1 = self.px1();
        let inner_w = w - 2 * pad - col_gap;
        let left_w = (inner_w * 53) / 100;
        let right_x = pad + left_w + col_gap;
        let right_w = w - pad - right_x;
        let card_y = top_y + pad;
        // Never taller than the window: at the minimum window height the whole tab
        // (including Start / Skip / Reset) must stay on screen.
        let card_h = (h - card_y - pad).min(self.px(440)).max(self.px(200));
        let tight = card_h < self.px(356);
        let gap_v = if tight { self.px(8) } else { self.px(12) };

        // ---- Left Hero Card ----
        draw_card(surf, pad, card_y, left_w, card_h, self.scale, &pal.tok);
        let left_cx = pad + left_w / 2;

        let f = &eng.focus;
        let rbl = settings.rounds_before_long.max(1) as u32;
        let is_break = matches!(f.phase, FocusPhase::Short | FocusPhase::Long);
        let is_en = i18n::current_locale() == "en";
        let (frac, rtext, sub, arc_col, phase_line, badge_lbl, badge_bg, badge_fg, badge_dot) =
            if f.state == FocusRunState::Idle {
                let total = Engine::phase_length(FocusPhase::Focus, settings);
                let line = if is_en {
                    format!("Focus · {rbl} rounds before long break")
                } else {
                    format!("{} · {}: {rbl}", i18n::tr("Focus"), i18n::tr("Rounds before long"))
                };
                (
                    0.0f32,
                    durations::clock_text(total, true),
                    i18n::tr("Ready"),
                    pal.accent,
                    line,
                    i18n::tr("Ready"),
                    pal.accent_soft,
                    pal.accent,
                    Some(pal.accent),
                )
            } else {
                let left = eng.focus_left(now);
                let total = f.total.max(1.0);
                let col = if f.state != FocusRunState::Running {
                    pal.ring_paused
                } else if is_break {
                    pal.break_col
                } else {
                    pal.accent
                };
                let sub = match f.state {
                    FocusRunState::Running => "",
                    FocusRunState::Paused => i18n::tr("Paused"),
                    FocusRunState::Waiting => i18n::tr("Next up"),
                    FocusRunState::Idle => i18n::tr("Ready"),
                };
                let round_in_cycle = (f.round.saturating_sub(1)) % rbl + 1;
                let (bl, bbg, bfg, bdot) = if is_break {
                    (
                        f.phase.localized_name(),
                        pal.success_soft,
                        pal.best,
                        Some(pal.break_col),
                    )
                } else if f.state == FocusRunState::Paused {
                    (i18n::tr("Paused"), pal.warning_soft, pal.ring_done, Some(pal.ring_done))
                } else {
                    (i18n::tr("Focus"), pal.accent_soft, pal.accent, Some(pal.accent))
                };
                let pname = f.phase.localized_name();
                let line = if is_en {
                    format!("{pname} · round {round_in_cycle} of {rbl}")
                } else {
                    format!("{pname} · {round_in_cycle}/{rbl}")
                };
                (
                    (1.0 - left / total) as f32,
                    durations::clock_text(left, true),
                    sub,
                    col,
                    line,
                    bl,
                    bbg,
                    bfg,
                    bdot,
                )
            };

        let badge_h = self.px(22);
        let badge_est =
            text.measure_width(badge_lbl, 10.5, self.scale, FontRole::UiBold) + self.px(29);
        self.draw_pill_badge(
            surf,
            text,
            left_cx - badge_est / 2,
            card_y + self.px(14),
            badge_h,
            badge_lbl,
            badge_bg,
            None,
            badge_fg,
            badge_dot,
        );

        // Smooth anti-aliased progress ring with rounded caps; it shrinks to leave room for
        // the round dots, phase line, buttons and today counter below it.
        let (_, _, lh13_est) = text.line_metrics(13.0, self.scale, FontRole::UiBold);
        let (_, _, lh12_est) = text.line_metrics(12.0, self.scale, FontRole::UiRegular);
        let below_ring = gap_v
            + self.px(8)
            + self.px(8)
            + lh13_est
            + gap_v
            + self.px(30)
            + gap_v
            + lh12_est
            + self.px(10);
        let ring_top = if tight { self.px(40) } else { self.px(44) };
        let ring_d = self
            .px(196)
            .min(left_w - self.px(40))
            .min(card_h - ring_top - below_ring)
            .max(self.px(90));
        let ring_x = left_cx - ring_d / 2;
        let ring_y = card_y + ring_top;
        let big_pt = (36.0 * ring_d as f32 / self.px(196) as f32).clamp(22.0, 36.0);
        let ring_stroke = self.px(7).max(3);
        draw::draw_ring(
            surf,
            ring_x,
            ring_y,
            ring_d,
            ring_stroke,
            frac,
            pal.ring_track,
            arc_col,
        );

        let (asc36, desc36, lh36) = text.line_metrics(big_pt, self.scale, FontRole::UiBold);
        let rtw = text.measure_width(&rtext, big_pt, self.scale, FontRole::UiBold);
        let y_shift = if sub.is_empty() { 0 } else { -lh36 / 4 };
        surf.draw_text(
            text,
            ring_x + (ring_d - rtw) / 2,
            ring_y + (ring_d + asc36 - desc36) / 2 + y_shift,
            ring_x + ring_d,
            &rtext,
            big_pt,
            self.scale,
            FontRole::UiBold,
            pal.big_text,
        );
        if !sub.is_empty() {
            let (asc11, desc11, _) = text.line_metrics(11.5, self.scale, FontRole::UiRegular);
            let sw = text.measure_width(sub, 11.5, self.scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                ring_x + (ring_d - sw) / 2,
                ring_y + (ring_d * 68) / 100 + (asc11 - desc11) / 2,
                ring_x + ring_d,
                sub,
                11.5,
                self.scale,
                FontRole::UiRegular,
                pal.note_text,
            );
        }

        // Round progress dots + phase subtitle
        let dot_y = ring_y + ring_d + gap_v;
        let dot_sz = self.px(8);
        let dot_gap = self.px(6);
        let vis_dots = rbl.min(12) as i32;
        let dots_w = vis_dots * dot_sz + (vis_dots - 1).max(0) * dot_gap;
        let mut dx = left_cx - dots_w / 2;
        let active_round = if f.state == FocusRunState::Idle {
            0
        } else {
            (f.round.saturating_sub(1)) % rbl + 1
        };
        for r_i in 1..=vis_dots as u32 {
            let col = if r_i < active_round {
                pal.break_col
            } else if r_i == active_round {
                pal.accent
            } else {
                pal.card2
            };
            fill_rounded_rect(surf, dx, dot_y, dot_sz, dot_sz, dot_sz / 2, col);
            if r_i > active_round {
                stroke_rounded_rect(surf, dx, dot_y, dot_sz, dot_sz, dot_sz / 2, b1, pal.border);
            }
            dx += dot_sz + dot_gap;
        }

        let (asc13, _, lh13) = text.line_metrics(13.0, self.scale, FontRole::UiBold);
        let phase_y = dot_y + dot_sz + self.px(8);
        let elided_phase = text.elide_right(
            &phase_line,
            left_w - self.px(24),
            13.0,
            self.scale,
            FontRole::UiBold,
        );
        let pw = text.measure_width(&elided_phase, 13.0, self.scale, FontRole::UiBold);
        surf.draw_text(
            text,
            left_cx - pw / 2,
            phase_y + asc13,
            pad + left_w - self.px(10),
            &elided_phase,
            13.0,
            self.scale,
            FontRole::UiBold,
            pal.text,
        );

        // 3 equal fixed-slot full-pill buttons: [Start/Pause/Resume] [Skip] [Reset]
        let btn_pad = self.px(14);
        let btn_y = phase_y + lh13 + gap_v;
        let btn_h = self.px(30);
        let bgap = self.px(6);
        let btn_area_w = left_w - 2 * btn_pad;
        let bw = (btn_area_w - 2 * bgap) / 3;
        let (main_icon, main_lbl) = match f.state {
            FocusRunState::Running => (BtnIcon::Pause, i18n::tr("Pause")),
            FocusRunState::Paused => (BtnIcon::Play, i18n::tr("Resume")),
            FocusRunState::Idle => (BtnIcon::Play, i18n::tr("Start")),
            FocusRunState::Waiting => (
                BtnIcon::Play,
                if f.phase == FocusPhase::Focus {
                    i18n::tr("Focus")
                } else {
                    i18n::tr("Break")
                },
            ),
        };
        let active = f.state != FocusRunState::Idle;
        let skip_lbl = i18n::tr("Skip");
        let reset_lbl = i18n::tr("Reset");
        self.draw_button_with_icon(
            surf,
            text,
            pal,
            pad + btn_pad,
            btn_y,
            bw,
            btn_h,
            main_icon,
            main_lbl,
            HitId::FocusMain,
            BtnStyle::Primary,
            true,
            true,
        );
        self.draw_button_with_icon(
            surf,
            text,
            pal,
            pad + btn_pad + bw + bgap,
            btn_y,
            bw,
            btn_h,
            BtnIcon::Skip,
            skip_lbl,
            HitId::FocusSkip,
            BtnStyle::Secondary,
            false,
            active,
        );
        self.draw_button_with_icon(
            surf,
            text,
            pal,
            pad + btn_pad + 2 * (bw + bgap),
            btn_y,
            btn_area_w - 2 * (bw + bgap),
            btn_h,
            BtnIcon::Restart,
            reset_lbl,
            HitId::FocusStop,
            BtnStyle::Secondary,
            false,
            active,
        );

        // Today counter pill
        let n = eng.today_count(now);
        let today_txt = if is_en {
            format!("Today: {n} focus round{}", if n == 1 { "" } else { "s" })
        } else {
            format!("{}: {n}", i18n::tr("Today"))
        };
        let (asc12, desc12, _) = text.line_metrics(12.0, self.scale, FontRole::UiRegular);
        let tw = text.measure_width(&today_txt, 12.0, self.scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            left_cx - tw / 2,
            btn_y + btn_h + gap_v + asc12,
            pad + left_w - self.px(10),
            &today_txt,
            12.0,
            self.scale,
            FontRole::UiRegular,
            pal.note_text,
        );

        // ---- Right Settings Card ----
        draw_card(surf, right_x, card_y, right_w, card_h, self.scale, &pal.tok);
        let rp = self.px(14);
        let rx0 = right_x + rp;
        let rw_in = right_w - 2 * rp;

        let (asc14, _, lh14) = text.line_metrics(14.0, self.scale, FontRole::UiBold);
        let mut sy = card_y + rp;
        let sess_hdr = i18n::tr("Session lengths");
        surf.draw_text(
            text,
            rx0,
            sy + asc14,
            rx0 + rw_in,
            sess_hdr,
            14.0,
            self.scale,
            FontRole::UiBold,
            pal.text,
        );
        sy += lh14 + if tight { self.px(8) } else { self.px(14) };

        let spin_rows: [(&str, i64); 4] = [
            ("Focus (min)", settings.focus_minutes),
            ("Short break (min)", settings.short_break_minutes),
            ("Long break (min)", settings.long_break_minutes),
            ("Rounds before long", settings.rounds_before_long),
        ];
        let spin_w = self.px(78);
        let spin_h = if tight { self.px(26) } else { self.px(30) };
        let spin_step = spin_h + if tight { self.px(4) } else { self.px(10) };
        let spin_x = rx0 + rw_in - spin_w;
        for (idx, (lbl_key, val)) in spin_rows.iter().enumerate() {
            let lbl = i18n::tr(lbl_key);
            let elided_lbl = text.elide_right(
                lbl,
                (spin_x - rx0 - self.px(8)).max(self.px(40)),
                12.0,
                self.scale,
                FontRole::UiRegular,
            );
            surf.draw_text(
                text,
                rx0,
                sy + (spin_h + asc12 - desc12) / 2,
                spin_x - self.px(6),
                &elided_lbl,
                12.0,
                self.scale,
                FontRole::UiRegular,
                pal.text,
            );
            let val_s = format!("{val}");
            self.draw_spinbox(
                surf,
                text,
                pal,
                spin_x,
                sy,
                spin_w,
                spin_h,
                &val_s,
                self.focus == FocusField::FocusSpin(idx),
                false,
                true,
                HitId::FocusSpinField(idx),
                HitId::FocusSpinUp(idx),
                HitId::FocusSpinDown(idx),
            );
            sy += spin_step;
        }

        // Hairline divider before toggles
        sy += if tight { self.px(2) } else { self.px(4) };
        surf.fill_rect(rx0, sy, rw_in, b1, pal.line);
        sy += if tight { self.px(8) } else { self.px(14) };

        let auto_lbl = i18n::tr("Auto-start next phase");
        self.draw_toggle_row(
            surf,
            text,
            pal,
            rx0,
            sy,
            rw_in,
            auto_lbl,
            settings.focus_auto_start,
            true,
            HitId::FocusAutoCheck,
        );
        sy += if tight { self.px(28) } else { self.px(32) };
        let dnd_en = self.dnd_available || settings.focus_dnd;
        let dnd_lbl = i18n::tr("Do not disturb");
        self.draw_toggle_row(
            surf,
            text,
            pal,
            rx0,
            sy,
            rw_in,
            dnd_lbl,
            settings.focus_dnd,
            dnd_en,
            HitId::FocusDndCheck,
        );
        if !self.dnd_available {
            sy += if tight { self.px(24) } else { self.px(30) };
            let nc_msg = i18n::tr("Notification Center is not installed.");
            let elided_nc = text.elide_right(nc_msg, rw_in, 11.0, self.scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                rx0,
                sy + asc12,
                rx0 + rw_in,
                &elided_nc,
                11.0,
                self.scale,
                FontRole::UiRegular,
                pal.note_text,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_toggle_row(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &Palette,
        x: i32,
        y: i32,
        w: i32,
        label: &str,
        checked: bool,
        enabled: bool,
        id: HitId,
    ) {
        let row_h = self.px(26);
        let sw_w = self.px(38);
        let sw_h = self.px(20);
        let sw_x = x + w - sw_w;
        let sw_y = y + (row_h - sw_h) / 2;

        if enabled && self.hover.as_ref() == Some(&id) {
            let hr = ModernTokens::radius_px(8, w + self.px(8), row_h, self.scale);
            fill_rounded_rect(surf, x - self.px(4), y, w + self.px(8), row_h, hr, pal.hover);
        }

        let (asc12, desc12, _) = text.line_metrics(12.0, self.scale, FontRole::UiRegular);
        let elided = text.elide_right(
            label,
            (sw_x - x - self.px(8)).max(self.px(40)),
            12.0,
            self.scale,
            FontRole::UiRegular,
        );
        surf.draw_text(
            text,
            x,
            y + (row_h + asc12 - desc12) / 2,
            sw_x - self.px(6),
            &elided,
            12.0,
            self.scale,
            FontRole::UiRegular,
            if enabled {
                pal.text
            } else {
                pal.text_disabled
            },
        );

        if enabled {
            draw_toggle_switch(surf, sw_x, sw_y, sw_w, sw_h, checked, &pal.tok);
        } else {
            let r = sw_h / 2;
            fill_rounded_rect(surf, sw_x, sw_y, sw_w, sw_h, r, pal.button_disabled_bg);
            stroke_rounded_rect(
                surf,
                sw_x,
                sw_y,
                sw_w,
                sw_h,
                r,
                self.px1(),
                pal.button_border_disabled,
            );
            let pad = (sw_h / 8).max(2);
            let knob = (sw_h - pad * 2).max(4);
            fill_rounded_rect(
                surf,
                sw_x + pad,
                sw_y + pad,
                knob,
                knob,
                knob / 2,
                pal.text_disabled,
            );
        }

        self.hits.push(HitRect {
            x,
            y,
            w,
            h: row_h,
            id,
            enabled,
        });
    }

    // ---- Tab 3: Alarm ----

    #[allow(clippy::too_many_arguments)]
    fn render_alarm_tab(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        eng: &mut Engine,
        settings: &Settings,
        pal: &Palette,
        now: f64,
        top_y: i32,
        w: i32,
        h: i32,
    ) {
        let pad = self.px(14);
        let gap = self.px(6);
        let b1 = self.px1();
        let (asc12, desc12, _) = text.line_metrics(12.0, self.scale, FontRole::UiRegular);
        let (asc14, desc14, _) = text.line_metrics(14.0, self.scale, FontRole::UiBold);
        let mut y = top_y + pad;

        // ---- Top Alarm Editor Card (Create New OR Edit Existing Alarm in-place!) ----
        let is_editing = self.editing_alarm_id.is_some();
        let ed_pad = self.px(12);
        let ed_hdr_h = if is_editing { self.px(18) } else { 0 };
        let row1_h = self.px(32);
        let row2_h = self.px(26);
        let ed_w = w - 2 * pad;
        let (presets_on_own_row, preset_widths) = self.alarm_preset_layout_measured(w, text);
        let ed_h = ed_pad
            + ed_hdr_h
            + (if is_editing { self.px(6) } else { 0 })
            + row1_h
            + self.px(10)
            + row2_h
            + (if presets_on_own_row { self.px(8) + row2_h } else { 0 })
            + ed_pad;
        draw::draw_modern_card(
            surf,
            pad,
            y,
            ed_w,
            ed_h,
            self.scale,
            &pal.tok,
            if is_editing { Some(pal.accent) } else { None },
            is_editing,
        );

        let mut ey = y + ed_pad;
        let ex0 = pad + ed_pad;
        let ex_end = pad + ed_w - ed_pad;

        if is_editing {
            let edit_banner = i18n::tr("Editing alarm — adjust HH:MM, name or repeat days, then click Save (Esc cancels)");
            let elided_banner = text.elide_right(edit_banner, ex_end - ex0, 11.0, self.scale, FontRole::UiBold);
            surf.draw_text(
                text,
                ex0,
                ey + (ed_hdr_h + asc12 - desc12) / 2,
                ex_end,
                &elided_banner,
                11.0,
                self.scale,
                FontRole::UiBold,
                pal.accent,
            );
            ey += ed_hdr_h + self.px(6);
        }

        // Row 1: [ HH ▲▼ ] : [ MM ▲▼ ]  [ Name (optional) ]  [ Add alarm ] (or [ Save ] [ Cancel ])
        let spin_w = self.px(64);
        let colon_w = self.px(12);
        let hr_str = format!("{:02}", self.alarm_hour);
        let mn_str = format!("{:02}", self.alarm_min);

        self.draw_spinbox(
            surf,
            text,
            pal,
            ex0,
            ey,
            spin_w,
            row1_h,
            &hr_str,
            self.focus == FocusField::AlarmTimeHour,
            true,
            true,
            HitId::AlarmHourField,
            HitId::AlarmHourUp,
            HitId::AlarmHourDown,
        );

        let col_x = ex0 + spin_w;
        let cw = text.measure_width(":", 15.0, self.scale, FontRole::UiBold);
        surf.draw_text(
            text,
            col_x + (colon_w - cw) / 2,
            ey + (row1_h + asc14 - desc14) / 2,
            col_x + colon_w,
            ":",
            15.0,
            self.scale,
            FontRole::UiBold,
            pal.text,
        );

        let min_x = col_x + colon_w;
        self.draw_spinbox(
            surf,
            text,
            pal,
            min_x,
            ey,
            spin_w,
            row1_h,
            &mn_str,
            self.focus == FocusField::AlarmTimeMin,
            true,
            true,
            HitId::AlarmMinField,
            HitId::AlarmMinUp,
            HitId::AlarmMinDown,
        );

        let save_lbl = i18n::tr("Save");
        let cancel_lbl = i18n::tr("Cancel");
        let add_lbl = i18n::tr("Add alarm");
        let (btn_area_w, save_w, cancel_w) = if is_editing {
            let sw = (text.measure_width(save_lbl, 12.0, self.scale, FontRole::UiBold) + self.px(22)).max(self.px(68));
            let cw = (text.measure_width(cancel_lbl, 12.0, self.scale, FontRole::UiRegular) + self.px(22)).max(self.px(70));
            (sw + gap + cw, sw, cw)
        } else {
            let aw = (text.measure_width(add_lbl, 12.0, self.scale, FontRole::UiBold) + self.px(24)).max(self.px(96));
            (aw, aw, 0)
        };
        let name_x = min_x + spin_w + self.px(8);
        let name_w = (ex_end - name_x - gap - btn_area_w).max(self.px(80));
        let lbl_val = self.alarm_label_text.clone();
        let name_ph = i18n::tr("Name (optional)");
        self.draw_text_field(
            surf,
            text,
            pal,
            name_x,
            ey + self.px(1),
            name_w,
            row1_h - self.px(2),
            &lbl_val,
            name_ph,
            self.focus == FocusField::AlarmLabel,
            HitId::AlarmLabelInput,
        );

        let act_x = name_x + name_w + gap;
        let btn_y = ey + self.px(1);
        let btn_h = row1_h - self.px(2);
        if is_editing {
            self.draw_button(
                surf,
                text,
                pal,
                act_x,
                btn_y,
                save_w,
                btn_h,
                save_lbl,
                HitId::AlarmSaveOrAddBtn,
                BtnStyle::Primary,
                true,
                true,
            );
            self.draw_button(
                surf,
                text,
                pal,
                act_x + save_w + gap,
                btn_y,
                cancel_w,
                btn_h,
                cancel_lbl,
                HitId::AlarmCancelEditBtn,
                BtnStyle::Secondary,
                false,
                true,
            );
        } else {
            self.draw_button(
                surf,
                text,
                pal,
                act_x,
                btn_y,
                save_w,
                btn_h,
                add_lbl,
                HitId::AlarmSaveOrAddBtn,
                BtnStyle::Primary,
                true,
                true,
            );
        }

        // Row 2: Mon..Sun pill chips (left) + Once/Daily/Weekdays/Weekends quick presets (right)
        ey += row1_h + self.px(10);
        let day_w = self.px(36);
        let day_gap = self.px(4);
        let mut dx = ex0;
        for (d_idx, day_key) in DAY_SHORT.iter().enumerate() {
            let d = d_idx as u8;
            let selected = self.alarm_days.contains(&d);
            let day_lbl = i18n::tr(day_key);
            self.draw_button(
                surf,
                text,
                pal,
                dx,
                ey,
                day_w,
                row2_h,
                day_lbl,
                HitId::AlarmDayToggle(d),
                if selected {
                    BtnStyle::Primary
                } else {
                    BtnStyle::Preset
                },
                selected,
                true,
            );
            dx += day_w + day_gap;
        }

        let presets_total: i32 = preset_widths.iter().sum::<i32>() + 3 * day_gap;
        let mut px_p = if presets_on_own_row {
            // Too narrow for days + presets on one line: presets get their own row.
            ey += row2_h + self.px(8);
            ex0
        } else {
            (ex_end - presets_total).max(dx + self.px(6))
        };
        for (p_idx, (p_key, p_days)) in DAY_PRESETS.iter().enumerate() {
            let pw = preset_widths[p_idx];
            if px_p + pw <= ex_end + self.px(2) {
                let matched = self.alarm_days.as_slice() == *p_days;
                let p_lbl = i18n::tr(p_key);
                self.draw_button(
                    surf,
                    text,
                    pal,
                    px_p,
                    ey,
                    pw,
                    row2_h,
                    p_lbl,
                    HitId::AlarmDayPreset(p_idx),
                    if matched {
                        BtnStyle::Primary
                    } else {
                        BtnStyle::Preset
                    },
                    matched,
                    true,
                );
            }
            px_p += pw + day_gap;
        }

        y += ed_h + self.px(10);

        // ---- Ringing alarms banner card (if any) ----
        let ringing = eng.active_ringing_alarms(now).to_vec();
        if !ringing.is_empty() {
            let r_row_h = self.px(38);
            let box_h = self.px(16) + (ringing.len() as i32) * r_row_h;
            draw::draw_modern_card(
                surf,
                pad,
                y,
                ed_w,
                box_h,
                self.scale,
                &pal.tok,
                Some(pal.ring_done),
                true,
            );
            let mut ry = y + self.px(8);
            let is_en = i18n::current_locale() == "en";
            let stop_lbl = i18n::tr("Stop");
            let stop_w = (text.measure_width(stop_lbl, 12.0, self.scale, FontRole::UiBold) + self.px(38)).max(self.px(92));
            for ra in &ringing {
                let snz_lbl = if is_en {
                    format!("Snooze {}m", settings.snooze_minutes)
                } else {
                    format!("+{} {}", settings.snooze_minutes, durations::min_unit())
                };
                let snz_w =
                    text.measure_width(&snz_lbl, 12.0, self.scale, FontRole::UiRegular) + self.px(26);
                let snz_x = w - pad - self.px(12) - snz_w;
                let stop_x = snz_x - gap - stop_w;
                let b_h = self.px(28);
                let by = ry + (r_row_h - b_h) / 2;

                let ra_disp = if ra.label == "Alarm" {
                    i18n::tr("Alarm")
                } else {
                    ra.label.as_str()
                };
                let lw = surf.draw_text(
                    text,
                    pad + self.px(14),
                    ry + (r_row_h + asc14 - desc14) / 2,
                    stop_x - self.px(8),
                    ra_disp,
                    14.0,
                    self.scale,
                    FontRole::UiBold,
                    pal.text,
                );
                let t_str = engine::fmt_time_local(ra.at, false);
                let missed_s = if ra.missed {
                    i18n::tr(" (missed)")
                } else {
                    ""
                };
                let when_txt = if is_en {
                    format!("Rang at {t_str}{missed_s}")
                } else {
                    format!("{t_str}{missed_s}")
                };
                surf.draw_text(
                    text,
                    pad + self.px(14) + lw + self.px(8),
                    ry + (r_row_h + asc12 - desc12) / 2,
                    stop_x - self.px(8),
                    &when_txt,
                    12.0,
                    self.scale,
                    FontRole::UiRegular,
                    pal.note_text,
                );
                self.draw_button_with_icon(
                    surf,
                    text,
                    pal,
                    stop_x,
                    by,
                    stop_w,
                    b_h,
                    BtnIcon::Stop,
                    stop_lbl,
                    HitId::AlarmRingStop(ra.id.clone()),
                    BtnStyle::Danger,
                    true,
                    true,
                );
                self.draw_button(
                    surf,
                    text,
                    pal,
                    snz_x,
                    by,
                    snz_w,
                    b_h,
                    &snz_lbl,
                    HitId::AlarmRingSnooze(ra.id.clone()),
                    BtnStyle::Secondary,
                    false,
                    true,
                );
                ry += r_row_h;
            }
            y += box_h + self.px(10);
        }

        // ---- Elevated Alarm Cards List ----
        let footer_h = self.px(22);
        let area_top = y;
        let area_bot = (h - pad - footer_h - self.px(4)).max(area_top + self.px(74));

        if eng.alarms.is_empty() {
            let empty_h = self.px(120);
            draw_card(surf, pad, area_top, ed_w, empty_h, self.scale, &pal.tok);
            let ic_sz = self.px(28);
            draw::draw_tab_icon(
                surf,
                3,
                (w - ic_sz) / 2,
                area_top + self.px(22),
                ic_sz,
                pal.text_faint,
            );
            let empty_msg = i18n::tr("No alarms yet. Set a time above and click Add alarm.");
            let elided_empty = text.elide_right(empty_msg, ed_w - self.px(24), 12.5, self.scale, FontRole::UiRegular);
            let ew = text.measure_width(&elided_empty, 12.5, self.scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                (w - ew) / 2,
                area_top + self.px(64) + asc12,
                w - pad - self.px(12),
                &elided_empty,
                12.5,
                self.scale,
                FontRole::UiRegular,
                pal.note_text,
            );
        } else {
            let card_h = self.px(74);
            let card_gap = self.px(8);
            let step = card_h + card_gap;
            let total_content = (eng.alarms.len() as i32) * step - card_gap;
            let max_scroll = (total_content - (area_bot - area_top)).max(0);
            self.alarm_scroll = self.alarm_scroll.clamp(0, max_scroll);

            let (asc26, desc26, _) = text.line_metrics(26.0, self.scale, FontRole::UiBold);
            let (asc11, _, _) = text.line_metrics(11.0, self.scale, FontRole::UiRegular);
            let (asc10b, desc10b, _) = text.line_metrics(10.0, self.scale, FontRole::UiBold);

            let sw_w = self.px(40);
            let sw_h = self.px(22);
            let edit_lbl = i18n::tr("Edit");
            let edit_w = (text.measure_width(edit_lbl, 12.0, self.scale, FontRole::UiBold) + self.px(34)).max(self.px(60));
            let del_sz = self.px(26);
            let act_btn_h = self.px(26);

            let alarms_clone = eng.alarms.clone();
            let mut ry = area_top - self.alarm_scroll;
            let clip = ViewportClip::begin(surf, area_top, area_bot, card_h);
            let hits_from = self.hits.len();
            for a in &alarms_clone {
                if ry + card_h > area_top && ry < area_bot {
                    let row_id = HitId::AlarmRow(a.id.clone());
                    let tog_id = HitId::AlarmToggle(a.id.clone());
                    let edit_id = HitId::AlarmEdit(a.id.clone());
                    let rm_id = HitId::AlarmRemove(a.id.clone());
                    let row_editing = self.editing_alarm_id.as_deref() == Some(a.id.as_str());
                    let row_hov = self.hover.as_ref() == Some(&row_id)
                        || self.hover.as_ref() == Some(&tog_id)
                        || self.hover.as_ref() == Some(&edit_id)
                        || self.hover.as_ref() == Some(&rm_id);

                    let bdr_override = if row_editing {
                        Some(pal.accent)
                    } else if row_hov {
                        Some(pal.border_strong)
                    } else {
                        None
                    };
                    draw::draw_modern_card(
                        surf,
                        pad,
                        ry,
                        ed_w,
                        card_h,
                        self.scale,
                        &pal.tok,
                        bdr_override,
                        row_editing,
                    );

                    if row_editing {
                        let bar_w = self.px(pal.tok.accent_bar_w).max(3);
                        let bar_h = card_h - self.px(22);
                        fill_rounded_rect(
                            surf,
                            pad + self.px(5),
                            ry + (card_h - bar_h) / 2,
                            bar_w,
                            bar_h,
                            bar_w / 2,
                            pal.accent,
                        );
                    }

                    // Right-side controls: [Toggle] [Edit] [X]
                    let card_r = pad + ed_w - self.px(14);
                    let del_x = card_r - del_sz;
                    let edit_x = del_x - self.px(8) - edit_w;
                    let sw_x = edit_x - self.px(10) - sw_w;
                    let sw_y = ry + (card_h - sw_h) / 2;
                    let act_by = ry + (card_h - act_btn_h) / 2;

                    // Clicking the alarm card body opens it for in-place editing
                    self.hits.push(HitRect {
                        x: pad,
                        y: ry,
                        w: (sw_x - pad - self.px(6)).max(self.px(80)),
                        h: card_h,
                        id: row_id,
                        enabled: true,
                    });

                    // Giant crisp HH:MM time on left
                    let time_disp = engine::fmt_hhmm_12h(&a.time);
                    let time_col = if a.on { pal.big_text } else { pal.text_dim };
                    let time_x = pad + self.px(18);
                    surf.draw_text(
                        text,
                        time_x,
                        ry + (card_h + asc26 - desc26) / 2,
                        time_x + self.px(94),
                        &time_disp,
                        26.0,
                        self.scale,
                        FontRole::UiBold,
                        time_col,
                    );

                    // Middle column: Label + Next time on top, Weekday pill chips below
                    let mid_x = pad + self.px(114);
                    let mid_r = sw_x - self.px(10);
                    let top_line_y = ry + self.px(13);
                    let name_col = if a.on { pal.text } else { pal.text_dim };

                    let next_disp = a
                        .next
                        .map(|ts| format!("{} {}", i18n::tr("Next"), engine::fmt_datetime_local(ts)))
                        .unwrap_or_else(|| i18n::tr("Off").to_owned());
                    let next_w = text.measure_width(&next_disp, 11.0, self.scale, FontRole::UiRegular);
                    let max_name_w = (mid_r - mid_x - next_w - self.px(14)).max(self.px(60));
                    let a_disp = if a.label == "Alarm" {
                        i18n::tr("Alarm")
                    } else {
                        a.label.as_str()
                    };
                    let elided_name = text.elide_right(
                        a_disp,
                        max_name_w,
                        14.0,
                        self.scale,
                        FontRole::UiBold,
                    );
                    let drawn_name = surf.draw_text(
                        text,
                        mid_x,
                        top_line_y + asc14,
                        mid_r,
                        &elided_name,
                        14.0,
                        self.scale,
                        FontRole::UiBold,
                        name_col,
                    );
                    let next_x = mid_x + drawn_name + self.px(10);
                    if next_x + self.px(32) < mid_r {
                        let elided_next = text.elide_right(
                            &next_disp,
                            mid_r - next_x,
                            11.0,
                            self.scale,
                            FontRole::UiRegular,
                        );
                        surf.draw_text(
                            text,
                            next_x,
                            top_line_y + asc14 - (asc14 - asc11) / 3,
                            mid_r,
                            &elided_next,
                            11.0,
                            self.scale,
                            FontRole::UiRegular,
                            pal.note_text,
                        );
                    }

                    // Bottom line: Weekday pill chips (M T W T F S S) or "Once" pill
                    let chip_y = ry + self.px(42);
                    let chip_h = self.px(20);
                    let day_chips = self.day_chip_metrics(mid_r - mid_x);
                    if a.days.is_empty() || day_chips.is_none() {
                        let rep_lbl = engine::days_label(&a.days);
                        self.draw_pill_badge(
                            surf,
                            text,
                            mid_x,
                            chip_y,
                            chip_h,
                            &rep_lbl,
                            pal.card2,
                            Some(pal.border),
                            if a.on { pal.text_dim } else { pal.text_faint },
                            None,
                        );
                    } else {
                        let (chip_w, chip_gap) = day_chips.unwrap_or_default();
                        let mut cx = mid_x;
                        for (d_idx, day_key) in DAY_SHORT.iter().enumerate() {
                            let d = d_idx as u8;
                            let active_day = a.days.contains(&d);
                            let cr = ModernTokens::radius_px(999, chip_w, chip_h, self.scale);
                            let (cbg, cbdr, cfg) = if active_day && a.on {
                                (
                                    pal.accent_soft,
                                    mix_rgb(pal.border, pal.accent, 0.55),
                                    pal.accent,
                                )
                            } else if active_day {
                                (pal.card2, pal.border_strong, pal.text_dim)
                            } else {
                                (pal.card2, pal.border, pal.text_faint)
                            };
                            fill_rounded_rect(surf, cx, chip_y, chip_w, chip_h, cr, cbg);
                            stroke_rounded_rect(surf, cx, chip_y, chip_w, chip_h, cr, b1, cbdr);
                            let day_tr = i18n::tr(day_key);
                            let chip_str: String = if i18n::current_locale() != "en"
                                && text.measure_width(day_tr, 10.0, self.scale, FontRole::UiBold)
                                    <= chip_w - self.px(3)
                            {
                                day_tr.to_owned()
                            } else {
                                day_tr
                                    .chars()
                                    .next()
                                    .map(|c| c.to_string())
                                    .unwrap_or_default()
                            };
                            let lw =
                                text.measure_width(&chip_str, 10.0, self.scale, FontRole::UiBold);
                            surf.draw_text(
                                text,
                                cx + (chip_w - lw) / 2,
                                chip_y + (chip_h + asc10b - desc10b) / 2,
                                cx + chip_w,
                                &chip_str,
                                10.0,
                                self.scale,
                                FontRole::UiBold,
                                cfg,
                            );
                            cx += chip_w + chip_gap;
                        }
                    }

                    // Pill toggle switch (On / Off)
                    draw_toggle_switch(surf, sw_x, sw_y, sw_w, sw_h, a.on, &pal.tok);
                    self.hits.push(HitRect {
                        x: sw_x - self.px(4),
                        y: sw_y - self.px(4),
                        w: sw_w + self.px(8),
                        h: sw_h + self.px(8),
                        id: tog_id,
                        enabled: true,
                    });

                    // Full-pill Edit button
                    self.draw_button_with_icon(
                        surf,
                        text,
                        pal,
                        edit_x,
                        act_by,
                        edit_w,
                        act_btn_h,
                        BtnIcon::Edit,
                        edit_lbl,
                        edit_id,
                        if row_editing {
                            BtnStyle::Primary
                        } else {
                            BtnStyle::Secondary
                        },
                        row_editing,
                        true,
                    );

                    // Circular Delete X pill button
                    self.draw_circle_x_button(surf, pal, del_x, act_by, del_sz, rm_id);
                }
                ry += step;
            }
            clip.end(surf);
            self.clip_hits_since(hits_from, area_top, area_bot);
            let area_h = (area_bot - area_top).max(1);
            let sb_w = self.px(6).max(4);
            self.active_sb = VScrollbar::compute(
                w - sb_w - self.px(4),
                area_top,
                sb_w,
                area_h,
                area_h,
                total_content,
                self.alarm_scroll,
                self.px(24),
                (14.0 * self.scale).round() as i32,
            );
            if let Some(sb) = self.active_sb {
                self.draw_vscrollbar(surf, pal, sb);
            }
        }

        // Clean bottom mask before footer note
        if area_bot < h {
            surf.fill_rect(0, area_bot, w, h - area_bot, pal.window);
        }

        // Footer note
        let foot_y = h - pad - footer_h + (footer_h + asc12 - desc12) / 2;
        let foot_txt = i18n::tr("Alarms ring while Clock runs in the background; click any alarm or Edit to modify it.");
        let elided_foot = text.elide_right(foot_txt, w - 2 * pad, 11.5, self.scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            pad,
            foot_y,
            w - pad,
            &elided_foot,
            11.5,
            self.scale,
            FontRole::UiRegular,
            pal.note_text,
        );
    }

    // ---- Popups / Dropdown Menus / About Modal ----

    fn render_popup(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        settings: &Settings,
        pal: &Palette,
        w: i32,
        h: i32,
    ) {
        let popup = self.popup.clone();
        if popup == Popup::None {
            return;
        }
        let b1 = self.px1();
        let (asc12, desc12, _) = text.line_metrics(12.0, self.scale, FontRole::UiRegular);
        let item_h = self.px(28);
        let pad_m = self.px(6);

        let scale = self.scale;
        let draw_menu_box = |surf: &mut ShmSurface, x: i32, y: i32, mw: i32, mh: i32| {
            let r = ModernTokens::radius_px(pal.tok.r_card, mw, mh, scale);
            fill_rounded_rect(surf, x, y, mw, mh, r, pal.menu_bg);
            stroke_rounded_rect(surf, x, y, mw, mh, r, b1, pal.menu_border);
        };

        let menu_w = |text: &mut TextEngine, labels: &[&str], min_w: i32| -> i32 {
            let max_lw = labels
                .iter()
                .map(|l| text.measure_width(l, 12.0, scale, FontRole::UiBold))
                .max()
                .unwrap_or(0);
            min_w.max(max_lw + self.px(44))
        };

        match popup {
            Popup::None => {}
            Popup::FileMenu(mx, my) => {
                let lbl = i18n::tr("Close window");
                let mw = menu_w(text, &[lbl], self.px(156));
                let mh = item_h + 2 * pad_m;
                draw_menu_box(surf, mx, my, mw, mh);
                self.draw_menu_row(
                    surf,
                    text,
                    pal,
                    mx + pad_m,
                    my + pad_m,
                    mw - 2 * pad_m,
                    item_h,
                    lbl,
                    false,
                    HitId::MenuCloseWin,
                );
            }
            Popup::ViewMenu(mx, my) => {
                let l0 = i18n::tr("Theme: Follow apps");
                let l1 = i18n::tr("Theme: Light");
                let l2 = i18n::tr("Theme: Dark");
                let items: [(&str, &str); 3] = [
                    ("follow", l0),
                    ("light", l1),
                    ("dark", l2),
                ];
                let mw = menu_w(text, &[l0, l1, l2], self.px(208));
                let mh = (items.len() as i32) * item_h + 2 * pad_m;
                draw_menu_box(surf, mx, my, mw, mh);
                for (i, (key, lbl)) in items.iter().enumerate() {
                    self.draw_menu_row(
                        surf,
                        text,
                        pal,
                        mx + pad_m,
                        my + pad_m + (i as i32) * item_h,
                        mw - 2 * pad_m,
                        item_h,
                        lbl,
                        settings.theme == *key,
                        HitId::MenuTheme(key),
                    );
                }
            }
            Popup::HelpMenu(mx, my) => {
                let lbl = i18n::tr("About Clock");
                let mw = menu_w(text, &[lbl], self.px(156));
                let mh = item_h + 2 * pad_m;
                draw_menu_box(surf, mx, my, mw, mh);
                self.draw_menu_row(
                    surf,
                    text,
                    pal,
                    mx + pad_m,
                    my + pad_m,
                    mw - 2 * pad_m,
                    item_h,
                    lbl,
                    false,
                    HitId::MenuAbout,
                );
            }
            Popup::PresetCtx(px, py, secs) => {
                let lbl = i18n::tr("Remove preset");
                let mw = menu_w(text, &[lbl], self.px(156));
                let mh = item_h + 2 * pad_m;
                let x = px.min(w - mw - self.px(6)).max(self.px(6));
                let y = py.min(h - mh - self.px(6)).max(self.px(6));
                draw_menu_box(surf, x, y, mw, mh);
                self.draw_menu_row(
                    surf,
                    text,
                    pal,
                    x + pad_m,
                    y + pad_m,
                    mw - 2 * pad_m,
                    item_h,
                    lbl,
                    false,
                    HitId::CtxRemovePreset(secs),
                );
            }
            Popup::AlarmCtx(px, py, aid) => {
                let l0 = i18n::tr("Edit alarm");
                let l1 = i18n::tr("Remove alarm");
                let mw = menu_w(text, &[l0, l1], self.px(164));
                let mh = 2 * item_h + 2 * pad_m;
                let x = px.min(w - mw - self.px(6)).max(self.px(6));
                let y = py.min(h - mh - self.px(6)).max(self.px(6));
                draw_menu_box(surf, x, y, mw, mh);
                self.draw_menu_row(
                    surf,
                    text,
                    pal,
                    x + pad_m,
                    y + pad_m,
                    mw - 2 * pad_m,
                    item_h,
                    l0,
                    false,
                    HitId::CtxEditAlarm(aid.clone()),
                );
                self.draw_menu_row(
                    surf,
                    text,
                    pal,
                    x + pad_m,
                    y + pad_m + item_h,
                    mw - 2 * pad_m,
                    item_h,
                    l1,
                    false,
                    HitId::CtxRemoveAlarm(aid),
                );
            }
            Popup::About => {
                surf.dim_all(160);
                let title_lbl = i18n::tr("Clock");
                let ver_lbl = format!("{} {} (NFUA OS)", i18n::tr("Version"), engine::VERSION);
                let desc1 = i18n::tr("Named timers, stopwatch with laps, focus rounds,");
                let desc2 = i18n::tr("and repeating alarms for NFUA OS.");
                let shortcut_lbl = i18n::tr("Shortcut: Esc stops ringing timers or alarms.");
                let ok_lbl = i18n::tr("OK");
                let max_line_w = [ver_lbl.as_str(), desc1, desc2, shortcut_lbl]
                    .iter()
                    .map(|l| text.measure_width(l, 12.0, self.scale, FontRole::UiRegular))
                    .max()
                    .unwrap_or(0);
                let dw = self.px(396).max(max_line_w + self.px(44)).min((w - self.px(24)).max(self.px(240)));
                let dh = self.px(224);
                let dx = (w - dw) / 2;
                let dy = (h - dh) / 2;
                let dr = ModernTokens::radius_px(pal.tok.r_window, dw, dh, self.scale);
                fill_rounded_rect(surf, dx, dy, dw, dh, dr, pal.card);
                stroke_rounded_rect(surf, dx, dy, dw, dh, dr, b1, pal.menu_border);
                if !pal.tok.is_light && dw > dr * 2 + 4 {
                    let spec = mix_rgb(pal.card, (255, 255, 255), 0.12);
                    surf.fill_rect(dx + dr, dy + b1, dw - dr * 2, b1, spec);
                }

                let ic_sz = self.px(26);
                draw::draw_tab_icon(
                    surf,
                    0,
                    dx + self.px(20),
                    dy + self.px(20),
                    ic_sz,
                    pal.accent,
                );
                let (asc16, _, _) = text.line_metrics(17.0, self.scale, FontRole::UiBold);
                surf.draw_text(
                    text,
                    dx + self.px(54),
                    dy + self.px(20) + asc16,
                    dx + dw - self.px(20),
                    title_lbl,
                    17.0,
                    self.scale,
                    FontRole::UiBold,
                    pal.text,
                );
                surf.draw_text(
                    text,
                    dx + self.px(20),
                    dy + self.px(56) + asc12,
                    dx + dw - self.px(20),
                    &ver_lbl,
                    12.0,
                    self.scale,
                    FontRole::UiRegular,
                    pal.note_text,
                );
                surf.draw_text(
                    text,
                    dx + self.px(20),
                    dy + self.px(86) + asc12,
                    dx + dw - self.px(20),
                    desc1,
                    12.0,
                    self.scale,
                    FontRole::UiRegular,
                    pal.text,
                );
                surf.draw_text(
                    text,
                    dx + self.px(20),
                    dy + self.px(106) + asc12,
                    dx + dw - self.px(20),
                    desc2,
                    12.0,
                    self.scale,
                    FontRole::UiRegular,
                    pal.text,
                );
                surf.draw_text(
                    text,
                    dx + self.px(20),
                    dy + self.px(136) + asc12,
                    dx + dw - self.px(20),
                    shortcut_lbl,
                    11.5,
                    self.scale,
                    FontRole::UiRegular,
                    pal.note_text,
                );

                let ok_tw = text.measure_width(ok_lbl, 12.0, self.scale, FontRole::UiBold);
                let ok_w = self.px(88).max(ok_tw + self.px(32));
                let ok_h = self.px(30);
                let ok_x = dx + dw - self.px(20) - ok_w;
                let ok_y = dy + dh - self.px(18) - ok_h;
                let ok_r = ModernTokens::radius_px(pal.tok.r_pill, ok_w, ok_h, self.scale);
                let hov = self.hover.as_ref() == Some(&HitId::AboutOk);
                let bg = if hov {
                    pal.accent_hover
                } else {
                    pal.accent_text_bg
                };
                fill_rounded_rect(surf, ok_x, ok_y, ok_w, ok_h, ok_r, bg);
                surf.draw_text(
                    text,
                    ok_x + (ok_w - ok_tw) / 2,
                    ok_y + (ok_h + asc12 - desc12) / 2,
                    ok_x + ok_w,
                    ok_lbl,
                    12.0,
                    self.scale,
                    FontRole::UiBold,
                    pal.accent_text,
                );
                self.popup_hits.push(HitRect {
                    x: ok_x,
                    y: ok_y,
                    w: ok_w,
                    h: ok_h,
                    id: HitId::AboutOk,
                    enabled: true,
                });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_menu_row(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pal: &Palette,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        label: &str,
        checked: bool,
        id: HitId,
    ) {
        let hov = self.hover.as_ref() == Some(&id);
        if hov {
            let rr = ModernTokens::radius_px(8, w, h, self.scale);
            fill_rounded_rect(surf, x, y, w, h, rr, pal.hover);
        }
        let (asc12, desc12, _) = text.line_metrics(12.0, self.scale, FontRole::UiRegular);
        let ty = y + (h + asc12 - desc12) / 2;
        if checked {
            draw::draw_checkmark(
                surf,
                x + self.px(6),
                y + (h - self.px(12)) / 2,
                self.px(12),
                pal.accent,
            );
        }
        surf.draw_text(
            text,
            x + self.px(24),
            ty,
            x + w - self.px(8),
            label,
            12.0,
            self.scale,
            if checked {
                FontRole::UiBold
            } else {
                FontRole::UiRegular
            },
            pal.text,
        );
        self.popup_hits.push(HitRect {
            x,
            y,
            w,
            h,
            id,
            enabled: true,
        });
    }
}

/// Allowed range of each Focus-tab spinbox (same limits as the `--set` keys).
fn focus_spin_range(idx: usize) -> (i64, i64) {
    match idx {
        0 => (1, 180),
        1 => (1, 60),
        2 => (1, 120),
        _ => (1, 12),
    }
}

fn focus_spin_value(idx: usize, settings: &Settings) -> i64 {
    match idx {
        0 => settings.focus_minutes,
        1 => settings.short_break_minutes,
        2 => settings.long_break_minutes,
        _ => settings.rounds_before_long,
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    const T0: f64 = 1_800_000_000.0;
    const XK_BACKSPACE_T: u32 = 0xff08;

    fn new_ui(tab: ClockTab) -> ClockUi {
        let mut loader = IconLoader::new();
        ClockUi::new(tab, 2.0, &mut loader, false, false, None)
    }

    /// Render one frame into an offscreen surface of `w`×`h` physical pixels (200%).
    fn render_at(ui: &mut ClockUi, eng: &mut Engine, settings: &Settings, w: u32, h: u32, light: bool) -> ShmSurface {
        let mut surf = ShmSurface::new_offscreen(w, h);
        let mut text = TextEngine::new(None).expect("libfreetype + libfontconfig available");
        let pal = Palette::for_mode(light, "#0078d7");
        ui.render(&mut surf, &mut text, eng, settings, &pal, T0);
        surf
    }

    fn hit<'a>(ui: &'a ClockUi, id: &HitId) -> Option<&'a HitRect> {
        ui.hits.iter().find(|h| &h.id == id)
    }

    // Bug: a row scrolled partly above a list vanished, leaving an empty band.
    #[test]
    fn test_viewport_clip_restores_rows_outside_the_list() {
        let mut surf = ShmSurface::new_offscreen(4, 10);
        surf.fill_rect(0, 0, 4, 10, (10, 20, 30));
        let clip = ViewportClip::begin(&surf, 3, 7, 3);
        surf.fill_rect(0, 0, 4, 10, (200, 0, 0)); // a row painted across the whole surface
        clip.end(&mut surf);
        let px = |y: usize| surf.pixels()[y * 16..y * 16 + 3].to_vec();
        for y in 0..3 {
            assert_eq!(px(y), vec![30, 20, 10], "row {y} above the list is restored");
        }
        for y in 3..7 {
            assert_eq!(px(y), vec![0, 0, 200], "row {y} inside the list keeps the paint");
        }
        for y in 7..10 {
            assert_eq!(px(y), vec![30, 20, 10], "row {y} below the list is restored");
        }
    }

    #[test]
    fn test_clip_hits_trims_rows_to_the_visible_band() {
        let mut ui = new_ui(ClockTab::Timer);
        let mk = |y, h, id| HitRect { x: 0, y, w: 10, h, id, enabled: true };
        ui.hits = vec![mk(0, 50, HitId::Tab(ClockTab::Timer))];
        ui.hits.push(mk(80, 40, HitId::CardMain("above".into()))); // fully above the band
        ui.hits.push(mk(90, 40, HitId::CardMain("partial".into())));
        ui.hits.push(mk(150, 20, HitId::CardMain("inside".into())));
        ui.hits.push(mk(190, 30, HitId::CardMain("below".into())));
        ui.clip_hits_since(1, 120, 200);
        assert_eq!(ui.hits[0].h, 50, "hits pushed before the list are untouched");
        assert!(hit(&ui, &HitId::CardMain("above".into())).is_none());
        let p = hit(&ui, &HitId::CardMain("partial".into())).unwrap();
        assert_eq!((p.y, p.h), (120, 10));
        let i = hit(&ui, &HitId::CardMain("inside".into())).unwrap();
        assert_eq!((i.y, i.h), (150, 20));
        let b = hit(&ui, &HitId::CardMain("below".into())).unwrap();
        assert_eq!((b.y, b.h), (190, 10));
    }

    #[test]
    fn test_scrolled_timer_list_draws_partial_card_but_keeps_header_clickable() {
        let _guard = crate::tests::test_locale_guard("en");
        let mut ui = new_ui(ClockTab::Timer);
        let mut eng = Engine::default();
        let settings = Settings::default();
        for i in 0..6 {
            eng.add_timer(60 * (i + 1), None, false, T0);
        }
        render_at(&mut ui, &mut eng, &settings, 1280, 1120, false);
        let start = hit(&ui, &HitId::TimerStartBtn).cloned().expect("Start button");
        // Scroll by half a card: the first card is now partly above the list.
        ui.timer_scroll = ui.px(60);
        render_at(&mut ui, &mut eng, &settings, 1280, 1120, false);
        let first = eng.timers[0].id.clone();
        assert!(
            ui.hits.iter().any(|h| h.id == HitId::CardRemove(first.clone())
                || h.id == HitId::CardMain(first.clone())),
            "the half-visible first card is still drawn and clickable"
        );
        let list_top = start.y + start.h;
        for h in &ui.hits {
            if matches!(h.id, HitId::CardMain(_) | HitId::CardPlus(_) | HitId::CardRemove(_) | HitId::CardReset(_)) {
                assert!(h.y >= list_top, "card hit {:?} at y={} leaks above the list", h.id, h.y);
            }
        }
        let still = hit(&ui, &HitId::TimerStartBtn).expect("Start still hit-testable");
        assert_eq!((still.x, still.y), (start.x, start.y));
    }

    // Bug: the Focus spinboxes took focus but ignored typed digits and Backspace.
    #[test]
    fn test_focus_spinbox_accepts_typed_digits_and_backspace() {
        let mut ui = new_ui(ClockTab::Focus);
        let mut eng = Engine::default();
        let mut settings = Settings::default();
        let key = |ui: &mut ClockUi, eng: &mut Engine, s: &mut Settings, k: u32| {
            ui.on_key_press(k, eng, s, T0)
        };
        ui.activate_hit(&HitId::FocusSpinField(0), &mut eng, &mut settings, T0);
        assert_eq!(ui.focus, FocusField::FocusSpin(0));
        key(&mut ui, &mut eng, &mut settings, '4' as u32);
        let (_, eff) = key(&mut ui, &mut eng, &mut settings, '5' as u32);
        assert_eq!(settings.focus_minutes, 45);
        assert_eq!(eff, UiEffect::SettingChanged);
        // A third digit that would overflow 180 starts a new number.
        key(&mut ui, &mut eng, &mut settings, '9' as u32);
        assert_eq!(settings.focus_minutes, 9);
        // Backspace drops the last digit; the value never goes below the minimum.
        ui.activate_hit(&HitId::FocusSpinField(2), &mut eng, &mut settings, T0);
        key(&mut ui, &mut eng, &mut settings, XK_BACKSPACE_T);
        assert_eq!(settings.long_break_minutes, 1, "15 → 1 like a text field");
        key(&mut ui, &mut eng, &mut settings, '9' as u32);
        assert_eq!(settings.long_break_minutes, 19);
        // Erased completely: the stored value stays at the minimum, typing starts over.
        key(&mut ui, &mut eng, &mut settings, XK_BACKSPACE_T);
        key(&mut ui, &mut eng, &mut settings, XK_BACKSPACE_T);
        assert_eq!(settings.long_break_minutes, 1);
        key(&mut ui, &mut eng, &mut settings, '2' as u32);
        key(&mut ui, &mut eng, &mut settings, '0' as u32);
        assert_eq!(settings.long_break_minutes, 20);
        // Rounds before long is 1..12: "99" can only ever be 9.
        ui.activate_hit(&HitId::FocusSpinField(3), &mut eng, &mut settings, T0);
        key(&mut ui, &mut eng, &mut settings, '9' as u32);
        key(&mut ui, &mut eng, &mut settings, '9' as u32);
        assert_eq!(settings.rounds_before_long, 9);
        key(&mut ui, &mut eng, &mut settings, '1' as u32);
        key(&mut ui, &mut eng, &mut settings, '2' as u32);
        assert_eq!(settings.rounds_before_long, 12);
        // Letters do nothing.
        let (dirty, _) = key(&mut ui, &mut eng, &mut settings, 'x' as u32);
        assert!(!dirty);
        assert_eq!(settings.rounds_before_long, 12);
    }

    #[test]
    fn test_focus_spinbox_read_only_session_changes_nothing() {
        let mut loader = IconLoader::new();
        let mut ui = ClockUi::new(ClockTab::Focus, 2.0, &mut loader, false, false, Some("read-only".into()));
        let mut eng = Engine::default();
        let mut settings = Settings::default();
        ui.focus = FocusField::FocusSpin(0);
        ui.on_key_press('7' as u32, &mut eng, &mut settings, T0);
        assert_eq!(settings.focus_minutes, Settings::default().focus_minutes);
    }

    // Bug: name fields only took ASCII, so Ukrainian names could not be typed.
    #[test]
    fn test_name_fields_take_layout_characters_and_count_chars_not_bytes() {
        let mut ui = new_ui(ClockTab::Timer);
        let mut eng = Engine::default();
        let mut settings = Settings::default();
        ui.focus = FocusField::TimerLabel;
        // keysym = group-0 key ('x'), typed = what the active Ukrainian layout produces.
        for (ks, ch) in [('x', 'Ч'), ('f', 'а'), ('q', 'й')] {
            ui.on_key_press_typed(ks as u32, Some(ch), &mut eng, &mut settings, T0);
        }
        assert_eq!(ui.timer_label_text, "Чай");
        // The length field keeps the layout-independent key, so "5m" works on any layout.
        ui.focus = FocusField::TimerLength;
        ui.on_key_press_typed('5' as u32, Some('5'), &mut eng, &mut settings, T0);
        ui.on_key_press_typed('m' as u32, Some('ь'), &mut eng, &mut settings, T0);
        assert_eq!(ui.timer_len_text, "5m");
        ui.on_key_press_typed(0xff0d, None, &mut eng, &mut settings, T0);
        assert_eq!(eng.timers.len(), 1);
        assert_eq!(eng.timers[0].label, "Чай");

        ui.focus = FocusField::AlarmLabel;
        for _ in 0..80 {
            ui.on_key_press_typed('s' as u32, Some('і'), &mut eng, &mut settings, T0);
        }
        assert_eq!(ui.alarm_label_text.chars().count(), MAX_LABEL_CHARS);
        ui.on_key_press_typed(XK_BACKSPACE_T, None, &mut eng, &mut settings, T0);
        assert_eq!(ui.alarm_label_text.chars().count(), MAX_LABEL_CHARS - 1);
    }

    // Bug: at narrow widths the Weekdays / Weekends chips were silently dropped.
    #[test]
    fn test_alarm_repeat_presets_wrap_instead_of_disappearing() {
        let _guard = crate::tests::test_locale_guard("en");
        let mut eng = Engine::default();
        let settings = Settings::default();
        for (w, h) in [(1280, 1120), (960, 720)] {
            let mut ui = new_ui(ClockTab::Alarm);
            render_at(&mut ui, &mut eng, &settings, w, h, true);
            for p in 0..DAY_PRESETS.len() {
                let r = hit(&ui, &HitId::AlarmDayPreset(p))
                    .unwrap_or_else(|| panic!("preset {p} missing at {w}x{h}"));
                assert!(r.x + r.w <= w as i32 - ui.px(14), "preset {p} clipped at {w}x{h}");
            }
            let sun = hit(&ui, &HitId::AlarmDayToggle(6)).unwrap().clone();
            let daily = hit(&ui, &HitId::AlarmDayPreset(1)).unwrap();
            let wrapped = ui.alarm_preset_layout(w as i32).0;
            assert_eq!(wrapped, w == 960, "presets get their own row only when narrow");
            if wrapped {
                assert!(daily.y > sun.y, "wrapped presets sit below the day chips");
            } else {
                assert_eq!(daily.y, sun.y);
            }
        }
    }

    // Bug: at narrow widths an alarm row lost its Sunday dot.
    #[test]
    fn test_alarm_row_day_chips_always_show_all_seven_days() {
        let ui = new_ui(ClockTab::Alarm);
        let full = ui.day_chip_metrics(ui.px(300)).unwrap();
        assert_eq!(full, (ui.px(22), ui.px(4)));
        // The 480-px-wide minimum window leaves ~170 logical px for the chips.
        let avail = ui.px(170);
        let (cw, gap) = ui.day_chip_metrics(avail).expect("seven chips fit squeezed");
        assert!(7 * cw + 6 * gap <= avail);
        assert!(cw >= ui.px(15));
        assert_eq!(ui.day_chip_metrics(ui.px(80)), None, "too narrow: falls back to text");
    }

    // Bug: at the minimum window height the Focus Start / Skip / Reset buttons were off-screen.
    #[test]
    fn test_focus_tab_controls_stay_on_screen_at_minimum_size() {
        let _guard = crate::tests::test_locale_guard("en");
        let mut eng = Engine::default();
        let settings = Settings::default();
        for (w, h) in [(960, 720), (1280, 1120), (1600, 900)] {
            let mut ui = new_ui(ClockTab::Focus);
            render_at(&mut ui, &mut eng, &settings, w, h, false);
            for id in [
                HitId::FocusMain,
                HitId::FocusSkip,
                HitId::FocusStop,
                HitId::FocusSpinField(3),
                HitId::FocusAutoCheck,
                HitId::FocusDndCheck,
            ] {
                let r = hit(&ui, &id).unwrap_or_else(|| panic!("{id:?} missing at {w}x{h}"));
                assert!(r.y + r.h <= h as i32, "{id:?} off-screen at {w}x{h}: bottom {}", r.y + r.h);
            }
        }
        // The default size keeps the full-size layout.
        let mut ui = new_ui(ClockTab::Focus);
        render_at(&mut ui, &mut eng, &settings, 1280, 1120, false);
        let spin0 = hit(&ui, &HitId::FocusSpinField(0)).unwrap().h;
        let spin1 = hit(&ui, &HitId::FocusSpinField(1)).unwrap().y - hit(&ui, &HitId::FocusSpinField(0)).unwrap().y;
        assert_eq!(spin1 - spin0, ui.px(10), "a roomy window keeps the 10 px spinbox gap");
    }
}

#[cfg(test)]
mod chaos_tests {
    use super::*;
    use serde_json::{json, Map, Value};

    const T0: f64 = 1_800_000_000.0;

    fn hostile_state() -> Map<String, Value> {
        let v = json!({
            "next_id": u64::MAX,
            "timers": [
                {"id": "a", "total": 1e300, "state": "running", "ends_at": 1e300, "left": -1e300},
                {"id": "b", "total": -5.0, "state": "paused", "left": 1e300, "label": "x".repeat(5000)},
                {"id": "c", "total": 0.0, "state": "done", "done_at": -1e300},
                {"id": "d", "total": 60.0, "state": "running", "ends_at": T0 - 1e9},
                {"id": 7, "total": "nope"},
                "garbage", null, []
            ],
            "stopwatch": {"running": true, "started_at": -1e300, "base": 1e300,
                          "laps": [1e300, -1e300, 0.0, "x", null]},
            "focus": {"phase": "focus", "state": "running", "ends_at": 1e300,
                      "round": 4_294_967_296u64, "left": -1.0, "total": 1e300,
                      "today": {"date": "", "count": u64::MAX}},
            "alarms": [
                {"id": "z", "time": "99:99", "days": [9, -1, "x"], "on": true, "next": 1e300},
                {"id": "y", "time": "", "on": true},
                {"time": "07:00"}
            ],
            "ringing_alarms": [{"id": "z", "at": 1e300}, "bad"]
        });
        v.as_object().cloned().unwrap_or_default()
    }

    // Chaos: a corrupted / hand-edited state file never panics the engine or any tab's render,
    // at the default size and at the published minimum size (480x360 logical at 200%).
    #[test]
    fn test_hostile_state_file_never_panics_engine_or_render() {
        let mut eng = Engine::default();
        eng.load_map(&hostile_state());
        let settings = Settings::default();
        let _ = eng.due(T0, Some(T0), &settings);
        let _ = eng.next_deadline();
        let _ = eng.needs_holder(T0);
        let _ = eng.live_items(T0);
        let _ = eng.focus_status(T0, &settings);
        let _ = eng.to_map();
        let _ = eng.add_timer(60, None, true, T0);
        let _ = eng.sw_action("lap", T0);
        let _ = eng.focus_skip(T0, &settings);
        let _ = eng.focus_pause(T0, &settings);
        let _ = eng.focus_resume(T0, &settings);
        for tab in [ClockTab::Timer, ClockTab::Stopwatch, ClockTab::Focus, ClockTab::Alarm] {
            for (w, h) in [(1280u32, 1120u32), (960, 720), (2, 2)] {
                for light in [false, true] {
                    let mut loader = IconLoader::new();
                    let mut ui = ClockUi::new(tab, 2.0, &mut loader, false, false, None);
                    let mut surf = ShmSurface::new_offscreen(w, h);
                    let mut text = TextEngine::new(None).expect("libfreetype + libfontconfig available");
                    let pal = Palette::for_mode(light, "#0078d7");
                    ui.render(&mut surf, &mut text, &mut eng, &settings, &pal, T0);
                    let _ = ui.window_title(&eng, T0);
                }
            }
        }
    }

    #[test]
    fn test_empty_and_wrong_typed_state_loads_defaults() {
        for v in [json!({}), json!({"timers": {}, "stopwatch": [], "focus": 3, "alarms": "x"})] {
            let mut eng = Engine::default();
            eng.load_map(v.as_object().expect("object"));
            assert!(eng.timers.is_empty());
            assert!(eng.alarms.is_empty());
            assert!(eng.next_deadline().is_none());
        }
    }
}
