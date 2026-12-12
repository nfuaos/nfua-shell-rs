//! Lock screen view state machine, OutCubic slide animation, hit-testing, and 1:1 HiDPI renderer.
//!
//! Matches `nfua-lockscreen/ui/lockui.py` pixel-for-pixel while adding
//! strict 90-degree sharp 3x3 NFUA emblem (`dialogs::draw_nfua_logo_3x3`) and interactive
//! Accessibility controls (High Contrast, Large Text, On-Screen Keyboard).

use crate::graphics::{self, BackdropSource, BgraImage, RgbaImage};
use crate::settings::{self, LockConfig, LockTheme, Rgb};
use nfua_common_rs::dialogs;
use nfua_common_rs::i18n;
use nfua_common_rs::modern_ui;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub const WRONG_TEXT: &str = "The password is incorrect. Try again.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LockState {
    Lock,
    SignIn,
    Busy,
    Wrong,
    Welcome,
    Bye,
}

impl LockState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lock => "lock",
            Self::SignIn => "signin",
            Self::Busy => "busy",
            Self::Wrong => "wrong",
            Self::Welcome => "welcome",
            Self::Bye => "bye",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl FRect {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn right(self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(self) -> f32 {
        self.y + self.h
    }

    pub fn cx(self) -> f32 {
        self.x + self.w * 0.5
    }

    pub fn cy(self) -> f32 {
        self.y + self.h * 0.5
    }

    pub fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

/// Elide `label` with a trailing "…" so it fits `max_w` physical pixels in the UI font.
pub fn fit_label(text: &mut TextEngine, label: &str, max_w: f32, lpx: f32, s: f32) -> String {
    text.elide_right(label, max_w.floor().max(0.0) as i32, lpx, s, FontRole::UiRegular)
}

/// Fixed wall-clock override for `--demo` captures.
#[derive(Debug, Clone, Copy)]
pub struct FixedClock {
    pub month: i32, // 1..=12
    pub day: i32,   // 1..=31
    pub hour: i32,  // 0..=23
    pub min: i32,   // 0..=59
    pub wday: i32,  // 0=Sun..=6=Sat
}

impl FixedClock {
    /// Parse `"YYYY-MM-DD HH:MM"` using `libc::mktime` to compute exact day-of-week.
    pub fn parse(s: &str) -> Option<Self> {
        let (date_part, time_part) = s.trim().split_once(' ')?;
        let mut d_it = date_part.split('-');
        let year: i32 = d_it.next()?.parse().ok()?;
        let month: i32 = d_it.next()?.parse().ok()?;
        let day: i32 = d_it.next()?.parse().ok()?;
        let mut t_it = time_part.split(':');
        let hour: i32 = t_it.next()?.parse().ok()?;
        let min: i32 = t_it.next()?.parse().ok()?;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        tm.tm_year = year - 1900;
        tm.tm_mon = month - 1;
        tm.tm_mday = day;
        tm.tm_hour = hour;
        tm.tm_min = min;
        tm.tm_isdst = -1;
        unsafe {
            libc::mktime(&mut tm);
        }
        Some(Self {
            month,
            day,
            hour,
            min,
            wday: tm.tm_wday.clamp(0, 6),
        })
    }

    pub fn now_local() -> Self {
        let mut now: libc::time_t = 0;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        unsafe {
            libc::time(&mut now);
            libc::localtime_r(&now, &mut tm);
        }
        Self {
            month: tm.tm_mon + 1,
            day: tm.tm_mday,
            hour: tm.tm_hour,
            min: tm.tm_min,
            wday: tm.tm_wday.clamp(0, 6),
        }
    }

    pub fn format_time(&self, clock_24h: bool) -> (String, Option<&'static str>) {
        if clock_24h {
            (format!("{:02}:{:02}", self.hour, self.min), None)
        } else {
            let h12 = match self.hour % 12 {
                0 => 12,
                v => v,
            };
            let suffix = if self.hour >= 12 { "PM" } else { "AM" };
            (format!("{h12}:{:02}", self.min), Some(suffix))
        }
    }

    pub fn format_date(&self) -> String {
        const DAYS: [&str; 7] = [
            "Sunday",
            "Monday",
            "Tuesday",
            "Wednesday",
            "Thursday",
            "Friday",
            "Saturday",
        ];
        const MONTHS: [&str; 12] = [
            "January",
            "February",
            "March",
            "April",
            "May",
            "June",
            "July",
            "August",
            "September",
            "October",
            "November",
            "December",
        ];
        let dow = i18n::tr(DAYS[(self.wday as usize).min(6)]);
        let mon = i18n::tr(MONTHS[((self.month - 1).max(0) as usize).min(11)]);
        format!("{dow}, {mon} {}", self.day)
    }
}

/// JSON state written to `$XDG_RUNTIME_DIR/nfua/lockscreen/ui-state.json` (1:1 with `lockui.py`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiStateJson {
    pub pid: u32,
    pub state: String,
    pub slide: f64,
    pub dots: usize,
    pub layout: String,
    pub caps: bool,
    pub power_menu: bool,
    pub hover: Option<String>,
    pub connected: bool,
    pub slide_stats: Option<(u32, u64)>,
    pub note: String,
    pub info: String,
    pub wrong_text: String,
    pub bye_text: String,
    pub monitor: [i32; 4],
    pub monitor_index: String,
    pub rects: BTreeMap<String, [i32; 4]>,
}

struct CachedLayers {
    w: u32,
    h: u32,
    scale_key: i32,
    backdrop: BackdropSource,
    plain_signin_key: (bool, Rgb, Rgb),
    lock_is_light: bool,
    signin_is_light: bool,
    picture: BgraImage,
    signin: BgraImage,
    avatar: RgbaImage,
    small: RgbaImage,
    other: RgbaImage,
}

struct SlideAnim {
    start_val: f32,
    end_val: f32,
    started: Instant,
    duration: Duration,
    frames: u32,
}

/// Complete lock screen view model + cached layers + renderer.
pub struct LockView {
    pub cfg: LockConfig,
    /// "Other user" is offered only when a display manager can switch to its login screen.
    pub dm_switch_available: bool,
    pub theme: LockTheme,
    pub explicit_background: bool,
    pub software_cursor: bool,
    pub state: LockState,
    pub bye_text: String,
    pub secondary: bool,
    pub info: String,
    pub info_until: Option<Instant>,
    pub wrong_text: String,
    pub note: String,
    pub note_until: Option<Instant>,
    pub slide: f32,
    pub dots: usize,
    pub caps: bool,
    pub layout: String,
    pub user_name: String,
    pub power_menu: bool,
    pub a11y_menu: bool,
    pub high_contrast: bool,
    pub large_text: bool,
    pub osk_visible: bool,
    pub sleep_ok: bool,
    pub net_up: bool,
    pub hover: Option<String>,
    pub pressed: Option<String>,
    pub cursor_pos: Option<(f32, f32)>,
    pub fixed_clock: Option<FixedClock>,
    pub rects: BTreeMap<String, FRect>,
    pub slide_stats: Option<(u32, u64)>,
    anim: Option<SlideAnim>,
    layers: Option<CachedLayers>,
}

impl LockView {
    pub fn new(cfg: LockConfig, software_cursor: bool) -> Self {
        Self {
            cfg,
            dm_switch_available: true,
            theme: LockTheme::load(),
            explicit_background: settings::user_config_sets_background(&settings::config_path()),
            software_cursor,
            state: LockState::Lock,
            bye_text: String::new(),
            secondary: false,
            info: String::new(),
            info_until: None,
            wrong_text: String::new(),
            note: String::new(),
            note_until: None,
            slide: 0.0,
            dots: 0,
            caps: false,
            layout: "ENG".to_string(),
            user_name: settings::current_user_name(),
            power_menu: false,
            a11y_menu: false,
            high_contrast: false,
            large_text: false,
            osk_visible: false,
            sleep_ok: false,
            net_up: true,
            hover: None,
            pressed: None,
            cursor_pos: None,
            fixed_clock: None,
            rects: BTreeMap::new(),
            slide_stats: None,
            anim: None,
            layers: None,
        }
    }

    pub fn set_cfg(&mut self, cfg: LockConfig) {
        let visual_changed = self.cfg.background != cfg.background
            || self.cfg.picture != cfg.picture
            || self.cfg.slideshow_folder != cfg.slideshow_folder
            || self.cfg.slideshow_minutes != cfg.slideshow_minutes
            || self.cfg.signin_picture != cfg.signin_picture
            || self.cfg.user_picture != cfg.user_picture;
        self.cfg = cfg;
        if visual_changed {
            self.layers = None;
        }
    }

    pub fn set_explicit_background(&mut self, explicit: bool) {
        if self.explicit_background != explicit {
            self.explicit_background = explicit;
            self.layers = None;
        }
    }

    pub fn set_theme(&mut self, next: LockTheme) -> bool {
        if self.theme == next {
            return false;
        }
        let backdrop_dirty = !self.cfg.signin_picture
            || self.theme.active_preset != next.active_preset
            || self.theme.canvas != next.canvas
            || self.theme.accent != next.accent;
        self.theme = next;
        if backdrop_dirty {
            self.layers = None;
        }
        true
    }

    pub fn refresh_theme_if_needed(&mut self) -> bool {
        let next = LockTheme::load();
        let next_backdrop =
            graphics::backdrop_for(&self.cfg, None, self.explicit_background, &next);
        let backdrop_diff = self
            .layers
            .as_ref()
            .map(|l| l.backdrop != next_backdrop)
            .unwrap_or(false);
        let theme_changed = self.set_theme(next);
        if backdrop_diff {
            self.layers = None;
        }
        theme_changed || backdrop_diff
    }

    pub fn refresh_slideshow_if_needed(&mut self) -> bool {
        let next_backdrop =
            graphics::backdrop_for(&self.cfg, None, self.explicit_background, &self.theme);
        let changed = self
            .layers
            .as_ref()
            .map(|l| l.backdrop != next_backdrop)
            .unwrap_or(false);
        if changed {
            self.layers = None;
            return true;
        }
        false
    }

    pub fn slide_to(&mut self, target: f32) {
        let target = target.clamp(0.0, 1.0);
        if (self.slide - target).abs() < 1e-3 {
            self.slide = target;
            self.anim = None;
            return;
        }
        let dur_ms = if target > self.slide { 300 } else { 220 };
        self.anim = Some(SlideAnim {
            start_val: self.slide,
            end_val: target,
            started: Instant::now(),
            duration: Duration::from_millis(dur_ms),
            frames: 0,
        });
    }

    pub fn is_animating(&self) -> bool {
        self.anim.is_some()
    }

    /// Advance active slide animation (OutCubic easing). Returns true if slide changed.
    pub fn tick_animation(&mut self) -> bool {
        let Some(ref mut a) = self.anim else {
            return false;
        };
        let elapsed = a.started.elapsed();
        let t = (elapsed.as_secs_f32() / a.duration.as_secs_f32()).clamp(0.0, 1.0);
        // OutCubic: 1 - (1 - t)^3
        let inv = 1.0 - t;
        let eased = 1.0 - inv * inv * inv;
        self.slide = a.start_val + (a.end_val - a.start_val) * eased;
        a.frames += 1;
        if t >= 1.0 {
            let frames = a.frames;
            let ms = elapsed.as_millis() as u64;
            let end_v = a.end_val;
            self.slide = end_v;
            self.anim = None;
            if end_v >= 1.0 {
                self.slide_stats = Some((frames, ms));
            }
        }
        true
    }

    pub fn enter_lock(&mut self) {
        self.state = LockState::Lock;
        self.dots = 0;
        self.power_menu = false;
        self.a11y_menu = false;
        self.hover = None;
        self.slide_to(0.0);
    }

    pub fn enter_signin(&mut self) {
        if matches!(self.state, LockState::Lock | LockState::Welcome | LockState::Bye) {
            self.state = LockState::SignIn;
        }
        self.slide_to(1.0);
    }

    pub fn menu_items(&self) -> Vec<&'static str> {
        let mut items = Vec::with_capacity(3);
        if self.sleep_ok {
            items.push("Sleep");
        }
        items.push("Shut down");
        items.push("Restart");
        items
    }

    pub fn hit(&self, px: f32, py: f32) -> Option<String> {
        // Popup menus take priority over underlying controls
        for (name, r) in &self.rects {
            if (name.starts_with("menu:") || name.starts_with("a11y:") || name.starts_with("osk:"))
                && r.contains(px, py)
            {
                return Some(name.clone());
            }
        }
        if let Some(r) = self.rects.get("menu") {
            if r.contains(px, py) {
                return Some("menu".to_string());
            }
        }
        if let Some(r) = self.rects.get("a11y_menu") {
            if r.contains(px, py) {
                return Some("a11y_menu".to_string());
            }
        }
        for (name, r) in &self.rects {
            if matches!(
                name.as_str(),
                "menu" | "a11y_menu" | "field" | "user:me" | "network"
            ) || name.starts_with("menu:")
                || name.starts_with("a11y:")
                || name.starts_with("osk:")
            {
                continue;
            }
            if r.contains(px, py) {
                return Some(name.clone());
            }
        }
        None
    }

    pub fn hit_for_cursor(&self, px: f32, py: f32) -> Option<String> {
        if let Some(h) = self.hit(px, py) {
            return Some(h);
        }
        if let Some(r) = self.rects.get("field") {
            if r.contains(px, py) {
                return Some("field".to_string());
            }
        }
        None
    }

    pub fn ui_state_json(
        &self,
        origin_x: i32,
        origin_y: i32,
        w: i32,
        h: i32,
        connected: bool,
        monitor_index: &str,
    ) -> UiStateJson {
        let mut rects_map = BTreeMap::new();
        for (k, r) in &self.rects {
            rects_map.insert(
                k.clone(),
                [
                    r.x.round() as i32 + origin_x,
                    r.y.round() as i32 + origin_y,
                    r.w.round() as i32,
                    r.h.round() as i32,
                ],
            );
        }
        UiStateJson {
            pid: std::process::id(),
            state: self.state.as_str().to_string(),
            slide: ((self.slide as f64) * 100.0).round() / 100.0,
            dots: self.dots,
            layout: self.layout.clone(),
            caps: self.caps,
            power_menu: self.power_menu,
            hover: self.hover.clone(),
            connected,
            slide_stats: self.slide_stats,
            note: self.note.clone(),
            info: self.info.clone(),
            wrong_text: self.wrong_text.clone(),
            bye_text: if self.state == LockState::Bye {
                self.bye_text.clone()
            } else {
                String::new()
            },
            monitor: [origin_x, origin_y, w, h],
            monitor_index: monitor_index.to_string(),
            rects: rects_map,
        }
    }

    fn ensure_layers(&mut self, w: u32, h: u32, eff_scale: f32) {
        let sk = (eff_scale * 100.0).round() as i32;
        let backdrop = graphics::backdrop_for(&self.cfg, None, self.explicit_background, &self.theme);
        let plain_signin_key = (
            self.cfg.signin_picture,
            self.theme.canvas,
            self.theme.accent,
        );
        if let Some(ref l) = self.layers {
            if l.w == w
                && l.h == h
                && l.scale_key == sk
                && l.backdrop == backdrop
                && l.plain_signin_key == plain_signin_key
            {
                return;
            }
        }
        let picture = graphics::render_backdrop(&backdrop, w, h);
        let lock_is_light = graphics::backdrop_is_light(&picture);
        let signin = if self.cfg.signin_picture {
            graphics::acrylic_blur(&picture, 60.0 * eff_scale)
        } else {
            graphics::plain_signin_bg_themed(&self.theme, w, h)
        };
        let signin_is_light = graphics::backdrop_is_light(&signin);
        let av_sz = (192.0 * eff_scale).round().max(16.0) as u32;
        let sm_sz = (48.0 * eff_scale).round().max(12.0) as u32;
        let avatar = graphics::render_avatar(&self.cfg.user_picture, av_sz);
        let small = graphics::render_avatar(&self.cfg.user_picture, sm_sz);
        let other = graphics::render_avatar("", sm_sz);
        self.layers = Some(CachedLayers {
            w,
            h,
            scale_key: sk,
            backdrop,
            plain_signin_key,
            lock_is_light,
            signin_is_light,
            picture,
            signin,
            avatar,
            small,
            other,
        });
    }

    /// Render the complete lock screen frame into `surf` with zero flicker.
    /// `eff_scale` is the physical scale for the target surface (usually `self.scale`, or scaled
    /// proportionally in a smaller preview window).
    pub fn render(&mut self, surf: &mut ShmSurface, text: &mut TextEngine, eff_scale: f32) {
        let w = surf.width();
        let h = surf.height();
        if w == 0 || h == 0 {
            return;
        }
        let mode = if self.cfg.smooth_text {
            TextMode::Smooth
        } else {
            TextMode::HardPixel
        };
        text.set_mode(mode);

        self.ensure_layers(w, h, eff_scale);
        self.rects.clear();

        let e = self.slide.clamp(0.0, 1.0);
        if e > 0.0 {
            if let Some(ref l) = self.layers {
                graphics::blit_bgra_offset(surf, &l.signin, 0);
            }
            if self.high_contrast {
                surf.blend_rect(0, 0, w as i32, h as i32, (0, 0, 0), 140);
            }
            let op = (e * 1.3).min(1.0);
            self.paint_signin(surf, text, eff_scale, op);
        }

        if e < 1.0 {
            let offset_y = -(e * h as f32).round() as i32;
            if let Some(ref l) = self.layers {
                graphics::blit_bgra_offset(surf, &l.picture, offset_y);
            }
            if self.high_contrast {
                surf.blend_rect(0, offset_y, w as i32, h as i32, (0, 0, 0), 90);
            }
            self.paint_lock_text(surf, text, eff_scale, offset_y);
        }

        if self.software_cursor && e > 0.0 {
            if let Some((cx, cy)) = self.cursor_pos {
                graphics::draw_software_cursor(surf, cx, cy, eff_scale);
            }
        }
    }

    fn text_boost(&self) -> f32 {
        if self.large_text { 1.22 } else { 1.0 }
    }

    fn box_radius(&self, s: f32, modern_px: f32) -> f32 {
        if self.theme.rounded && !self.high_contrast {
            (modern_px * s).round().max(2.0)
        } else {
            0.0
        }
    }

    fn fill_box_alpha(surf: &mut ShmSurface, r: FRect, radius: f32, rgb: Rgb, alpha_01: f32) {
        let x = r.x.round() as i32;
        let y = r.y.round() as i32;
        let w = r.w.round().max(0.0) as i32;
        let h = r.h.round().max(0.0) as i32;
        if radius >= 1.0 {
            modern_ui::fill_rounded_rect_alpha(surf, x, y, w, h, radius.round() as i32, rgb, alpha_01);
        } else {
            surf.blend_rect(x, y, w, h, rgb, (alpha_01.clamp(0.0, 1.0) * 255.0).round() as u8);
        }
    }

    fn stroke_box(surf: &mut ShmSurface, r: FRect, radius: f32, thick: i32, rgb: Rgb) {
        let x = r.x.round() as i32;
        let y = r.y.round() as i32;
        let w = r.w.round().max(0.0) as i32;
        let h = r.h.round().max(0.0) as i32;
        if radius >= 1.0 {
            modern_ui::stroke_rounded_rect(surf, x, y, w, h, radius.round() as i32, thick, rgb);
        } else {
            surf.stroke_rect(x, y, w, h, thick, rgb);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_shadow_text(
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        pos: (f32, f32, i32),
        s: &str,
        logical_px: f32,
        scale: f32,
        role: FontRole,
        light_bg: bool,
    ) {
        let (x, baseline_y, max_x) = pos;
        let (fg, shadow) = if light_bg {
            ((20, 22, 28), (255, 255, 255))
        } else {
            ((255, 255, 255), (8, 12, 20))
        };
        let offsets = [(0.0, 0.5), (0.5, 0.5), (0.0, 1.0)];
        for (dx, dy) in offsets {
            surf.draw_text(
                text,
                (x + dx * scale).round() as i32,
                (baseline_y + dy * scale).round() as i32,
                max_x,
                s,
                logical_px,
                scale,
                role,
                shadow,
            );
        }
        surf.draw_text(
            text,
            x.round() as i32,
            baseline_y.round() as i32,
            max_x,
            s,
            logical_px,
            scale,
            role,
            fg,
        );
    }

    fn paint_brand_corner(
        &self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        s: f32,
        offset_y: i32,
        light_bg: bool,
    ) {
        let x = (48.0 * s).round() as i32;
        let y = (34.0 * s).round() as i32 + offset_y;
        let sz = (28.0 * s).round().max(10.0) as i32;
        // Strict 90-degree sharp-corner 3x3 NFUA emblem (Rule #1)
        dialogs::draw_nfua_logo_3x3(surf, x, y, sz);
        let (asc, _, lh) = text.line_metrics(15.0, s, FontRole::UiBold);
        let ty = y + (sz - lh) / 2 + asc;
        let brand_bg = if light_bg { (245, 240, 232) } else { (10, 14, 24) };
        let brand_col = if self.high_contrast {
            (255, 214, 10)
        } else {
            theme::ensure_visible_on_bg(self.theme.accent, brand_bg, 3.5)
        };
        surf.draw_text(
            text,
            x + sz + (10.0 * s).round() as i32,
            ty,
            surf.width() as i32,
            "NFUA OS",
            15.0,
            s,
            FontRole::UiBold,
            brand_col,
        );
    }

    fn paint_lock_text(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        s: f32,
        offset_y: i32,
    ) {
        if self.secondary {
            return;
        }
        let w = surf.width() as f32;
        let h = surf.height() as f32;
        let boost = self.text_boost();
        let light_bg = self
            .layers
            .as_ref()
            .map(|l| l.lock_is_light)
            .unwrap_or(false)
            && !self.high_contrast;
        let ink = if light_bg { (20, 22, 28) } else { (255, 255, 255) };

        self.paint_brand_corner(surf, text, s, offset_y, light_bg);

        let now = self.fixed_clock.unwrap_or_else(FixedClock::now_local);
        let left = 48.0 * s;
        let date_base = h - 98.0 * s + offset_y as f32;
        let (time_str, ampm) = now.format_time(self.cfg.clock_24h);
        let clock_lpx = 120.0 * boost;
        let date_lpx = 40.0 * boost;

        let (date_asc, _, _) = text.line_metrics(date_lpx, s, FontRole::UiRegular);
        let time_base = if self.cfg.show_date {
            let date_str = now.format_date();
            Self::draw_shadow_text(
                surf,
                text,
                (left + 4.0 * s, date_base, w as i32),
                &date_str,
                date_lpx,
                s,
                FontRole::UiRegular,
                light_bg,
            );
            date_base - date_asc as f32 - 12.0 * s
        } else {
            date_base
        };

        Self::draw_shadow_text(
            surf,
            text,
            (left, time_base, w as i32),
            &time_str,
            clock_lpx,
            s,
            FontRole::UiRegular,
            light_bg,
        );

        if let Some(sfx) = ampm {
            let tw = text.measure_width(&time_str, clock_lpx, s, FontRole::UiRegular) as f32;
            Self::draw_shadow_text(
                surf,
                text,
                (left + tw + 10.0 * s, time_base, w as i32),
                sfx,
                date_lpx,
                s,
                FontRole::UiRegular,
                light_bg,
            );
        }

        if self.cfg.show_network {
            let bx = w - (24.0 + 48.0) * s;
            let by = h - (24.0 + 48.0) * s + offset_y as f32;
            graphics::draw_network_icon_col(
                surf,
                bx + 24.0 * s,
                by + 24.0 * s,
                s,
                self.net_up,
                ink,
                1.0,
            );
        }
    }

    fn hover_box(&self, surf: &mut ShmSurface, r: FRect, name: &str, s: f32, op: f32, light_bg: bool) {
        if self.hover.as_deref() == Some(name) {
            let base_a = if self.pressed.as_deref() == Some(name) {
                64.0 / 255.0
            } else {
                42.0 / 255.0
            };
            let fill = if self.high_contrast {
                (255, 255, 255)
            } else if light_bg {
                (24, 28, 38)
            } else {
                (255, 255, 255)
            };
            let rad = self.box_radius(s, 8.0);
            Self::fill_box_alpha(surf, r, rad, fill, (base_a * op).clamp(0.0, 1.0));
        }
    }

    fn paint_signin(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        s: f32,
        op: f32,
    ) {
        if self.secondary {
            return;
        }
        let w = surf.width() as f32;
        let h = surf.height() as f32;
        let cx = w * 0.5;
        let boost = self.text_boost();
        let light_bg = self
            .layers
            .as_ref()
            .map(|l| l.signin_is_light)
            .unwrap_or(false)
            && !self.high_contrast;
        let ink = if light_bg { (20, 22, 28) } else { (255, 255, 255) };

        self.paint_brand_corner(surf, text, s, 0, light_bg);

        let av_w = self.layers.as_ref().map(|l| l.avatar.w as f32).unwrap_or(192.0 * s);
        let av_h = self.layers.as_ref().map(|l| l.avatar.h as f32).unwrap_or(192.0 * s);
        let top = h * 0.5 - (192.0 + 24.0 + 52.0 + 32.0 + 32.0) * s * 0.5 - 24.0 * s;

        if let Some(ref l) = self.layers {
            graphics::blit_rgba_alpha(
                surf,
                &l.avatar,
                (cx - av_w * 0.5).round() as i32,
                top.round() as i32,
                op,
            );
        }

        // User name centered below avatar
        let name_lpx = 40.0 * boost;
        let name_top = top + av_h + 18.0 * s;
        let (na, _, _) = text.line_metrics(name_lpx, s, FontRole::UiRegular);
        // A long display name is elided with "…" instead of running off both screen edges.
        let name_label = fit_label(text, &self.user_name, w - 48.0 * s, name_lpx, s);
        let nw = text.measure_width(&name_label, name_lpx, s, FontRole::UiRegular) as f32;
        surf.draw_text(
            text,
            (cx - nw * 0.5).round() as i32,
            (name_top + na as f32).round() as i32,
            w as i32,
            &name_label,
            name_lpx,
            s,
            FontRole::UiRegular,
            ink,
        );

        let row = name_top + 56.0 * s + 28.0 * s;
        let field_w = 264.0 * s;
        let btn = 32.0 * s;
        let x0 = cx - (field_w + btn) * 0.5;

        match self.state {
            LockState::Wrong => {
                self.paint_error(surf, text, cx, row, w, s, op, boost, ink, light_bg);
            }
            LockState::Welcome | LockState::Bye => {
                let msg = if self.state == LockState::Welcome {
                    i18n::tr("Welcome")
                } else {
                    self.bye_text.as_str()
                };
                let mlpx = 28.0 * boost;
                let (ma, _, _) = text.line_metrics(mlpx, s, FontRole::UiRegular);
                let mw = text.measure_width(msg, mlpx, s, FontRole::UiRegular) as f32;
                surf.draw_text(
                    text,
                    (cx - mw * 0.5).round() as i32,
                    (row - 6.0 * s + ma as f32).round() as i32,
                    w as i32,
                    msg,
                    mlpx,
                    s,
                    FontRole::UiRegular,
                    ink,
                );
            }
            _ => {
                let field_r = FRect::new(x0, row, field_w, btn);
                let arrow_r = FRect::new(x0 + field_w, row, btn, btn);
                self.paint_field(surf, text, field_r, arrow_r, s, op, boost);

                let show_info = !self.info.is_empty()
                    && self.info_until.map(|u| Instant::now() < u).unwrap_or(true);
                if show_info {
                    let info_lpx = 15.0 * boost;
                    self.draw_wrapped_centered(
                        surf,
                        text,
                        48.0 * s,
                        row + btn + 36.0 * s,
                        w - 96.0 * s,
                        &self.info.clone(),
                        info_lpx,
                        s,
                        ink,
                    );
                }
            }
        }

        // Bottom-right controls (right to left): Power, Accessibility, Network, Layout
        let y = h - (24.0 + 48.0) * s;
        let mut x = w - 24.0 * s;
        let mut items: Vec<(&str, f32)> = Vec::with_capacity(4);
        if self.cfg.show_power {
            items.push(("power", 48.0));
        }
        items.push(("a11y", 48.0));
        if self.cfg.show_network {
            items.push(("network", 48.0));
        }
        items.push(("layout", 56.0));

        for (name, logical_w) in items {
            let bw = logical_w * s;
            let bx = x - bw;
            let r = FRect::new(bx, y, bw, 48.0 * s);
            x = bx;
            self.rects.insert(name.to_string(), r);
            if name != "network" {
                self.hover_box(surf, r, name, s, op, light_bg);
            }
            match name {
                "power" => graphics::draw_power_icon_col(surf, r.cx(), r.cy(), s, ink, op),
                "a11y" => graphics::draw_a11y_icon_col(surf, r.cx(), r.cy(), s, ink, op),
                "network" => {
                    graphics::draw_network_icon_col(surf, r.cx(), r.cy(), s, self.net_up, ink, op)
                }
                _ => {
                    let lpx = 15.0 * boost;
                    let (la, _, lh) = text.line_metrics(lpx, s, FontRole::UiRegular);
                    let lw = text.measure_width(&self.layout, lpx, s, FontRole::UiRegular) as f32;
                    surf.draw_text(
                        text,
                        (r.cx() - lw * 0.5).round() as i32,
                        (r.y + (r.h - lh as f32) * 0.5 + la as f32).round() as i32,
                        w as i32,
                        &self.layout,
                        lpx,
                        s,
                        FontRole::UiRegular,
                        ink,
                    );
                }
            }
        }

        if self.cfg.show_switch_user {
            self.paint_users(surf, text, s, op, boost, ink, light_bg);
        }
        if self.osk_visible {
            self.paint_osk(surf, text, s, op);
        }
        if self.power_menu {
            if let Some(pr) = self.rects.get("power").copied() {
                self.paint_power_menu(surf, text, pr, s, boost);
            }
        }
        if self.a11y_menu {
            if let Some(ar) = self.rects.get("a11y").copied() {
                self.paint_a11y_menu(surf, text, ar, s, boost);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_users(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        s: f32,
        op: f32,
        boost: f32,
        ink: Rgb,
        light_bg: bool,
    ) {
        let h = surf.height() as f32;
        let other_label = crate::strings::other_user_label(i18n::current_locale()).to_string();
        let mut rows = vec![("user:me", self.user_name.clone(), true)];
        if self.dm_switch_available {
            rows.push(("user:other", other_label, false));
        } else {
            self.rects.remove("user:other");
        }
        let mut y = h - 24.0 * s - 64.0 * s * rows.len() as f32;
        let lpx = 15.0 * boost;
        let (la, _, lh) = text.line_metrics(lpx, s, FontRole::UiRegular);
        let rad = self.box_radius(s, 8.0);

        for (name, label, is_me) in rows {
            let r = FRect::new(24.0 * s, y, 280.0 * s, 64.0 * s);
            self.rects.insert(name.to_string(), r);
            if is_me {
                let tile_bg = if self.high_contrast {
                    (255, 255, 255)
                } else {
                    self.theme.card2
                };
                let tile_alpha = if self.high_contrast { 50.0 / 255.0 } else { 0.80 };
                Self::fill_box_alpha(surf, r, rad, tile_bg, (tile_alpha * op).clamp(0.0, 1.0));
                if !self.high_contrast {
                    let bar_w = (4.0 * s).round().max(2.0);
                    let bar_r = FRect::new(r.x, r.y + 10.0 * s, bar_w, r.h - 20.0 * s);
                    Self::fill_box_alpha(
                        surf,
                        bar_r,
                        if self.theme.rounded { bar_w * 0.5 } else { 0.0 },
                        self.theme.accent,
                        op,
                    );
                }
            } else {
                self.hover_box(surf, r, name, s, op, light_bg);
            }
            if let Some(ref l) = self.layers {
                let pic = if is_me { &l.small } else { &l.other };
                graphics::blit_rgba_alpha(
                    surf,
                    pic,
                    (r.x + 12.0 * s).round() as i32,
                    (r.y + 8.0 * s).round() as i32,
                    op,
                );
            }
            let row_ink = if is_me && !self.high_contrast {
                self.theme.text
            } else {
                ink
            };
            // Elide to the tile so a long name ends in "…" instead of a glyph cut in half.
            let label = fit_label(text, &label, r.w - 80.0 * s, lpx, s);
            surf.draw_text(
                text,
                (r.x + 70.0 * s).round() as i32,
                (r.y + (r.h - lh as f32) * 0.5 + la as f32).round() as i32,
                (r.right() - 8.0 * s).round() as i32,
                &label,
                lpx,
                s,
                FontRole::UiRegular,
                row_ink,
            );
            y += 64.0 * s;
        }

        if !self.note.is_empty() && self.note_until.map(|u| Instant::now() < u).unwrap_or(true) {
            let top = h - 24.0 * s - 64.0 * s * 2.0;
            self.paint_tooltip(surf, text, 24.0 * s, top - 40.0 * s, &self.note.clone(), s, boost);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_field(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        field: FRect,
        arrow: FRect,
        s: f32,
        op: f32,
        boost: f32,
    ) {
        let busy = self.state == LockState::Busy;
        self.rects.insert("field".to_string(), field);
        self.rects.insert("arrow".to_string(), arrow);

        let rad = self.box_radius(s, 8.0);
        let (field_fg, ph_col, caret_col, arrow_glyph_col) = if self.high_contrast {
            surf.fill_rect(
                field.x.round() as i32,
                field.y.round() as i32,
                field.w.round() as i32,
                field.h.round() as i32,
                (0, 0, 0),
            );
            surf.stroke_rect(
                field.x.round() as i32,
                field.y.round() as i32,
                field.w.round() as i32,
                field.h.round() as i32,
                (2.0 * s).round().max(1.0) as i32,
                (255, 214, 10),
            );
            surf.fill_rect(
                arrow.x.round() as i32,
                arrow.y.round() as i32,
                arrow.w.round() as i32,
                arrow.h.round() as i32,
                self.theme.accent,
            );
            (
                (255, 255, 255),
                (220, 220, 220),
                (255, 214, 10),
                self.theme.accent_ink,
            )
        } else {
            let field_bg = self.theme.card2;
            let fa = if busy { 0.65 } else { 0.94 };
            Self::fill_box_alpha(surf, field, rad, field_bg, (fa * op).clamp(0.0, 1.0));
            let focus_or_hover = self.dots > 0 || self.hover.as_deref() == Some("field");
            let border_col = if focus_or_hover {
                self.theme.accent
            } else {
                self.theme.border_strong
            };
            Self::stroke_box(surf, field, rad, s.round().max(1.0) as i32, border_col);

            let arrow_hovered = matches!(self.hover.as_deref(), Some("arrow"))
                || matches!(self.pressed.as_deref(), Some("arrow"));
            let arrow_bg = if arrow_hovered {
                self.theme.accent
            } else {
                modern_ui::mix_rgb(self.theme.card, self.theme.accent, 0.28)
            };
            let aa = if self.pressed.as_deref() == Some("arrow") {
                1.0
            } else if arrow_hovered {
                0.92
            } else {
                0.85
            };
            Self::fill_box_alpha(surf, arrow, rad, arrow_bg, (aa * op).clamp(0.0, 1.0));
            Self::stroke_box(surf, arrow, rad, s.round().max(1.0) as i32, border_col);

            let fg = theme::ensure_visible_on_bg(self.theme.text, field_bg, 4.5);
            let ph = theme::ensure_visible_on_bg(self.theme.muted, field_bg, 3.2);
            let glyph = if arrow_hovered {
                self.theme.accent_ink
            } else {
                theme::contrast_ink(arrow_bg)
            };
            (fg, ph, fg, glyph)
        };

        graphics::draw_submit_arrow_col(surf, arrow.cx(), arrow.cy(), s, arrow_glyph_col, op);

        let pad = 10.0 * s;
        let caret_x = if self.dots == 0 {
            let lpx = 15.0 * boost;
            let (la, _, lh) = text.line_metrics(lpx, s, FontRole::UiRegular);
            surf.draw_text(
                text,
                (field.x + pad).round() as i32,
                (field.y + (field.h - lh as f32) * 0.5 + la as f32).round() as i32,
                (field.right() - 4.0 * s).round() as i32,
                i18n::tr("Password"),
                lpx,
                s,
                FontRole::UiRegular,
                ph_col,
            );
            field.x + pad
        } else {
            let d = 7.0 * s;
            let pitch = 10.0 * s;
            let max_n = ((field.w - pad * 2.0) / pitch).floor().max(1.0) as usize;
            let n = self.dots.min(max_n);
            for i in 0..n {
                let dcx = field.x + pad + (i as f32) * pitch + d * 0.5;
                graphics::draw_circle_aa(surf, dcx, field.cy(), d * 0.5, field_fg, op);
            }
            field.x + pad + (n as f32) * pitch + 1.0 * s
        };

        if !busy {
            surf.fill_rect(
                caret_x.round() as i32,
                (field.cy() - 9.0 * s).round() as i32,
                s.round().max(1.0) as i32,
                (18.0 * s).round().max(2.0) as i32,
                caret_col,
            );
        }

        if self.caps {
            self.paint_tooltip(
                surf,
                text,
                field.x,
                field.bottom() + 6.0 * s,
                i18n::tr("Caps Lock is on"),
                s,
                boost,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_tooltip(
        &self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        x: f32,
        y: f32,
        msg: &str,
        s: f32,
        boost: f32,
    ) {
        let lpx = 12.0 * boost;
        let (la, _, lh) = text.line_metrics(lpx, s, FontRole::UiRegular);
        let tw = text.measure_width(msg, lpx, s, FontRole::UiRegular) as f32;
        let pad_x = 8.0 * s;
        let pad_y = 5.0 * s;
        let r = FRect::new(x, y, tw + pad_x * 2.0, lh as f32 + pad_y * 2.0);
        let rad = self.box_radius(s, 6.0);
        let (bg, border, fg) = if self.high_contrast {
            ((0, 0, 0), (255, 214, 10), (255, 255, 255))
        } else {
            (self.theme.card2, self.theme.border_strong, self.theme.text)
        };
        Self::fill_box_alpha(surf, r, rad, bg, 0.96);
        Self::stroke_box(surf, r, rad, s.round().max(1.0) as i32, border);
        surf.draw_text(
            text,
            (r.x + pad_x).round() as i32,
            (r.y + pad_y).round() as i32 + la,
            r.right().round() as i32,
            msg,
            lpx,
            s,
            FontRole::UiRegular,
            fg,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_error(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        cx: f32,
        row: f32,
        w: f32,
        s: f32,
        op: f32,
        boost: f32,
        ink: Rgb,
        _light_bg: bool,
    ) {
        let msg = if self.wrong_text.is_empty() {
            i18n::tr(WRONG_TEXT).to_string()
        } else {
            self.wrong_text.clone()
        };
        let lpx = 15.0 * boost;
        let text_h = self.draw_wrapped_centered(
            surf,
            text,
            48.0 * s,
            row - 8.0 * s,
            w - 96.0 * s,
            &msg,
            lpx,
            s,
            ink,
        );
        let extra = (text_h - 24.0 * s).max(0.0);
        let b = FRect::new(cx - 148.0 * s, row + 32.0 * s + extra, 296.0 * s, 32.0 * s);
        self.rects.insert("ok".to_string(), b);
        let hovered = self.hover.as_deref() == Some("ok");
        let pressed = self.pressed.as_deref() == Some("ok");
        let rad = self.box_radius(s, 8.0);
        let (btn_bg, btn_border, btn_fg) = if self.high_contrast {
            (
                if pressed || hovered { self.theme.accent } else { (0, 0, 0) },
                (255, 214, 10),
                if pressed || hovered { self.theme.accent_ink } else { (255, 255, 255) },
            )
        } else if pressed {
            (self.theme.accent, self.theme.accent, self.theme.accent_ink)
        } else if hovered {
            (self.theme.hover, self.theme.accent, self.theme.text)
        } else {
            (self.theme.card2, self.theme.border_strong, self.theme.text)
        };
        Self::fill_box_alpha(surf, b, rad, btn_bg, (0.94 * op).clamp(0.0, 1.0));
        Self::stroke_box(surf, b, rad, (2.0 * s).round().max(1.0) as i32, btn_border);

        let ok_lbl = i18n::tr("OK");
        let (la, _, lh) = text.line_metrics(lpx, s, FontRole::UiRegular);
        let ow = text.measure_width(ok_lbl, lpx, s, FontRole::UiRegular) as f32;
        surf.draw_text(
            text,
            (b.cx() - ow * 0.5).round() as i32,
            (b.y + (b.h - lh as f32) * 0.5 + la as f32).round() as i32,
            w as i32,
            ok_lbl,
            lpx,
            s,
            FontRole::UiRegular,
            btn_fg,
        );
    }

    fn paint_power_menu(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        power: FRect,
        s: f32,
        boost: f32,
    ) {
        let items = self.menu_items();
        let lpx = 15.0 * boost;
        let max_lw = items
            .iter()
            .map(|t| text.measure_width(i18n::tr(t), lpx, s, FontRole::UiRegular))
            .max()
            .unwrap_or(0) as f32;
        let ih = 40.0 * s;
        let mw = (200.0 * s).max(max_lw + 36.0 * s);
        let mh = ih * items.len() as f32 + 16.0 * s;
        let r = FRect::new(power.right() - mw, power.y - 8.0 * s - mh, mw, mh);
        self.rects.insert("menu".to_string(), r);
        let rad = self.box_radius(s, 10.0);
        let (bg, border, fg, hover_bg) = if self.high_contrast {
            ((0, 0, 0), (255, 214, 10), (255, 255, 255), (40, 40, 40))
        } else {
            (self.theme.card, self.theme.border_strong, self.theme.text, self.theme.hover)
        };
        Self::fill_box_alpha(surf, r, rad, bg, 0.96);
        Self::stroke_box(surf, r, rad, s.round().max(1.0) as i32, border);
        let item_rad = self.box_radius(s, 6.0);
        let (la, _, lh) = text.line_metrics(lpx, s, FontRole::UiRegular);
        for (i, t) in items.iter().enumerate() {
            let ir = FRect::new(r.x + 6.0 * s, r.y + 8.0 * s + (i as f32) * ih, mw - 12.0 * s, ih);
            let key = format!("menu:{t}");
            self.rects.insert(key.clone(), ir);
            if self.hover.as_deref() == Some(key.as_str()) {
                Self::fill_box_alpha(surf, ir, item_rad, hover_bg, 0.95);
            }
            let lbl = i18n::tr(t);
            surf.draw_text(
                text,
                (ir.x + 12.0 * s).round() as i32,
                (ir.y + (ir.h - lh as f32) * 0.5 + la as f32).round() as i32,
                ir.right().round() as i32,
                lbl,
                lpx,
                s,
                FontRole::UiRegular,
                fg,
            );
        }
    }

    fn paint_a11y_menu(
        &mut self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        anchor: FRect,
        s: f32,
        boost: f32,
    ) {
        let items = [
            ("a11y:contrast", i18n::tr("High Contrast"), self.high_contrast),
            ("a11y:large_text", i18n::tr("Large Text"), self.large_text),
            ("a11y:osk", i18n::tr("On-Screen Keyboard"), self.osk_visible),
        ];
        let lpx = 14.0 * boost;
        let max_lw = items
            .iter()
            .map(|(_, label, _)| {
                let txt = format!("✓  {label}");
                text.measure_width(&txt, lpx, s, FontRole::UiRegular)
            })
            .max()
            .unwrap_or(0) as f32;
        let ih = 40.0 * s;
        let mw = (236.0 * s).max(max_lw + 36.0 * s);
        let mh = ih * items.len() as f32 + 16.0 * s;
        let r = FRect::new(anchor.right() - mw, anchor.y - 8.0 * s - mh, mw, mh);
        self.rects.insert("a11y_menu".to_string(), r);
        let rad = self.box_radius(s, 10.0);
        let (bg, border, fg, hover_bg) = if self.high_contrast {
            ((0, 0, 0), (255, 214, 10), (255, 255, 255), (40, 40, 40))
        } else {
            (self.theme.card, self.theme.border_strong, self.theme.text, self.theme.hover)
        };
        Self::fill_box_alpha(surf, r, rad, bg, 0.96);
        Self::stroke_box(surf, r, rad, s.round().max(1.0) as i32, border);
        let item_rad = self.box_radius(s, 6.0);
        let (la, _, lh) = text.line_metrics(lpx, s, FontRole::UiRegular);
        for (i, (key, label, active)) in items.iter().enumerate() {
            let ir = FRect::new(r.x + 6.0 * s, r.y + 8.0 * s + (i as f32) * ih, mw - 12.0 * s, ih);
            self.rects.insert((*key).to_string(), ir);
            if self.hover.as_deref() == Some(*key) {
                Self::fill_box_alpha(surf, ir, item_rad, hover_bg, 0.95);
            }
            if *active {
                let bar_w = (3.5 * s).round().max(2.0);
                let bar_r = FRect::new(ir.x + 2.0 * s, ir.y + 8.0 * s, bar_w, ir.h - 16.0 * s);
                Self::fill_box_alpha(
                    surf,
                    bar_r,
                    if self.theme.rounded { bar_w * 0.5 } else { 0.0 },
                    if self.high_contrast { (255, 214, 10) } else { self.theme.accent },
                    1.0,
                );
            }
            let text_str = if *active {
                format!("✓  {label}")
            } else {
                format!("    {label}")
            };
            surf.draw_text(
                text,
                (ir.x + 12.0 * s).round() as i32,
                (ir.y + (ir.h - lh as f32) * 0.5 + la as f32).round() as i32,
                ir.right().round() as i32,
                &text_str,
                lpx,
                s,
                FontRole::UiRegular,
                fg,
            );
        }
    }

    fn paint_osk(&mut self, surf: &mut ShmSurface, text: &mut TextEngine, s: f32, op: f32) {
        let w = surf.width() as f32;
        let h = surf.height() as f32;
        let kw = 520.0 * s;
        let kh = 156.0 * s;
        let kx = (w - kw) * 0.5;
        let ky = h - kh - 84.0 * s;
        let panel_r = FRect::new(kx, ky, kw, kh);
        let rad = self.box_radius(s, 12.0);
        let key_rad = self.box_radius(s, 6.0);
        let (panel_bg, border, key_bg, key_hover, key_fg) = if self.high_contrast {
            ((0, 0, 0), (255, 214, 10), (28, 28, 28), (64, 64, 64), (255, 255, 255))
        } else {
            (
                self.theme.canvas,
                self.theme.border_strong,
                self.theme.card2,
                self.theme.hover,
                self.theme.text,
            )
        };
        Self::fill_box_alpha(surf, panel_r, rad, panel_bg, (0.94 * op).clamp(0.0, 1.0));
        Self::stroke_box(surf, panel_r, rad, s.round().max(1.0) as i32, border);
        let rows: &[&[&str]] = &[
            &["1", "2", "3", "4", "5", "6", "7", "8", "9", "0", "⌫"],
            &["Q", "W", "E", "R", "T", "Y", "U", "I", "O", "P"],
            &["A", "S", "D", "F", "G", "H", "J", "K", "L", "↵"],
        ];
        let pad = 8.0 * s;
        let gap = 6.0 * s;
        let row_h = (kh - pad * 2.0 - gap * 2.0) / 3.0;
        let (la, _, lh) = text.line_metrics(13.0, s, FontRole::UiRegular);
        for (ri, row) in rows.iter().enumerate() {
            let n = row.len() as f32;
            let btn_w = (kw - pad * 2.0 - gap * (n - 1.0)) / n;
            let ry = ky + pad + (ri as f32) * (row_h + gap);
            for (ci, key) in row.iter().enumerate() {
                let rx = kx + pad + (ci as f32) * (btn_w + gap);
                let kr = FRect::new(rx, ry, btn_w, row_h);
                let id = format!("osk:{key}");
                self.rects.insert(id.clone(), kr);
                let is_enter = *key == "↵";
                let (fill, fg) = if is_enter {
                    (self.theme.accent, self.theme.accent_ink)
                } else if self.hover.as_deref() == Some(id.as_str()) {
                    (key_hover, key_fg)
                } else {
                    (key_bg, key_fg)
                };
                Self::fill_box_alpha(surf, kr, key_rad, fill, op);
                let tw = text.measure_width(key, 13.0, s, FontRole::UiRegular) as f32;
                surf.draw_text(
                    text,
                    (kr.cx() - tw * 0.5).round() as i32,
                    (kr.y + (kr.h - lh as f32) * 0.5 + la as f32).round() as i32,
                    kr.right().round() as i32,
                    key,
                    13.0,
                    s,
                    FontRole::UiRegular,
                    fg,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_wrapped_centered(
        &self,
        surf: &mut ShmSurface,
        text: &mut TextEngine,
        x: f32,
        y: f32,
        max_w: f32,
        msg: &str,
        lpx: f32,
        s: f32,
        rgb: (u8, u8, u8),
    ) -> f32 {
        let (la, _, lh) = text.line_metrics(lpx, s, FontRole::UiRegular);
        let line_step = (lh as f32 * 1.15).max(1.0);
        let mut lines: Vec<String> = Vec::new();
        for para in msg.split('\n') {
            let mut cur = String::new();
            for word in para.split_whitespace() {
                let cand = if cur.is_empty() {
                    word.to_string()
                } else {
                    format!("{cur} {word}")
                };
                if text.measure_width(&cand, lpx, s, FontRole::UiRegular) as f32 <= max_w
                    || cur.is_empty()
                {
                    cur = cand;
                } else {
                    lines.push(cur);
                    cur = word.to_string();
                }
            }
            if !cur.is_empty() || para.is_empty() {
                lines.push(cur);
            }
        }
        let mut cy = y;
        for line in &lines {
            let lw = text.measure_width(line, lpx, s, FontRole::UiRegular) as f32;
            let lx = x + (max_w - lw) * 0.5;
            surf.draw_text(
                text,
                lx.round() as i32,
                (cy + la as f32).round() as i32,
                (x + max_w).round() as i32,
                line,
                lpx,
                s,
                FontRole::UiRegular,
                rgb,
            );
            cy += line_step;
        }
        lines.len() as f32 * line_step
    }
}
