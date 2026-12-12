//! Modern C6 — Titanium Neon MIT-SHM renderer and hit-testing engine for NFUA Security.
//!
//! Built on `nfua_common_rs::modern_ui` (Code C plush rounded shapes + Titanium Neon
//! high-contrast dark & crisp light surfaces) with responsive 2/1-column security tiles,
//! Hero Security Shield banner, pill navigation sidebar with 4 lpx active bar,
//! modernized detail cards with toggle switches, and HiDPI clarity (100%–200%+).

use crate::checks::{self, Tile, BAD, GOOD, OFF, ORDER, UNKNOWN, WARN};
use crate::icons::{IconKind, SecurityIcons};
use crate::launch;
use crate::probes::Probe;
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::blit_rgba_to_bgra;
use nfua_common_rs::modern_ui::{
    draw_card, draw_toggle_switch, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme;
use std::borrow::Cow;
use std::collections::HashMap;

pub const WIN_DEFAULT_W: i32 = 1160;
pub const WIN_DEFAULT_H: i32 = 760;
pub const NAV_WIDTH: i32 = 228;
pub const TILE_MIN_W: i32 = 310;
pub const TILE_MIN_H: i32 = 166;
pub const MAX_COLUMNS: usize = 2;
pub const SCROLLBAR_W: i32 = 12;

pub type Rgb = (u8, u8, u8);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HitTarget {
    NavItem(usize),
    RefreshBtn,
    ThemeBtn,
    AboutBtn,
    TileBody(String),
    TileFixBtn(String),
    TileDismissBtn(String),
    DismissedToggle,
    AreaFixBtn(String),
    AreaDismissBtn(String),
    AreaMoreLink(String, usize),
    ScrollThumb,
    ScrollTrack,
}

#[derive(Debug, Clone)]
pub struct HitBox {
    pub rect: Rect,
    pub target: HitTarget,
    pub enabled: bool,
}

#[derive(Debug, Default)]
pub struct FrameLayout {
    pub hits: Vec<HitBox>,
    pub theme_btn_rect: Option<Rect>,
    pub columns: usize,
    pub content_h: i32,
    pub viewport_y: i32,
    pub viewport_h: i32,
    pub scroll_max: i32,
    pub vscroll: Option<VScrollbar>,
    pub scroll_track_rect: Option<Rect>,
    pub scroll_thumb_rect: Option<Rect>,
}

impl FrameLayout {
    /// Return topmost hit at `(x, y)` (buttons checked before enclosing tile body).
    pub fn hit_test(&self, x: i32, y: i32) -> Option<&HitBox> {
        self.hits.iter().rev().find(|h| h.rect.contains(x, y))
    }

    /// The hover target for a pointer position in this (freshly rendered) layout.
    /// Used after wheel / keyboard scrolling and layout shifts, which move content under
    /// a pointer that did not move, so the highlight follows what is really under it.
    pub fn hover_at(&self, pointer: Option<(i32, i32)>) -> Option<HitTarget> {
        let (x, y) = pointer?;
        self.hit_test(x, y).map(|h| h.target.clone())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub tok: ModernTokens,
    pub window: Rgb,
    pub nav: Rgb,
    pub nav_hover: Rgb,
    pub nav_sel: Rgb,
    pub nav_sel_border: Rgb,
    pub nav_sel_text: Rgb,
    pub text: Rgb,
    pub text_dim: Rgb,
    pub text_disabled: Rgb,
    pub heading: Rgb,
    pub tile: Rgb,
    pub tile_hover: Rgb,
    pub tile_line: Rgb,
    pub tile_line_hover: Rgb,
    pub good: Rgb,
    pub warn: Rgb,
    pub bad: Rgb,
    pub off: Rgb,
    pub pill_good_bg: Rgb,
    pub pill_good_fg: Rgb,
    pub pill_warn_bg: Rgb,
    pub pill_warn_fg: Rgb,
    pub pill_bad_bg: Rgb,
    pub pill_bad_fg: Rgb,
    pub pill_off_bg: Rgb,
    pub pill_off_fg: Rgb,
    pub pill_dis_bg: Rgb,
    pub pill_dis_fg: Rgb,
    pub gate_bg: Rgb,
    pub gate_border: Rgb,
    pub gate_text: Rgb,
    pub accent: Rgb,
    pub accent_ink: Rgb,
    pub accent_hover: Rgb,
    pub link: Rgb,
    pub button: Rgb,
    pub button_hover: Rgb,
    pub button_border: Rgb,
    pub button_border_hover: Rgb,
    pub button_border_disabled: Rgb,
    pub scroll_track: Rgb,
    pub scroll_handle: Rgb,
    pub scroll_handle_hover: Rgb,
}

impl Palette {
    pub fn for_mode(light: bool, accent_hex: &str) -> Self {
        Self::from_tokens(ModernTokens::from_mode_accent(light, accent_hex))
    }

    pub fn from_tokens(tok: ModernTokens) -> Self {
        let light = tok.is_light;
        let accent = tok.accent;
        let accent_ink = tok.accent_ink;
        let accent_hover = if light {
            mix_rgb(accent, (0, 0, 0), 0.12)
        } else {
            mix_rgb(accent, (255, 255, 255), 0.14)
        };

        let ensure_dual = |seed: Rgb, a: Rgb, b: Rgb| -> Rgb {
            let mut c = theme::ensure_visible_on_bg(seed, a, 4.5);
            if theme::contrast_ratio_rgb(c, b) < 4.5 {
                c = theme::ensure_visible_on_bg(c, b, 4.5);
            }
            c
        };

        // Semantic text/status colors meeting WCAG AA >= 4.5 on both card and canvas
        let (good_seed, warn_seed, bad_seed) = if light {
            (
                mix_rgb(tok.success, (0, 0, 0), 0.30),
                mix_rgb(tok.warning, (0, 0, 0), 0.36),
                mix_rgb(tok.danger, (0, 0, 0), 0.14),
            )
        } else {
            (tok.success, tok.warning, tok.danger)
        };
        let good = ensure_dual(good_seed, tok.card, tok.canvas);
        let warn = ensure_dual(warn_seed, tok.card, tok.canvas);
        let bad = ensure_dual(bad_seed, tok.card, tok.canvas);
        let mut off = ensure_dual(tok.muted, tok.card, tok.canvas);
        if theme::contrast_ratio_rgb(off, tok.card2) < 4.5 {
            off = theme::ensure_visible_on_bg(off, tok.card2, 4.5);
        }

        let (pill_good_bg, pill_warn_bg, pill_bad_bg, gate_bg) = if light {
            (
                mix_rgb(tok.card, tok.success, 0.13),
                mix_rgb(tok.card, tok.warning, 0.15),
                mix_rgb(tok.card, tok.danger, 0.12),
                mix_rgb(tok.card, tok.warning, 0.18),
            )
        } else {
            (
                mix_rgb(tok.card, tok.success, 0.18),
                mix_rgb(tok.card, tok.warning, 0.18),
                mix_rgb(tok.card, tok.danger, 0.20),
                mix_rgb(tok.card, tok.warning, 0.22),
            )
        };
        let pill_good_fg = ensure_dual(good, pill_good_bg, tok.card);
        let pill_warn_fg = ensure_dual(warn, pill_warn_bg, tok.card);
        let pill_bad_fg = ensure_dual(
            if light { bad } else { mix_rgb(tok.danger, (255, 255, 255), 0.22) },
            pill_bad_bg,
            tok.card,
        );

        let link = theme::ensure_visible_on_bg(
            if light {
                mix_rgb(accent, (0, 0, 0), 0.14)
            } else {
                accent
            },
            tok.card,
            4.5,
        );

        Self {
            tok,
            window: tok.canvas,
            nav: tok.sidebar,
            nav_hover: tok.hover,
            nav_sel: tok.accent_soft,
            nav_sel_border: mix_rgb(tok.border, accent, if light { 0.28 } else { 0.42 }),
            nav_sel_text: tok.text,
            text: tok.text,
            text_dim: off,
            text_disabled: mix_rgb(tok.muted, tok.card, 0.40),
            heading: tok.text,
            tile: tok.card,
            tile_hover: tok.hover,
            tile_line: tok.border,
            tile_line_hover: tok.border_strong,
            good,
            warn,
            bad,
            off,
            pill_good_bg,
            pill_good_fg,
            pill_warn_bg,
            pill_warn_fg,
            pill_bad_bg,
            pill_bad_fg,
            pill_off_bg: tok.card2,
            pill_off_fg: off,
            pill_dis_bg: tok.card2,
            pill_dis_fg: off,
            gate_bg,
            gate_border: mix_rgb(tok.border, tok.warning, 0.50),
            gate_text: tok.text,
            accent,
            accent_ink,
            accent_hover,
            link,
            button: tok.card2,
            button_hover: tok.hover,
            button_border: tok.border,
            button_border_hover: tok.border_strong,
            button_border_disabled: tok.border,
            scroll_track: tok.canvas,
            scroll_handle: tok.border,
            scroll_handle_hover: tok.border_strong,
        }
    }

    pub fn state_colour(&self, state: &str) -> Rgb {
        match state {
            GOOD => self.good,
            WARN => self.warn,
            BAD => self.bad,
            _ => self.off,
        }
    }

    pub fn state_vivid(&self, state: &str) -> Rgb {
        match state {
            GOOD => self.tok.success,
            WARN => self.tok.warning,
            BAD => self.tok.danger,
            _ => self.tok.muted,
        }
    }

    pub fn pill_spec(&self, t: Option<&Tile>) -> (&'static str, Rgb, Rgb, Rgb) {
        let Some(tile) = t else {
            return (
                i18n::tr("Checking\u{2026}"),
                self.pill_off_bg,
                self.pill_off_fg,
                self.tok.muted,
            );
        };
        if tile.dismissed {
            return (
                i18n::tr("Dismissed"),
                self.pill_dis_bg,
                self.pill_dis_fg,
                self.tok.muted,
            );
        }
        match tile.state.as_str() {
            GOOD => (
                i18n::tr("Protected"),
                self.pill_good_bg,
                self.pill_good_fg,
                self.tok.success,
            ),
            WARN => (
                i18n::tr("Review"),
                self.pill_warn_bg,
                self.pill_warn_fg,
                self.tok.warning,
            ),
            BAD => (
                i18n::tr("Action needed"),
                self.pill_bad_bg,
                self.pill_bad_fg,
                self.tok.danger,
            ),
            OFF => (
                i18n::tr("Optional"),
                self.pill_off_bg,
                self.pill_off_fg,
                self.tok.muted,
            ),
            _ => (
                i18n::tr("Unknown"),
                self.pill_off_bg,
                self.pill_off_fg,
                self.tok.muted,
            ),
        }
    }
}

/// Translate any display string produced by read-only checks or status helpers
/// without altering underlying JSON schemas or CLI outputs.
pub fn tr_display(s: &str) -> Cow<'_, str> {
    if i18n::current_locale() == "en" || s.is_empty() {
        return Cow::Borrowed(s);
    }
    let direct = i18n::tr_dyn(s);
    if direct.as_ref() != s {
        return direct;
    }
    match s {
        "Public network" => return Cow::Borrowed(i18n::tr("Public Network")),
        "today" => return Cow::Borrowed(i18n::tr("Today")),
        "yesterday" => return Cow::Borrowed(i18n::tr("Yesterday")),
        "never" => return Cow::Borrowed(i18n::tr("Never")),
        "Set" => return Cow::Borrowed(i18n::tr("On")),
        _ => {}
    }
    if let Some(rest) = s.strip_prefix("Not checked: ") {
        if let Some(app_lbl) = rest.strip_suffix(" is not installed") {
            return Cow::Owned(format!(
                "{}: {} \u{2014} {}",
                i18n::tr("Unknown"),
                tr_display(app_lbl),
                i18n::tr("Not installed")
            ));
        }
    }
    if let Some(app_lbl) = s.strip_suffix(" is not installed.") {
        return Cow::Owned(format!("{app_lbl}: {}", i18n::tr("Not installed")));
    }
    if let Some(rest) = s.strip_prefix("Block everything (") {
        if let Some(k) = rest.strip_suffix(')') {
            let kt = match k {
                "private" => i18n::tr("Private"),
                "public" => i18n::tr("Public Network"),
                _ => k,
            };
            return Cow::Owned(format!("{} ({kt})", i18n::tr("Block")));
        }
    }
    if s == "Off \u{2014} recommended to turn on" {
        return Cow::Owned(format!(
            "{} \u{2014} {}",
            i18n::tr("Off"),
            i18n::tr("Turn on Firewall")
        ));
    }
    if let Some((num_part, _)) = s.split_once(" security update") {
        if s.ends_with(" waiting") {
            return Cow::Owned(format!(
                "{num_part} {} \u{2014} {}",
                i18n::tr("security updates"),
                i18n::tr("Available")
            ));
        }
    }
    if let Some(rest) = s.strip_prefix("No security updates waiting (") {
        if let Some(inner) = rest.strip_suffix(')') {
            let count_txt = inner
                .split_whitespace()
                .next()
                .unwrap_or(inner);
            return Cow::Owned(format!(
                "{} ({count_txt} {})",
                i18n::tr("Up to date"),
                i18n::tr("other update")
            ));
        }
    }
    if let Some(rest) = s.strip_prefix("Not checked for updates for ") {
        if let Some(n) = rest.strip_suffix(" days") {
            return Cow::Owned(format!(
                "{} ({n} {})",
                i18n::tr("Not checked for updates yet"),
                i18n::tr("Days")
            ));
        }
    }
    if let Some(rest) = s.strip_prefix("Newest restore point is ") {
        if let Some(n) = rest.strip_suffix(" days old") {
            return Cow::Owned(format!(
                "{} ({n} {})",
                i18n::tr("Restore points"),
                i18n::tr("Days")
            ));
        }
    }
    if let Some(ago) = s.strip_prefix("Newest point ") {
        return Cow::Owned(format!("{}: {}", i18n::tr("Newest"), tr_display(ago)));
    }
    if let Some(rest) = s.strip_prefix("Last backup was ") {
        if let Some(n) = rest.strip_suffix(" days ago") {
            return Cow::Owned(format!(
                "{}: {n} {}",
                i18n::tr("Backup"),
                i18n::tr("Days")
            ));
        }
    }
    if let Some(ago) = s.strip_prefix("Last backup ") {
        return Cow::Owned(format!("{}: {}", i18n::tr("Backup"), tr_display(ago)));
    }
    if let Some(n) = s.strip_suffix(" days ago") {
        return Cow::Owned(format!("{n} {}", i18n::tr("Days")));
    }
    if let Some(n) = s.strip_suffix(" days old") {
        return Cow::Owned(format!("{n} {}", i18n::tr("Days")));
    }
    if let Some(rest) = s.strip_prefix("Part of the system is not encrypted (") {
        if let Some(list) = rest.strip_suffix(')') {
            return Cow::Owned(format!("{}: {list}", i18n::tr("Not encrypted")));
        }
    }
    if let Some(rest) = s.strip_prefix("Found (version ") {
        if let Some(v) = rest.strip_suffix(')') {
            return Cow::Owned(format!(
                "{} ({} {v})",
                i18n::tr("Installed"),
                i18n::tr("Version")
            ));
        }
    }
    if s.starts_with("Secure Boot is switched on in the PC's firmware settings") {
        return Cow::Owned(format!(
            "{}: {}",
            i18n::tr("Secure Boot"),
            i18n::tr("Installed")
        ));
    }
    if let Some(rest) = s.strip_prefix("On (") {
        if let Some(u) = rest.strip_suffix(')') {
            return Cow::Owned(format!("{} ({u})", i18n::tr("On")));
        }
    }
    if s.starts_with("Automatic sign-in is enabled by your choice:") {
        return Cow::Borrowed(i18n::tr(
            "Choose the account that signs in automatically when this PC starts. Your keyring stays unlocked for apps; the lock screen still protects your session.",
        ));
    }
    if s.contains(" without a password") {
        if let Some((num_part, _)) = s.split_once(' ') {
            return Cow::Owned(format!(
                "{num_part} \u{2014} {}",
                i18n::tr("Accounts without a password")
            ));
        }
    }
    if let Some((num_part, _)) = s.split_once(" firmware update") {
        if s.ends_with(" available") {
            return Cow::Owned(format!(
                "{num_part} {} \u{2014} {}",
                i18n::tr("firmware update"),
                i18n::tr("Available")
            ));
        }
    }
    if let Some(age) = s.strip_prefix("No updates found, but the list is ") {
        return Cow::Owned(format!(
            "{} ({})",
            i18n::tr("Updates"),
            tr_display(age)
        ));
    }
    if let Some(rest) = s.strip_prefix("ClamAV ") {
        if let Some((ver, _)) = rest.split_once(" (package clamav)") {
            return Cow::Owned(format!("ClamAV {ver} ({} clamav)", i18n::tr("Package")));
        }
    }
    if let Some(rest) = s.strip_prefix("Virus definitions are ") {
        if let Some(n) = rest.strip_suffix(" days old") {
            return Cow::Owned(format!(
                "{}: {n} {}",
                i18n::tr("Virus scanner"),
                i18n::tr("Days")
            ));
        }
    }
    if s.starts_with("CPU hardware mitigations guard against ") {
        return Cow::Borrowed(i18n::tr(
            "Disabling mitigations removes speculative-execution protections to maximize CPU speed. Never run untrusted code in this mode.",
        ));
    }
    let parts: Vec<&str> = s.split(", ").collect();
    if parts.len() == 3 {
        if let (Some(mn), Some(vn), Some(na)) = (
            parts[0].strip_suffix(" mitigated"),
            parts[1].strip_suffix(" vulnerable"),
            parts[2].strip_suffix(" not affected"),
        ) {
            return Cow::Owned(format!(
                "{mn} {}, {vn} {}, {na} {}",
                i18n::tr("Protected"),
                i18n::tr("Warning"),
                i18n::tr("not affected")
            ));
        }
    }
    if let Some((when_part, rest)) = s.split_once(" (") {
        if let Some(ago_part) = rest.strip_suffix(')') {
            let wt = tr_display(when_part);
            let at = tr_display(ago_part);
            if wt.as_ref() != when_part || at.as_ref() != ago_part {
                return Cow::Owned(format!("{wt} ({at})"));
            }
        }
    }
    Cow::Borrowed(s)
}

fn tr_summary_subtitle(ordered: &[Tile], sum: &checks::Summary) -> String {
    if i18n::current_locale() == "en" {
        return sum.text.clone();
    }
    if !sum.bad.is_empty() {
        let who = if sum.bad.len() == 1 {
            ordered
                .iter()
                .find(|t| t.id == sum.bad[0])
                .map(|t| i18n::tr(checks::title_of(&t.id)).to_string())
                .unwrap_or_else(|| sum.bad[0].clone())
        } else {
            i18n::format_items_count(i18n::current_locale(), sum.bad.len())
        };
        format!("{}: {who}", i18n::tr("Needs attention"))
    } else if !sum.warn.is_empty() {
        let who = if sum.warn.len() == 1 {
            ordered
                .iter()
                .find(|t| t.id == sum.warn[0])
                .map(|t| i18n::tr(checks::title_of(&t.id)).to_string())
                .unwrap_or_else(|| sum.warn[0].clone())
        } else {
            i18n::format_items_count(i18n::current_locale(), sum.warn.len())
        };
        format!("{}: {who}", i18n::tr("Attention recommended"))
    } else if !sum.unknown.is_empty() {
        format!(
            "{} ({})",
            i18n::tr("Mostly protected"),
            i18n::format_items_count(i18n::current_locale(), sum.unknown.len())
        )
    } else {
        tr_display(&sum.text).into_owned()
    }
}

pub struct ViewState<'a> {
    pub page: &'a str,
    pub tiles: &'a HashMap<String, Tile>,
    pub checking: bool,
    pub checked_at: Option<f64>,
    pub gate_text: &'a str,
    pub last_message: &'a str,
    pub last_message_area: Option<&'a str>,
    pub dismissed_expanded: bool,
    pub scroll_y: i32,
    pub dragging_scroll: bool,
    pub hovered: Option<&'a HitTarget>,
    pub light: bool,
    pub accent_hex: &'a str,
    pub scale: f32,
    pub probe: &'a Probe,
}

// ============================================================================
// Drawing primitives & layout helpers on ShmSurface
// ============================================================================

#[inline]
fn clip_hit_rect(r: Rect, clip_y0: i32, clip_y1: i32) -> Option<Rect> {
    let y0 = r.y.max(clip_y0);
    let y1 = (r.y + r.h).min(clip_y1);
    if y1 <= y0 || r.w <= 0 {
        None
    } else {
        Some(Rect::new(r.x, y0, r.w, y1 - y0))
    }
}

#[inline]
fn blend_pixel(buf: &mut [u8], off: usize, rgb: Rgb, alpha: u8) {
    if alpha == 0 || off + 3 >= buf.len() {
        return;
    }
    if alpha == 255 {
        buf[off] = rgb.2;
        buf[off + 1] = rgb.1;
        buf[off + 2] = rgb.0;
        buf[off + 3] = 255;
    } else {
        let a = alpha as u32;
        let inv = 255 - a;
        buf[off] = ((rgb.2 as u32 * a + buf[off] as u32 * inv + 127) / 255) as u8;
        buf[off + 1] = ((rgb.1 as u32 * a + buf[off + 1] as u32 * inv + 127) / 255) as u8;
        buf[off + 2] = ((rgb.0 as u32 * a + buf[off + 2] as u32 * inv + 127) / 255) as u8;
        buf[off + 3] = 255;
    }
}

/// Draw a C6 Titanium Neon elevated card (`12 lpx`), using hover elevation + strong rim when hovered.
#[allow(clippy::too_many_arguments)]
fn draw_surface_card(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    hovered: bool,
    scale: f32,
    pal: &Palette,
) {
    if !hovered {
        draw_card(surf, x, y, w, h, scale, &pal.tok);
        return;
    }
    let r = ModernTokens::radius_px(pal.tok.r_card, w, h, scale);
    let bw = (1.0 * scale).round().max(1.0) as i32;
    fill_rounded_rect(surf, x, y, w, h, r, pal.tile_hover);
    stroke_rounded_rect(surf, x, y, w, h, r, bw, pal.tile_line_hover);
}

#[allow(clippy::too_many_arguments)]
fn draw_text_clipped(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    baseline_y: i32,
    max_x: i32,
    clip_y0: i32,
    clip_y1: i32,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    rgb: Rgb,
) -> i32 {
    if s.is_empty() {
        return 0;
    }
    let (asc, desc, _) = text.line_metrics(logical_px, scale, role);
    if baseline_y + desc < clip_y0 || baseline_y - asc > clip_y1 {
        return text.measure_width(s, logical_px, scale, role);
    }
    if baseline_y - asc >= clip_y0 && baseline_y + desc <= clip_y1 {
        let bw = surf.width();
        let bh = surf.height();
        return text.draw_line_bgra(
            surf.pixels_mut(),
            bw,
            bh,
            x,
            baseline_y,
            max_x,
            s,
            logical_px,
            scale,
            role,
            rgb,
        );
    }
    let bw = surf.width() as usize;
    let bh = surf.height() as i32;
    let save_top_y0 = (baseline_y - asc - 2).max(0).min(bh);
    let save_top_y1 = clip_y0.max(0).min(bh);
    let save_bot_y0 = clip_y1.max(0).min(bh);
    let save_bot_y1 = (baseline_y + desc + 2).max(0).min(bh);

    let top_backup = if save_top_y0 < save_top_y1 {
        Some((
            save_top_y0,
            surf.pixels()[(save_top_y0 as usize) * bw * 4..(save_top_y1 as usize) * bw * 4].to_vec(),
        ))
    } else {
        None
    };
    let bot_backup = if save_bot_y0 < save_bot_y1 {
        Some((
            save_bot_y0,
            surf.pixels()[(save_bot_y0 as usize) * bw * 4..(save_bot_y1 as usize) * bw * 4].to_vec(),
        ))
    } else {
        None
    };

    let sw = surf.width();
    let sh = surf.height();
    let w_drawn = text.draw_line_bgra(
        surf.pixels_mut(),
        sw,
        sh,
        x,
        baseline_y,
        max_x,
        s,
        logical_px,
        scale,
        role,
        rgb,
    );

    if let Some((y0, data)) = top_backup {
        let start = (y0 as usize) * bw * 4;
        surf.pixels_mut()[start..start + data.len()].copy_from_slice(&data);
    }
    if let Some((y0, data)) = bot_backup {
        let start = (y0 as usize) * bw * 4;
        surf.pixels_mut()[start..start + data.len()].copy_from_slice(&data);
    }
    w_drawn
}

#[allow(clippy::too_many_arguments)]
fn blit_icon_clipped(
    surf: &mut ShmSurface,
    icons: &mut SecurityIcons,
    kind: IconKind,
    size_px: u32,
    rgb: Rgb,
    dx: i32,
    dy: i32,
    clip_y0: i32,
    clip_y1: i32,
) {
    let sz = size_px as i32;
    if dy + sz <= clip_y0 || dy >= clip_y1 {
        return;
    }
    let Some(pix) = icons.get(kind, size_px, rgb) else {
        return;
    };
    if dy >= clip_y0 && dy + sz <= clip_y1 {
        let bw = surf.width();
        let bh = surf.height();
        blit_rgba_to_bgra(surf.pixels_mut(), bw, bh, dx, dy, pix);
        return;
    }
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let dst = surf.pixels_mut();
    for sy in 0..pix.h as i32 {
        let py = dy + sy;
        if py < clip_y0 || py >= clip_y1 || py < 0 || py >= bh {
            continue;
        }
        let srow = (sy as usize) * (pix.w as usize) * 4;
        let drow = (py as usize) * (bw as usize) * 4;
        for sx in 0..pix.w as i32 {
            let px = dx + sx;
            if px < 0 || px >= bw {
                continue;
            }
            let si = srow + (sx as usize) * 4;
            let a = pix.rgba[si + 3];
            if a == 0 {
                continue;
            }
            blend_pixel(
                dst,
                drow + (px as usize) * 4,
                (pix.rgba[si], pix.rgba[si + 1], pix.rgba[si + 2]),
                a,
            );
        }
    }
}

pub fn wrap_lines(
    text: &mut TextEngine,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    max_w: i32,
) -> Vec<String> {
    if max_w <= 20 || s.is_empty() {
        return if s.is_empty() {
            Vec::new()
        } else {
            vec![s.to_string()]
        };
    }
    let mut out = Vec::new();
    for para in s.split('\n') {
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            if text.measure_width(&cand, logical_px, scale, role) <= max_w {
                cur = cand;
            } else if cur.is_empty() {
                let mut part = String::new();
                for ch in word.chars() {
                    let mut next = part.clone();
                    next.push(ch);
                    if !part.is_empty()
                        && text.measure_width(&next, logical_px, scale, role) > max_w
                    {
                        out.push(part);
                        part = ch.to_string();
                    } else {
                        part = next;
                    }
                }
                cur = part;
            } else {
                out.push(cur);
                cur = word.to_string();
            }
        }
        if !cur.is_empty() || para.is_empty() {
            out.push(cur);
        }
    }
    out
}

#[derive(Clone, Copy)]
enum ButtonStyle {
    Header,
    Primary,
    Secondary,
    Dismiss,
}

/// Whether `draw_button` renders this style in the bold UI font; `measure_button` must be
/// given the same answer or the label is measured too narrow and gets clipped.
fn button_is_bold(style: ButtonStyle, enabled: bool) -> bool {
    match style {
        ButtonStyle::Primary => true,
        ButtonStyle::Secondary => enabled,
        ButtonStyle::Header | ButtonStyle::Dismiss => false,
    }
}

fn measure_pill(text: &mut TextEngine, label: &str, scale: f32) -> (i32, i32) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let pad_l = s(9);
    let pad_r = s(10);
    let pad_y = s(4);
    let dot_sz = s(6).max(5);
    let dot_gap = s(6);
    let (asc, desc, _) = text.line_metrics(11.0, scale, FontRole::UiBold);
    let tw = text.measure_width(label, 11.0, scale, FontRole::UiBold);
    let w = pad_l + dot_sz + dot_gap + tw + pad_r;
    let h = (asc + desc + pad_y * 2).max(s(22));
    (w, h)
}

#[allow(clippy::too_many_arguments)]
fn draw_pill(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    label: &str,
    bg: Rgb,
    fg: Rgb,
    dot_col: Rgb,
    tok: &ModernTokens,
    scale: f32,
    clip_y0: i32,
    clip_y1: i32,
) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let (w, h) = measure_pill(text, label, scale);
    if y + h <= clip_y0 || y >= clip_y1 {
        return;
    }
    let rad = ModernTokens::radius_px(tok.r_pill, w, h, scale);
    let bw = (1.0 * scale).round().max(1.0) as i32;
    fill_rounded_rect(surf, x, y, w, h, rad, bg);
    stroke_rounded_rect(surf, x, y, w, h, rad, bw, mix_rgb(bg, dot_col, 0.28));

    let pad_l = s(9);
    let dot_sz = s(6).max(5);
    let dot_gap = s(6);
    let dot_x = x + pad_l;
    let dot_y = y + (h - dot_sz) / 2;
    fill_rounded_rect(surf, dot_x, dot_y, dot_sz, dot_sz, dot_sz / 2, dot_col);

    let (asc, desc, _) = text.line_metrics(11.0, scale, FontRole::UiBold);
    let tx = dot_x + dot_sz + dot_gap;
    let ty = y + (h - (asc + desc)) / 2 + asc;
    draw_text_clipped(
        surf,
        text,
        tx,
        ty,
        x + w - s(6),
        clip_y0,
        clip_y1,
        label,
        11.0,
        scale,
        FontRole::UiBold,
        fg,
    );
}

fn measure_button(
    text: &mut TextEngine,
    label: &str,
    scale: f32,
    bold: bool,
    min_w: i32,
    has_icon: bool,
) -> (i32, i32) {
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let role = if bold {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let (asc, desc, _) = text.line_metrics(12.0, scale, role);
    let tw = text.measure_width(label, 12.0, scale, role);
    let ico_extra = if has_icon { s(15) + s(7) } else { 0 };
    let w = (tw + ico_extra + s(28)).max(s(min_w));
    let h = (asc + desc + s(14)).max(s(30));
    (w, h)
}

#[allow(clippy::too_many_arguments)]
fn draw_button(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut SecurityIcons,
    rect: Rect,
    label: &str,
    icon: Option<IconKind>,
    style: ButtonStyle,
    hovered: bool,
    enabled: bool,
    pal: &Palette,
    scale: f32,
    clip_y0: i32,
    clip_y1: i32,
) {
    if rect.y + rect.h <= clip_y0 || rect.y >= clip_y1 {
        return;
    }
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let bdr_px = (1.0 * scale).round().max(1.0) as i32;
    let rad = ModernTokens::radius_px(pal.tok.r_pill, rect.w, rect.h, scale);

    let (fill, border, fg, role) = match style {
        ButtonStyle::Primary => {
            if !enabled {
                (
                    Some(pal.button),
                    Some(pal.button_border_disabled),
                    pal.text_disabled,
                    FontRole::UiBold,
                )
            } else {
                (
                    Some(if hovered { pal.accent_hover } else { pal.accent }),
                    None,
                    pal.accent_ink,
                    FontRole::UiBold,
                )
            }
        }
        ButtonStyle::Header | ButtonStyle::Secondary => {
            if !enabled {
                (
                    Some(pal.button),
                    Some(pal.button_border_disabled),
                    pal.text_disabled,
                    FontRole::UiRegular,
                )
            } else {
                (
                    Some(if hovered {
                        pal.button_hover
                    } else {
                        pal.button
                    }),
                    Some(if hovered {
                        pal.button_border_hover
                    } else {
                        pal.button_border
                    }),
                    pal.text,
                    if matches!(style, ButtonStyle::Secondary) {
                        FontRole::UiBold
                    } else {
                        FontRole::UiRegular
                    },
                )
            }
        }
        ButtonStyle::Dismiss => (
            if hovered && enabled {
                Some(pal.button_hover)
            } else {
                None
            },
            Some(if hovered && enabled {
                pal.tile_line_hover
            } else {
                pal.tile_line
            }),
            if !enabled {
                pal.text_disabled
            } else if hovered {
                pal.text
            } else {
                pal.text_dim
            },
            FontRole::UiRegular,
        ),
    };

    if let Some(fc) = fill {
        fill_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, rad, fc);
    }
    if let Some(bc) = border {
        stroke_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, rad, bdr_px, bc);
    }

    debug_assert_eq!(
        matches!(role, FontRole::UiBold),
        button_is_bold(style, enabled),
        "measure_button and draw_button must agree on the font"
    );
    let ico_sz = s(15).max(12) as u32;
    let ico_gap = s(7);
    let ico_extra = if icon.is_some() { ico_sz as i32 + ico_gap } else { 0 };
    let label_budget = rect.w - s(28) - ico_extra;
    let fitted;
    let label = if text.measure_width(label, 12.0, scale, role) > label_budget {
        fitted = text.elide_right(label, label_budget, 12.0, scale, role);
        fitted.as_str()
    } else {
        label
    };
    let (asc, desc, _) = text.line_metrics(12.0, scale, role);
    let tw = text.measure_width(label, 12.0, scale, role);
    let content_w = if icon.is_some() {
        ico_sz as i32 + ico_gap + tw
    } else {
        tw
    };
    let start_x = rect.x + ((rect.w - content_w) / 2).max(s(8));
    let mut tx = start_x;
    if let Some(kind) = icon {
        let iy = rect.y + (rect.h - ico_sz as i32) / 2;
        blit_icon_clipped(surf, icons, kind, ico_sz, fg, start_x, iy, clip_y0, clip_y1);
        tx = start_x + ico_sz as i32 + ico_gap;
    }
    let ty = rect.y + (rect.h - (asc + desc)) / 2 + asc;
    draw_text_clipped(
        surf,
        text,
        tx,
        ty,
        rect.x + rect.w - s(6),
        clip_y0,
        clip_y1,
        label,
        12.0,
        scale,
        role,
        fg,
    );
}

// ============================================================================
// Main Frame Renderer
// ============================================================================

pub fn render_frame(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut SecurityIcons,
    state: &ViewState<'_>,
) -> FrameLayout {
    let scale = state.scale.max(0.5);
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let bw = (1.0 * scale).round().max(1.0) as i32;
    let pal = Palette::for_mode(state.light, state.accent_hex);

    let win_w = surf.width() as i32;
    let win_h = surf.height() as i32;
    let nav_w = s(NAV_WIDTH).min(win_w / 2);

    surf.clear(pal.window);

    let mut layout = FrameLayout::default();

    // ------------------------------------------------------------------ Measure Gate Bar first
    let right_x = nav_w;
    let right_w = (win_w - nav_w).max(1);
    let mut gate_lines: Vec<String> = Vec::new();
    let mut viewport_y = 0;

    if !state.gate_text.is_empty() {
        let gpad_x = s(18);
        let gpad_y = s(8);
        let max_gw = (right_w - gpad_x * 2 - s(24)).max(s(80));
        let gate_disp = tr_display(state.gate_text);
        gate_lines = wrap_lines(
            text,
            &gate_disp,
            12.0,
            scale,
            FontRole::UiRegular,
            max_gw,
        );
        let (_, _, g_lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        viewport_y = (gate_lines.len().max(1) as i32) * (g_lh + s(2)) - s(2) + gpad_y * 2 + bw;
    }

    let viewport_h = (win_h - viewport_y).max(1);
    layout.viewport_y = viewport_y;
    layout.viewport_h = viewport_h;

    // ------------------------------------------------------------------ Right Content Area
    let sb_w = s(SCROLLBAR_W);
    let content_avail_w = (right_w - sb_w).max(s(200));

    let content_h = if state.page == "home" {
        render_home_page(
            surf,
            text,
            icons,
            state,
            &pal,
            right_x,
            viewport_y,
            content_avail_w,
            viewport_h,
            &mut layout,
        )
    } else {
        render_area_page(
            surf,
            text,
            icons,
            state,
            &pal,
            right_x,
            viewport_y,
            content_avail_w,
            viewport_h,
            &mut layout,
        )
    };

    layout.content_h = content_h;
    layout.scroll_max = (content_h - viewport_h).max(0);

    // ------------------------------------------------------------------ Modern Pill Scrollbar
    if layout.scroll_max > 0 {
        let track_x = win_w - sb_w;
        let track_r = Rect::new(track_x, viewport_y, sb_w, viewport_h);
        let min_hit_w = (14.0 * scale).round() as i32;
        if let Some(sb) = VScrollbar::compute(
            track_x,
            viewport_y,
            sb_w,
            viewport_h,
            viewport_h,
            content_h,
            state.scroll_y,
            s(32),
            min_hit_w,
        ) {
            surf.fill_rect(track_r.x, track_r.y, track_r.w, track_r.h, pal.scroll_track);

            let margin = s(2).max(2);
            let thumb_r = Rect::new(
                track_x + margin,
                sb.thumb_y,
                (sb_w - margin * 2).max(4),
                sb.thumb_h,
            );
            let thumb_hov = state.dragging_scroll
                || matches!(
                    state.hovered,
                    Some(HitTarget::ScrollThumb | HitTarget::ScrollTrack)
                );
            let thumb_rad = ModernTokens::radius_px(pal.tok.r_pill, thumb_r.w, thumb_r.h, scale);
            fill_rounded_rect(
                surf,
                thumb_r.x,
                thumb_r.y,
                thumb_r.w,
                thumb_r.h,
                thumb_rad,
                if thumb_hov {
                    pal.scroll_handle_hover
                } else {
                    pal.scroll_handle
                },
            );
            layout.vscroll = Some(sb);
            layout.scroll_track_rect = Some(track_r);
            layout.scroll_thumb_rect = Some(thumb_r);
            layout.hits.push(HitBox {
                rect: Rect::new(sb.hit_x, sb.track_y, sb.hit_w, sb.track_h),
                target: HitTarget::ScrollTrack,
                enabled: true,
            });
            layout.hits.push(HitBox {
                rect: Rect::new(sb.hit_x, sb.thumb_y, sb.hit_w, sb.thumb_h),
                target: HitTarget::ScrollThumb,
                enabled: true,
            });
        }
    }

    // ------------------------------------------------------------------ Gate Bar (drawn above scrolled content)
    if viewport_y > 0 {
        let gpad_x = s(18);
        let gpad_y = s(8);
        let gh = viewport_y;
        surf.fill_rect(right_x, 0, right_w, gh - bw, pal.gate_bg);
        surf.fill_rect(right_x, gh - bw, right_w, bw, pal.gate_border);
        let gico = s(16).max(14) as u32;
        blit_icon_clipped(
            surf,
            icons,
            IconKind::StateWarn,
            gico,
            pal.warn,
            right_x + gpad_x,
            (gh - gico as i32) / 2,
            0,
            gh,
        );
        let (g_asc, _, g_lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let mut gy = gpad_y;
        for line in &gate_lines {
            draw_text_clipped(
                surf,
                text,
                right_x + gpad_x + gico as i32 + s(8),
                gy + g_asc,
                right_x + right_w - gpad_x,
                0,
                gh,
                line,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.gate_text,
            );
            gy += g_lh + s(2);
        }
    }

    // ------------------------------------------------------------------ Left Navigation Sidebar
    // Keep exact vertical rhythm (ny=12, row_h=36, gap=2) for consistent hit coordinates.
    surf.fill_rect(0, 0, nav_w, win_h, pal.nav);
    surf.fill_rect(nav_w - bw, 0, bw, win_h, pal.tok.border);

    let mut nav_ids: Vec<&str> = Vec::with_capacity(1 + ORDER.len());
    nav_ids.push("home");
    nav_ids.extend_from_slice(ORDER);

    let nav_margin_x = s(12);
    let nav_row_h = s(36);
    let nav_row_gap = s(2);
    let nav_ico_sz = s(18).max(16) as u32;
    let bar_w = s(pal.tok.accent_bar_w).max(3);
    let bar_h = s(18);
    let dot_sz = s(6).max(5);
    let (n_asc, n_desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let mut ny = s(12);

    for (idx, &pid) in nav_ids.iter().enumerate() {
        let r = Rect::new(nav_margin_x, ny, (nav_w - nav_margin_x * 2).max(40), nav_row_h);
        let selected = state.page == pid;
        let hovered = state.hovered == Some(&HitTarget::NavItem(idx));
        let pill_r = ModernTokens::radius_px(pal.tok.r_tile, r.w, r.h, scale);

        if selected {
            fill_rounded_rect(surf, r.x, r.y, r.w, r.h, pill_r, pal.nav_sel);
            stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, pill_r, bw, pal.nav_sel_border);
            // Crisp 4 lpx left accent active bar inset cleanly inside the 10 lpx rounded active rect
            let bar_x = r.x + s(4);
            let bar_y = r.y + (r.h - bar_h) / 2;
            fill_rounded_rect(surf, bar_x, bar_y, bar_w, bar_h, bar_w / 2, pal.accent);
        } else if hovered {
            fill_rounded_rect(surf, r.x, r.y, r.w, r.h, pill_r, pal.nav_hover);
        }

        let ico_col = if selected {
            pal.accent
        } else if hovered {
            pal.text
        } else {
            pal.text_dim
        };
        let fg = if selected { pal.nav_sel_text } else { pal.text };
        let role = if selected {
            FontRole::UiBold
        } else {
            FontRole::UiRegular
        };

        let ico_x = r.x + s(14);
        let ico_y = r.y + (r.h - nav_ico_sz as i32) / 2;
        blit_icon_clipped(
            surf,
            icons,
            IconKind::for_area(pid),
            nav_ico_sz,
            ico_col,
            ico_x,
            ico_y,
            0,
            win_h,
        );

        let title = if pid == "home" {
            i18n::tr("Home")
        } else {
            i18n::tr(checks::title_of(pid))
        };

        let has_dot = pid != "home" && state.tiles.contains_key(pid);
        let right_reserve = if has_dot { dot_sz + s(16) } else { s(10) };
        let tx = ico_x + nav_ico_sz as i32 + s(10);
        let ty = r.y + (r.h - (n_asc + n_desc)) / 2 + n_asc;
        let max_tw = (r.x + r.w - right_reserve - tx).max(20);
        let elided = text.elide_right(title, max_tw, 12.0, scale, role);
        draw_text_clipped(
            surf,
            text,
            tx,
            ty,
            r.x + r.w - right_reserve + 2,
            0,
            win_h,
            &elided,
            12.0,
            scale,
            role,
            fg,
        );

        if has_dot {
            if let Some(tile) = state.tiles.get(pid) {
                let dcol = if tile.dismissed {
                    pal.tok.border_strong
                } else {
                    match tile.state.as_str() {
                        GOOD => pal.tok.success,
                        WARN => pal.tok.warning,
                        BAD => pal.tok.danger,
                        _ => pal.tok.border_strong,
                    }
                };
                let dx = r.x + r.w - s(11) - dot_sz;
                let dy = r.y + (r.h - dot_sz) / 2;
                fill_rounded_rect(surf, dx, dy, dot_sz, dot_sz, dot_sz / 2, dcol);
            }
        }

        layout.hits.push(HitBox {
            rect: r,
            target: HitTarget::NavItem(idx),
            enabled: true,
        });
        ny += nav_row_h + nav_row_gap;
    }

    // Minimal NFUA OS brand footer in sidebar (strict 90-degree sharp 3x3 grid logo, zero squircle)
    let footer_h = s(54);
    if win_h >= ny + footer_h + s(12) {
        let fy = win_h - footer_h;
        surf.fill_rect(s(14), fy, nav_w - s(28), bw, pal.tok.border);
        let logo_sz = s(22).max(16);
        let lx = s(16);
        let ly = fy + (footer_h - logo_sz) / 2;
        surf.draw_nfua_logo_3x3(lx, ly, logo_sz);

        let (b_asc, _, b_lh) = text.line_metrics(11.5, scale, FontRole::UiBold);
        let (c_asc, _, c_lh) = text.line_metrics(10.0, scale, FontRole::UiRegular);
        let btx = lx + logo_sz + s(10);
        let bty = fy + (footer_h - (b_lh + c_lh + s(1))) / 2;
        let footer_max_w = (nav_w - s(10) - btx).max(s(24));
        let brand_lbl = text.elide_right(
            i18n::tr("NFUA Security"),
            footer_max_w,
            11.5,
            scale,
            FontRole::UiBold,
        );
        let sub_lbl = text.elide_right(
            i18n::tr("Read-only posture monitor"),
            footer_max_w,
            10.0,
            scale,
            FontRole::UiRegular,
        );
        draw_text_clipped(
            surf,
            text,
            btx,
            bty + b_asc,
            nav_w - s(10),
            0,
            win_h,
            &brand_lbl,
            11.5,
            scale,
            FontRole::UiBold,
            pal.text,
        );
        draw_text_clipped(
            surf,
            text,
            btx,
            bty + b_lh + s(1) + c_asc,
            nav_w - s(10),
            0,
            win_h,
            &sub_lbl,
            10.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    }

    layout
}

// ============================================================================
// Home Page Renderer
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn render_home_page(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut SecurityIcons,
    state: &ViewState<'_>,
    pal: &Palette,
    area_x: i32,
    viewport_y: i32,
    area_w: i32,
    viewport_h: i32,
    layout: &mut FrameLayout,
) -> i32 {
    let scale = state.scale.max(0.5);
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let bw = (1.0 * scale).round().max(1.0) as i32;
    let clip_y0 = viewport_y;
    let clip_y1 = viewport_y + viewport_h;

    let pad_x = s(28);
    let pad_y = s(20);
    let content_x = area_x + pad_x;
    let content_w = (area_w - pad_x * 2).max(s(220));

    let mut cy = viewport_y + pad_y - state.scroll_y;

    // ------------------------------------------------------------------ Top Utility Header Row
    let about_lbl = i18n::tr("About");
    let theme_lbl = i18n::tr("Theme \u{25be}");
    let (about_w, btn_h) = measure_button(text, about_lbl, scale, false, 74, false);
    let (theme_w, _) = measure_button(text, theme_lbl, scale, false, 84, false);
    let btn_gap = s(8);

    let about_r = Rect::new(content_x + content_w - about_w, cy, about_w, btn_h);
    let theme_r = Rect::new(about_r.x - btn_gap - theme_w, cy, theme_w, btn_h);

    let (pg_asc, pg_desc, _) = text.line_metrics(17.0, scale, FontRole::UiBold);
    let pg_y = cy + (btn_h - (pg_asc + pg_desc)) / 2 + pg_asc;
    let title_max_x = (theme_r.x - s(12)).max(content_x + s(60));
    let overview_lbl = text.elide_right(
        i18n::tr("Security Overview"),
        (title_max_x - content_x).max(s(40)),
        17.0,
        scale,
        FontRole::UiBold,
    );
    let pg_w = draw_text_clipped(
        surf,
        text,
        content_x,
        pg_y,
        title_max_x,
        clip_y0,
        clip_y1,
        &overview_lbl,
        17.0,
        scale,
        FontRole::UiBold,
        pal.heading,
    );

    let when_str = if state.checking {
        i18n::tr("Scanning\u{2026}").to_string()
    } else {
        state
            .checked_at
            .map(|t| {
                let hm = checks::fmt_time_hm(t);
                if i18n::current_locale() == "en" {
                    format!("Checked {hm}")
                } else {
                    format!("{}: {hm}", i18n::tr("Last checked"))
                }
            })
            .unwrap_or_default()
    };
    if !when_str.is_empty() && content_x + pg_w + s(80) < title_max_x {
        let (ts_asc, ts_desc, _) = text.line_metrics(11.0, scale, FontRole::UiRegular);
        let ts_y = cy + (btn_h - (ts_asc + ts_desc)) / 2 + ts_asc;
        draw_text_clipped(
            surf,
            text,
            content_x + pg_w + s(12),
            ts_y,
            title_max_x,
            clip_y0,
            clip_y1,
            &when_str,
            11.0,
            scale,
            FontRole::UiRegular,
            pal.text_dim,
        );
    }

    draw_button(
        surf,
        text,
        icons,
        theme_r,
        theme_lbl,
        None,
        ButtonStyle::Header,
        state.hovered == Some(&HitTarget::ThemeBtn),
        true,
        pal,
        scale,
        clip_y0,
        clip_y1,
    );
    draw_button(
        surf,
        text,
        icons,
        about_r,
        about_lbl,
        None,
        ButtonStyle::Header,
        state.hovered == Some(&HitTarget::AboutBtn),
        true,
        pal,
        scale,
        clip_y0,
        clip_y1,
    );

    if let Some(hr) = clip_hit_rect(theme_r, clip_y0, clip_y1) {
        layout.hits.push(HitBox {
            rect: hr,
            target: HitTarget::ThemeBtn,
            enabled: true,
        });
        layout.theme_btn_rect = Some(theme_r);
    }
    if let Some(hr) = clip_hit_rect(about_r, clip_y0, clip_y1) {
        layout.hits.push(HitBox {
            rect: hr,
            target: HitTarget::AboutBtn,
            enabled: true,
        });
    }

    cy += btn_h + s(14);

    // ------------------------------------------------------------------ Hero Security Shield Card
    let ordered: Vec<Tile> = ORDER
        .iter()
        .filter_map(|a| state.tiles.get(*a).cloned())
        .collect();
    let all_done = !state.checking && ordered.len() == ORDER.len();
    let summary_opt = if all_done {
        Some(checks::summary(&ordered))
    } else {
        None
    };

    let (hero_icon_kind, hero_vivid, hero_title, hero_sub) = match &summary_opt {
        Some(sum) => {
            let headline = match sum.state.as_str() {
                GOOD => i18n::tr("Protected").to_string(),
                WARN => i18n::tr("Attention recommended").to_string(),
                BAD => i18n::tr("Action needed").to_string(),
                _ => tr_display(&sum.title).into_owned(),
            };
            (
                IconKind::for_state(&sum.state),
                pal.state_vivid(&sum.state),
                headline,
                tr_summary_subtitle(&ordered, sum),
            )
        }
        None => (
            IconKind::AppShield,
            pal.accent,
            i18n::tr("Scanning security posture\u{2026}").to_string(),
            i18n::tr(
                "Running read-only checks across firewall, updates, backups, and system integrity.",
            )
            .to_string(),
        ),
    };

    let cta_label = if state.checking {
        i18n::tr("Scanning\u{2026}")
    } else {
        i18n::tr("Refresh scan")
    };
    let (cta_w, cta_h) = measure_button(text, cta_label, scale, true, 128, true);

    let hero_pad_x = s(22);
    let hero_pad_y = s(20);
    let med_sz = s(64);
    let hero_ico_sz = s(38).max(24) as u32;
    let hero_tx = content_x + hero_pad_x + med_sz + s(18);
    let unstacked_right = content_x + content_w - hero_pad_x - cta_w - s(16);
    let stack_cta = content_w < s(640) || (unstacked_right - hero_tx) < s(260);
    let hero_right_limit = if stack_cta {
        content_x + content_w - hero_pad_x
    } else {
        unstacked_right
    };
    let hero_tw = (hero_right_limit - hero_tx).max(s(140));

    let (h1_asc, _, h1_lh) = text.line_metrics(22.0, scale, FontRole::UiBold);
    let (dim_asc, _, dim_lh) = text.line_metrics(12.5, scale, FontRole::UiRegular);
    let sub_lines = wrap_lines(text, &hero_sub, 12.5, scale, FontRole::UiRegular, hero_tw);

    let mut chips: Vec<(String, Rgb, Rgb, Rgb)> = Vec::new();
    if let Some(ref sum) = summary_opt {
        let n_good = ordered
            .iter()
            .filter(|t| !t.dismissed && t.state == GOOD)
            .count();
        let n_bad = sum.bad.len();
        let n_warn = sum.warn.len();
        let n_opt = sum.optional.len();
        let n_dis = sum.dismissed.len();

        if n_good > 0 {
            let lbl = if i18n::current_locale() == "en" {
                format!("{n_good} Passed")
            } else {
                format!("{n_good} {}", i18n::tr("Protected"))
            };
            chips.push((lbl, pal.pill_good_bg, pal.pill_good_fg, pal.tok.success));
        }
        if n_bad > 0 {
            chips.push((
                format!("{n_bad} {}", i18n::tr("Critical")),
                pal.pill_bad_bg,
                pal.pill_bad_fg,
                pal.tok.danger,
            ));
        }
        if n_warn > 0 {
            let lbl = if n_warn == 1 {
                i18n::tr("1 Warning").to_string()
            } else {
                format!("{n_warn} {}", i18n::tr("Warnings"))
            };
            chips.push((lbl, pal.pill_warn_bg, pal.pill_warn_fg, pal.tok.warning));
        }
        if n_opt > 0 {
            chips.push((
                format!("{n_opt} {}", i18n::tr("Optional")),
                pal.pill_off_bg,
                pal.pill_off_fg,
                pal.tok.muted,
            ));
        }
        if n_dis > 0 {
            chips.push((
                format!("{n_dis} {}", i18n::tr("Dismissed")),
                pal.pill_dis_bg,
                pal.pill_dis_fg,
                pal.tok.muted,
            ));
        }
    }

    // Wrap summary chips cleanly across rows if needed
    let chip_gap_x = s(8);
    let chip_gap_y = s(6);
    type ChipItem = (String, Rgb, Rgb, Rgb, i32, i32);
    let mut chip_rows: Vec<Vec<ChipItem>> = Vec::new();
    if !chips.is_empty() {
        let mut cur_row = Vec::new();
        let mut cur_w = 0i32;
        for (lbl, bg, fg, dot) in chips {
            let (pw, ph) = measure_pill(text, &lbl, scale);
            if !cur_row.is_empty() && cur_w + chip_gap_x + pw > hero_tw {
                chip_rows.push(cur_row);
                cur_row = Vec::new();
                cur_w = 0;
            }
            if !cur_row.is_empty() {
                cur_w += chip_gap_x;
            }
            cur_w += pw;
            cur_row.push((lbl, bg, fg, dot, pw, ph));
        }
        if !cur_row.is_empty() {
            chip_rows.push(cur_row);
        }
    }

    let mut hero_inner_h = h1_lh;
    if !sub_lines.is_empty() {
        hero_inner_h += s(5) + (sub_lines.len() as i32) * (dim_lh + s(2)) - s(2);
    }
    if !chip_rows.is_empty() {
        let row_h = chip_rows[0][0].5;
        hero_inner_h += s(10)
            + (chip_rows.len() as i32) * row_h
            + ((chip_rows.len().saturating_sub(1)) as i32) * chip_gap_y;
    }
    if stack_cta {
        hero_inner_h += s(12) + cta_h;
    }

    let hero_h = hero_inner_h.max(med_sz).max(cta_h) + hero_pad_y * 2;
    let hero_r = Rect::new(content_x, cy, content_w, hero_h);

    if hero_r.y + hero_r.h > clip_y0 && hero_r.y < clip_y1 {
        draw_card(surf, hero_r.x, hero_r.y, hero_r.w, hero_r.h, scale, &pal.tok);

        // Soft status-tinted Hero Shield medallion on left
        let med_x = hero_r.x + hero_pad_x;
        let med_y = hero_r.y + (hero_r.h - med_sz) / 2;
        let med_rad = ModernTokens::radius_px(14, med_sz, med_sz, scale);
        let med_bg = mix_rgb(
            pal.tok.card,
            hero_vivid,
            if pal.tok.is_light { 0.12 } else { 0.16 },
        );
        let med_border = mix_rgb(pal.tok.border, hero_vivid, 0.42);
        fill_rounded_rect(surf, med_x, med_y, med_sz, med_sz, med_rad, med_bg);
        stroke_rounded_rect(surf, med_x, med_y, med_sz, med_sz, med_rad, bw, med_border);

        blit_icon_clipped(
            surf,
            icons,
            hero_icon_kind,
            hero_ico_sz,
            hero_vivid,
            med_x + (med_sz - hero_ico_sz as i32) / 2,
            med_y + (med_sz - hero_ico_sz as i32) / 2,
            clip_y0,
            clip_y1,
        );

        let mut hy = hero_r.y + hero_pad_y;
        draw_text_clipped(
            surf,
            text,
            hero_tx,
            hy + h1_asc,
            hero_right_limit,
            clip_y0,
            clip_y1,
            &hero_title,
            22.0,
            scale,
            FontRole::UiBold,
            pal.heading,
        );
        hy += h1_lh;

        if !sub_lines.is_empty() {
            hy += s(5);
            for line in &sub_lines {
                draw_text_clipped(
                    surf,
                    text,
                    hero_tx,
                    hy + dim_asc,
                    hero_right_limit,
                    clip_y0,
                    clip_y1,
                    line,
                    12.5,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                hy += dim_lh + s(2);
            }
            hy -= s(2);
        }

        if !chip_rows.is_empty() {
            hy += s(10);
            for row in &chip_rows {
                let mut cx = hero_tx;
                let row_h = row[0].5;
                for (lbl, bg, fg, dot, pw, _) in row {
                    draw_pill(
                        surf, text, cx, hy, lbl, *bg, *fg, *dot, &pal.tok, scale, clip_y0, clip_y1,
                    );
                    cx += *pw + chip_gap_x;
                }
                hy += row_h + chip_gap_y;
            }
            hy -= chip_gap_y;
        }

        let cta_r = if stack_cta {
            Rect::new(hero_tx, hy + s(12), cta_w, cta_h)
        } else {
            Rect::new(
                hero_r.x + hero_r.w - hero_pad_x - cta_w,
                hero_r.y + (hero_r.h - cta_h) / 2,
                cta_w,
                cta_h,
            )
        };
        draw_button(
            surf,
            text,
            icons,
            cta_r,
            cta_label,
            Some(IconKind::Refresh),
            ButtonStyle::Primary,
            state.hovered == Some(&HitTarget::RefreshBtn),
            !state.checking,
            pal,
            scale,
            clip_y0,
            clip_y1,
        );
        if let Some(hr) = clip_hit_rect(cta_r, clip_y0, clip_y1) {
            layout.hits.push(HitBox {
                rect: hr,
                target: HitTarget::RefreshBtn,
                enabled: !state.checking,
            });
        }
    }

    cy += hero_h + s(22);

    // ------------------------------------------------------------------ Section Heading
    let (h2_asc, _, h2_lh) = text.line_metrics(15.0, scale, FontRole::UiBold);
    draw_text_clipped(
        surf,
        text,
        content_x,
        cy + h2_asc,
        content_x + content_w,
        clip_y0,
        clip_y1,
        i18n::tr("Security & system checks"),
        15.0,
        scale,
        FontRole::UiBold,
        pal.heading,
    );
    cy += h2_lh + s(12);

    // ------------------------------------------------------------------ Responsive 2-Column Tiles Grid
    let grid_gap = s(14);
    let cols =
        (((content_w + grid_gap) / (s(TILE_MIN_W) + grid_gap)) as usize).clamp(1, MAX_COLUMNS);
    layout.columns = cols;

    let active_areas: Vec<&str> = ORDER
        .iter()
        .copied()
        .filter(|a| !state.tiles.get(*a).map(|t| t.dismissed).unwrap_or(false))
        .collect();
    let dismissed_areas: Vec<&str> = ORDER
        .iter()
        .copied()
        .filter(|a| state.tiles.get(*a).map(|t| t.dismissed).unwrap_or(false))
        .collect();

    cy = render_tile_grid(
        surf,
        text,
        icons,
        state,
        pal,
        &active_areas,
        cols,
        content_x,
        cy,
        content_w,
        grid_gap,
        clip_y0,
        clip_y1,
        layout,
    );

    // ------------------------------------------------------------------ Collapsible Dismissed Section
    if !dismissed_areas.is_empty() {
        cy += s(18);
        let arrow = if state.dismissed_expanded {
            "\u{25be}"
        } else {
            "\u{25b8}"
        };
        let toggle_lbl = format!("{} ({}) {arrow}", i18n::tr("Dismissed"), dismissed_areas.len());
        let tw = text.measure_width(&toggle_lbl, 15.0, scale, FontRole::UiBold);
        let toggle_r = Rect::new(content_x, cy, tw + s(10), h2_lh + s(6));
        let toggle_hov = state.hovered == Some(&HitTarget::DismissedToggle);
        draw_text_clipped(
            surf,
            text,
            toggle_r.x,
            toggle_r.y + s(3) + h2_asc,
            content_x + content_w,
            clip_y0,
            clip_y1,
            &toggle_lbl,
            15.0,
            scale,
            FontRole::UiBold,
            if toggle_hov { pal.link } else { pal.text_dim },
        );
        if let Some(hr) = clip_hit_rect(toggle_r, clip_y0, clip_y1) {
            layout.hits.push(HitBox {
                rect: hr,
                target: HitTarget::DismissedToggle,
                enabled: true,
            });
        }
        cy += toggle_r.h + s(10);

        if state.dismissed_expanded {
            cy = render_tile_grid(
                surf,
                text,
                icons,
                state,
                pal,
                &dismissed_areas,
                cols,
                content_x,
                cy,
                content_w,
                grid_gap,
                clip_y0,
                clip_y1,
                layout,
            );
        }
    }

    (cy + pad_y) - (viewport_y - state.scroll_y)
}

#[allow(clippy::too_many_arguments)]
fn render_tile_grid(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut SecurityIcons,
    state: &ViewState<'_>,
    pal: &Palette,
    areas: &[&str],
    cols: usize,
    x0: i32,
    mut cy: i32,
    total_w: i32,
    gap: i32,
    clip_y0: i32,
    clip_y1: i32,
    layout: &mut FrameLayout,
) -> i32 {
    if areas.is_empty() {
        return cy;
    }
    let scale = state.scale.max(0.5);
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let bw = (1.0 * scale).round().max(1.0) as i32;
    let tile_w = (total_w - gap * (cols as i32 - 1)) / cols as i32;
    let tile_h = s(TILE_MIN_H);
    let badge_sz = s(40);
    let ico_sz = s(22).max(16) as u32;
    let chev_sz = s(15).max(12) as u32;
    let pad_x = s(16);
    let pad_top = s(15);
    let pad_bot = s(14);
    let (h3_asc, h3_desc, _) = text.line_metrics(14.5, scale, FontRole::UiBold);
    let (st_asc, _, st_lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let (hint_asc, hint_desc, _) = text.line_metrics(11.5, scale, FontRole::UiRegular);

    for (i, &area) in areas.iter().enumerate() {
        let row = i / cols;
        let col = i % cols;
        let tx = x0 + (col as i32) * (tile_w + gap);
        let ty = cy + (row as i32) * (tile_h + gap);
        let r = Rect::new(tx, ty, tile_w, tile_h);

        let tile_opt = state.tiles.get(area);
        let area_str = area.to_string();
        let is_hovered = match state.hovered {
            Some(HitTarget::TileBody(a))
            | Some(HitTarget::TileFixBtn(a))
            | Some(HitTarget::TileDismissBtn(a)) => a == area,
            _ => false,
        };

        let visible = r.y + r.h > clip_y0 && r.y < clip_y1;
        if visible {
            draw_surface_card(surf, r.x, r.y, r.w, r.h, is_hovered, scale, pal);

            let card_bg = if is_hovered { pal.tile_hover } else { pal.tile };
            let (pill_txt, pill_bg, pill_fg, dot_col) = pal.pill_spec(tile_opt);

            // Vector icon badge (10 lpx tile radius)
            let badge_x = r.x + pad_x;
            let badge_y = r.y + pad_top;
            let badge_rad = ModernTokens::radius_px(pal.tok.r_tile, badge_sz, badge_sz, scale);
            let is_semantic = tile_opt
                .map(|t| !t.dismissed && matches!(t.state.as_str(), GOOD | WARN | BAD))
                .unwrap_or(false);
            let badge_bg = if is_semantic {
                mix_rgb(card_bg, dot_col, if pal.tok.is_light { 0.12 } else { 0.16 })
            } else {
                pal.tok.card2
            };
            let badge_bdr = if is_semantic {
                mix_rgb(pal.tok.border, dot_col, 0.32)
            } else {
                pal.tok.border
            };
            let ico_col = if is_semantic {
                if pal.tok.is_light {
                    pill_fg
                } else {
                    dot_col
                }
            } else {
                pal.text_dim
            };
            fill_rounded_rect(surf, badge_x, badge_y, badge_sz, badge_sz, badge_rad, badge_bg);
            stroke_rounded_rect(
                surf,
                badge_x,
                badge_y,
                badge_sz,
                badge_sz,
                badge_rad,
                bw,
                badge_bdr,
            );
            blit_icon_clipped(
                surf,
                icons,
                IconKind::for_area(area),
                ico_sz,
                ico_col,
                badge_x + (badge_sz - ico_sz as i32) / 2,
                badge_y + (badge_sz - ico_sz as i32) / 2,
                clip_y0,
                clip_y1,
            );

            // Right cluster: status dot + pill + click-through chevron
            let chev_x = r.x + r.w - pad_x - chev_sz as i32;
            let chev_y = badge_y + (badge_sz - chev_sz as i32) / 2;
            blit_icon_clipped(
                surf,
                icons,
                IconKind::ChevronRight,
                chev_sz,
                if is_hovered { pal.text } else { pal.text_dim },
                chev_x,
                chev_y,
                clip_y0,
                clip_y1,
            );

            let (pill_w, pill_h) = measure_pill(text, pill_txt, scale);
            let pill_x = chev_x - s(6) - pill_w;
            let pill_y = badge_y + (badge_sz - pill_h) / 2;
            draw_pill(
                surf, text, pill_x, pill_y, pill_txt, pill_bg, pill_fg, dot_col, &pal.tok, scale,
                clip_y0, clip_y1,
            );

            // Area title aligned vertically with icon badge, elided cleanly before status pill
            let title_x = badge_x + badge_sz + s(12);
            let title_max_w = (pill_x - s(8) - title_x).max(s(40));
            let title_elided = text.elide_right(
                i18n::tr(checks::title_of(area)),
                title_max_w,
                14.5,
                scale,
                FontRole::UiBold,
            );
            let title_y = badge_y + (badge_sz - (h3_asc + h3_desc)) / 2 + h3_asc;
            draw_text_clipped(
                surf,
                text,
                title_x,
                title_y,
                pill_x - s(6),
                clip_y0,
                clip_y1,
                &title_elided,
                14.5,
                scale,
                FontRole::UiBold,
                pal.text,
            );

            // Concise live status line (wrapped, max 2 lines)
            let inner_w = (r.w - pad_x * 2).max(40);
            let mut iy = badge_y + badge_sz + s(10);
            let status_txt = match tile_opt {
                None => i18n::tr("Checking\u{2026}").to_string(),
                Some(t) if t.dismissed => {
                    let st = tr_display(&t.status);
                    if i18n::current_locale() == "en" {
                        format!("{st} (dismissed)")
                    } else {
                        format!("{st} ({})", i18n::tr("Dismissed"))
                    }
                }
                Some(t) => tr_display(&t.status).into_owned(),
            };
            let st_lines = wrap_lines(text, &status_txt, 12.0, scale, FontRole::UiRegular, inner_w);
            for line in st_lines.iter().take(2) {
                draw_text_clipped(
                    surf,
                    text,
                    r.x + pad_x,
                    iy + st_asc,
                    r.x + r.w - pad_x,
                    clip_y0,
                    clip_y1,
                    line,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                iy += st_lh + s(2);
            }

            // Tile body hit box pushed FIRST so action buttons take priority
            if let Some(hr) = clip_hit_rect(r, clip_y0, clip_y1) {
                layout.hits.push(HitBox {
                    rect: hr,
                    target: HitTarget::TileBody(area_str.clone()),
                    enabled: true,
                });
            }

            // Bottom action row: full-pill CTA + Dismiss/Restore, or clean "View details" affordance
            if let Some(t) = tile_opt {
                let mut bx = r.x + pad_x;
                let btn_h = s(30);
                let by = r.y + r.h - pad_bot - btn_h;
                let mut drew_action = false;

                let has_dismiss_btn = matches!(t.state.as_str(), WARN | OFF | UNKNOWN);
                let dlbl = if t.dismissed {
                    i18n::tr("Restore")
                } else {
                    i18n::tr("Dismiss")
                };
                let (dw, dh) = if has_dismiss_btn {
                    measure_button(text, dlbl, scale, false, 68, false)
                } else {
                    (0, btn_h)
                };

                if let Some(ref fix) = t.fix {
                    if matches!(t.state.as_str(), WARN | BAD | OFF) && !t.dismissed {
                        let primary = matches!(t.state.as_str(), WARN | BAD);
                        let fix_lbl = tr_display(&fix.label);
                        let (btn_w, bh) =
                            measure_button(text, &fix_lbl, scale, true, 72, false);
                        let max_fix_w = if has_dismiss_btn {
                            (inner_w - dw - s(8)).max(s(90))
                        } else {
                            inner_w
                        };
                        let br = Rect::new(bx, by, btn_w.min(max_fix_w), bh);
                        let b_hov =
                            state.hovered == Some(&HitTarget::TileFixBtn(area_str.clone()));
                        draw_button(
                            surf,
                            text,
                            icons,
                            br,
                            &fix_lbl,
                            None,
                            if primary {
                                ButtonStyle::Primary
                            } else {
                                ButtonStyle::Secondary
                            },
                            b_hov,
                            true,
                            pal,
                            scale,
                            clip_y0,
                            clip_y1,
                        );
                        if let Some(hr) = clip_hit_rect(br, clip_y0, clip_y1) {
                            layout.hits.push(HitBox {
                                rect: hr,
                                target: HitTarget::TileFixBtn(area_str.clone()),
                                enabled: true,
                            });
                        }
                        bx += br.w + s(8);
                        drew_action = true;
                    }
                }

                if has_dismiss_btn {
                    let dr = Rect::new(bx, by, dw, dh);
                    if dr.x + dr.w <= r.x + r.w - pad_x + s(4) {
                        let d_hov =
                            state.hovered == Some(&HitTarget::TileDismissBtn(area_str.clone()));
                        draw_button(
                            surf,
                            text,
                            icons,
                            dr,
                            dlbl,
                            None,
                            ButtonStyle::Dismiss,
                            d_hov,
                            true,
                            pal,
                            scale,
                            clip_y0,
                            clip_y1,
                        );
                        if let Some(hr) = clip_hit_rect(dr, clip_y0, clip_y1) {
                            layout.hits.push(HitBox {
                                rect: hr,
                                target: HitTarget::TileDismissBtn(area_str.clone()),
                                enabled: true,
                            });
                        }
                        drew_action = true;
                    }
                }

                if !drew_action {
                    let hint_y = by + (btn_h - (hint_asc + hint_desc)) / 2 + hint_asc;
                    draw_text_clipped(
                        surf,
                        text,
                        r.x + pad_x,
                        hint_y,
                        r.x + r.w - pad_x,
                        clip_y0,
                        clip_y1,
                        i18n::tr("View details \u{2192}"),
                        11.5,
                        scale,
                        FontRole::UiRegular,
                        if is_hovered { pal.link } else { pal.text_dim },
                    );
                }
            }
        }
    }

    let num_rows = areas.len().div_ceil(cols);
    cy += (num_rows as i32) * tile_h + ((num_rows.saturating_sub(1)) as i32) * gap;
    cy
}

// ============================================================================
// Area Detail Page Renderer
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn render_area_page(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    icons: &mut SecurityIcons,
    state: &ViewState<'_>,
    pal: &Palette,
    area_x: i32,
    viewport_y: i32,
    area_w: i32,
    viewport_h: i32,
    layout: &mut FrameLayout,
) -> i32 {
    let scale = state.scale.max(0.5);
    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let bw = (1.0 * scale).round().max(1.0) as i32;
    let clip_y0 = viewport_y;
    let clip_y1 = viewport_y + viewport_h;

    let pad_x = s(28);
    let pad_y = s(20);
    let content_x = area_x + pad_x;
    let content_w = (area_w - pad_x * 2).max(s(220));

    let area = state.page;
    let area_str = area.to_string();
    let tile_opt = state.tiles.get(area);

    let mut cy = viewport_y + pad_y - state.scroll_y;

    // ------------------------------------------------------------------ Top Utility Row
    let about_lbl = i18n::tr("About");
    let theme_lbl = i18n::tr("Theme \u{25be}");
    let (about_w, btn_h) = measure_button(text, about_lbl, scale, false, 74, false);
    let (theme_w, _) = measure_button(text, theme_lbl, scale, false, 84, false);
    let ref_lbl = if state.checking {
        i18n::tr("Scanning\u{2026}")
    } else {
        i18n::tr("Refresh")
    };
    let (ref_w, _) = measure_button(text, ref_lbl, scale, false, 88, true);
    let btn_gap = s(8);

    let about_r = Rect::new(content_x + content_w - about_w, cy, about_w, btn_h);
    let theme_r = Rect::new(about_r.x - btn_gap - theme_w, cy, theme_w, btn_h);
    let ref_r = Rect::new(theme_r.x - btn_gap - ref_w, cy, ref_w, btn_h);

    let (crumb_asc, crumb_desc, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let crumb_y = cy + (btn_h - (crumb_asc + crumb_desc)) / 2 + crumb_asc;
    let crumb_full = format!(
        "{}  /  {}",
        i18n::tr("Security Overview"),
        i18n::tr(checks::title_of(area))
    );
    let crumb_max_x = (ref_r.x - s(10)).max(content_x + s(60));
    let crumb_txt = text.elide_right(
        &crumb_full,
        crumb_max_x - content_x,
        12.0,
        scale,
        FontRole::UiRegular,
    );
    draw_text_clipped(
        surf,
        text,
        content_x,
        crumb_y,
        crumb_max_x,
        clip_y0,
        clip_y1,
        &crumb_txt,
        12.0,
        scale,
        FontRole::UiRegular,
        pal.text_dim,
    );

    draw_button(
        surf,
        text,
        icons,
        ref_r,
        ref_lbl,
        Some(IconKind::Refresh),
        ButtonStyle::Header,
        state.hovered == Some(&HitTarget::RefreshBtn),
        !state.checking,
        pal,
        scale,
        clip_y0,
        clip_y1,
    );
    draw_button(
        surf,
        text,
        icons,
        theme_r,
        theme_lbl,
        None,
        ButtonStyle::Header,
        state.hovered == Some(&HitTarget::ThemeBtn),
        true,
        pal,
        scale,
        clip_y0,
        clip_y1,
    );
    draw_button(
        surf,
        text,
        icons,
        about_r,
        about_lbl,
        None,
        ButtonStyle::Header,
        state.hovered == Some(&HitTarget::AboutBtn),
        true,
        pal,
        scale,
        clip_y0,
        clip_y1,
    );

    if let Some(hr) = clip_hit_rect(ref_r, clip_y0, clip_y1) {
        layout.hits.push(HitBox {
            rect: hr,
            target: HitTarget::RefreshBtn,
            enabled: !state.checking,
        });
    }
    if let Some(hr) = clip_hit_rect(theme_r, clip_y0, clip_y1) {
        layout.hits.push(HitBox {
            rect: hr,
            target: HitTarget::ThemeBtn,
            enabled: true,
        });
        layout.theme_btn_rect = Some(theme_r);
    }
    if let Some(hr) = clip_hit_rect(about_r, clip_y0, clip_y1) {
        layout.hits.push(HitBox {
            rect: hr,
            target: HitTarget::AboutBtn,
            enabled: true,
        });
    }

    cy += btn_h + s(14);

    // ------------------------------------------------------------------ Area Hero Card (12 lpx)
    let card_pad_x = s(22);
    let card_pad_y = s(20);
    let badge_sz = s(54);
    let ico_sz = s(30).max(22) as u32;
    let tx = content_x + card_pad_x + badge_sz + s(16);
    let tw_avail = (content_x + content_w - card_pad_x - tx).max(s(120));
    let inner_full_w = (content_x + content_w - card_pad_x) - (content_x + card_pad_x);

    let (h1_asc, _, h1_lh) = text.line_metrics(22.0, scale, FontRole::UiBold);
    let (st_asc, _, st_lh) = text.line_metrics(13.5, scale, FontRole::UiRegular);
    let (body_asc, _, body_lh) = text.line_metrics(12.0, scale, FontRole::UiRegular);

    let (ptxt, pbg, pfg, pdot) = pal.pill_spec(tile_opt);
    let (pill_w, pill_h) = measure_pill(text, ptxt, scale);

    let status_lines = match tile_opt {
        None => vec![i18n::tr("Checking\u{2026}").to_string()],
        Some(t) => {
            let st_tr = tr_display(&t.status);
            let st_txt = if t.dismissed {
                if i18n::current_locale() == "en" {
                    format!("{st_tr}  (dismissed)")
                } else {
                    format!("{st_tr}  ({})", i18n::tr("Dismissed"))
                }
            } else {
                st_tr.into_owned()
            };
            wrap_lines(text, &st_txt, 13.5, scale, FontRole::UiRegular, tw_avail)
        }
    };

    let note_lines = match tile_opt {
        Some(t) if !t.note.is_empty() => {
            let note_tr = tr_display(&t.note);
            wrap_lines(text, &note_tr, 12.0, scale, FontRole::UiRegular, inner_full_w)
        }
        _ => Vec::new(),
    };

    // Measure action pills (primary fix + more actions) wrapping cleanly across lines
    let mut action_btns: Vec<(String, bool, bool, HitTarget, i32, i32)> = Vec::new();
    if let Some(t) = tile_opt {
        if let Some(ref fix) = t.fix {
            let primary = matches!(t.state.as_str(), WARN | BAD) && !t.dismissed;
            let installed = launch::argv_of(fix, state.probe).is_some();
            let fix_lbl = tr_display(&fix.label).into_owned();
            let (w, h) = measure_button(
                text,
                &fix_lbl,
                scale,
                button_is_bold(if primary { ButtonStyle::Primary } else { ButtonStyle::Secondary }, installed),
                92,
                false,
            );
            action_btns.push((
                fix_lbl,
                primary,
                installed,
                HitTarget::AreaFixBtn(area_str.clone()),
                w.min(inner_full_w),
                h,
            ));
        }
        for (idx, m) in t.more.iter().enumerate() {
            let installed = launch::argv_of(m, state.probe).is_some();
            let m_lbl = tr_display(&m.label).into_owned();
            let (w, h) = measure_button(
                text,
                &m_lbl,
                scale,
                button_is_bold(ButtonStyle::Secondary, installed),
                92,
                false,
            );
            action_btns.push((
                m_lbl,
                false,
                installed,
                HitTarget::AreaMoreLink(area_str.clone(), idx),
                w.min(inner_full_w),
                h,
            ));
        }
    }

    let act_gap_x = s(10);
    let act_gap_y = s(8);
    type ActionBtnItem = (String, bool, bool, HitTarget, i32, i32);
    let mut act_rows: Vec<Vec<ActionBtnItem>> = Vec::new();
    if !action_btns.is_empty() {
        let mut cur = Vec::new();
        let mut cur_w = 0i32;
        for item in action_btns {
            if !cur.is_empty() && cur_w + act_gap_x + item.4 > inner_full_w {
                act_rows.push(cur);
                cur = Vec::new();
                cur_w = 0;
            }
            if !cur.is_empty() {
                cur_w += act_gap_x;
            }
            cur_w += item.4;
            cur.push(item);
        }
        if !cur.is_empty() {
            act_rows.push(cur);
        }
    }

    let header_text_h = h1_lh + s(5) + (status_lines.len().max(1) as i32) * (st_lh + s(2)) - s(2);
    let header_h = header_text_h.max(badge_sz);
    let mut hero_inner_h = header_h;
    if !note_lines.is_empty() {
        hero_inner_h += s(14) + (note_lines.len() as i32) * (body_lh + s(2)) - s(2);
    }
    if !act_rows.is_empty() {
        let row_h = act_rows[0][0].5;
        hero_inner_h += s(16)
            + (act_rows.len() as i32) * row_h
            + ((act_rows.len().saturating_sub(1)) as i32) * act_gap_y;
    }

    let hero_h = hero_inner_h + card_pad_y * 2;
    let hero_r = Rect::new(content_x, cy, content_w, hero_h);

    if hero_r.y + hero_r.h > clip_y0 && hero_r.y < clip_y1 {
        draw_card(surf, hero_r.x, hero_r.y, hero_r.w, hero_r.h, scale, &pal.tok);

        let is_semantic = tile_opt
            .map(|t| !t.dismissed && matches!(t.state.as_str(), GOOD | WARN | BAD))
            .unwrap_or(false);
        let badge_x = hero_r.x + card_pad_x;
        let badge_y = hero_r.y + card_pad_y;
        let badge_rad = ModernTokens::radius_px(pal.tok.r_card, badge_sz, badge_sz, scale);
        let badge_bg = if is_semantic {
            mix_rgb(
                pal.tok.card,
                pdot,
                if pal.tok.is_light { 0.12 } else { 0.16 },
            )
        } else {
            pal.tok.card2
        };
        let badge_bdr = if is_semantic {
            mix_rgb(pal.tok.border, pdot, 0.36)
        } else {
            pal.tok.border
        };
        let ico_col = if is_semantic {
            if pal.tok.is_light { pfg } else { pdot }
        } else {
            pal.text
        };

        fill_rounded_rect(surf, badge_x, badge_y, badge_sz, badge_sz, badge_rad, badge_bg);
        stroke_rounded_rect(
            surf,
            badge_x,
            badge_y,
            badge_sz,
            badge_sz,
            badge_rad,
            bw,
            badge_bdr,
        );
        blit_icon_clipped(
            surf,
            icons,
            IconKind::for_area(area),
            ico_sz,
            ico_col,
            badge_x + (badge_sz - ico_sz as i32) / 2,
            badge_y + (badge_sz - ico_sz as i32) / 2,
            clip_y0,
            clip_y1,
        );

        let title_str = i18n::tr(checks::title_of(area));
        let title_max_w = if tile_opt.is_some() {
            (tw_avail - pill_w - s(12)).max(s(80))
        } else {
            tw_avail
        };
        let title_elided = text.elide_right(title_str, title_max_w, 22.0, scale, FontRole::UiBold);
        let title_w = draw_text_clipped(
            surf,
            text,
            tx,
            badge_y + h1_asc,
            tx + title_max_w,
            clip_y0,
            clip_y1,
            &title_elided,
            22.0,
            scale,
            FontRole::UiBold,
            pal.heading,
        );

        if tile_opt.is_some()
            && tx + title_w + s(12) + pill_w <= hero_r.x + hero_r.w - card_pad_x + s(4)
        {
            let py = badge_y + ((h1_lh - pill_h) / 2).max(0);
            draw_pill(
                surf,
                text,
                tx + title_w + s(12),
                py,
                ptxt,
                pbg,
                pfg,
                pdot,
                &pal.tok,
                scale,
                clip_y0,
                clip_y1,
            );
        }

        let st_col = match tile_opt {
            Some(t) if !t.dismissed && matches!(t.state.as_str(), GOOD | WARN | BAD) => {
                pal.state_colour(&t.state)
            }
            _ => pal.text_dim,
        };
        let mut sy = badge_y + h1_lh + s(5);
        for line in &status_lines {
            draw_text_clipped(
                surf,
                text,
                tx,
                sy + st_asc,
                hero_r.x + hero_r.w - card_pad_x,
                clip_y0,
                clip_y1,
                line,
                13.5,
                scale,
                FontRole::UiRegular,
                st_col,
            );
            sy += st_lh + s(2);
        }

        let mut ay = badge_y + header_h;

        if !note_lines.is_empty() {
            ay += s(14);
            for line in &note_lines {
                draw_text_clipped(
                    surf,
                    text,
                    hero_r.x + card_pad_x,
                    ay + body_asc,
                    hero_r.x + hero_r.w - card_pad_x,
                    clip_y0,
                    clip_y1,
                    line,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                ay += body_lh + s(2);
            }
            ay -= s(2);
        }

        if !act_rows.is_empty() {
            ay += s(16);
            for row in &act_rows {
                let mut bx = hero_r.x + card_pad_x;
                let row_h = row[0].5;
                for (lbl, primary, installed, target, w, h) in row {
                    let br = Rect::new(bx, ay, *w, *h);
                    let hov = *installed && state.hovered == Some(target);
                    draw_button(
                        surf,
                        text,
                        icons,
                        br,
                        lbl,
                        None,
                        if *primary {
                            ButtonStyle::Primary
                        } else {
                            ButtonStyle::Secondary
                        },
                        hov,
                        *installed,
                        pal,
                        scale,
                        clip_y0,
                        clip_y1,
                    );
                    if let Some(hr) = clip_hit_rect(br, clip_y0, clip_y1) {
                        layout.hits.push(HitBox {
                            rect: hr,
                            target: target.clone(),
                            enabled: *installed,
                        });
                    }
                    bx += *w + act_gap_x;
                }
                ay += row_h + act_gap_y;
            }
        }
    }

    cy += hero_h;

    let Some(t) = tile_opt else {
        return (cy + pad_y) - (viewport_y - state.scroll_y);
    };

    // ------------------------------------------------------------------ Feedback Callout
    if state.last_message_area == Some(area) && !state.last_message.is_empty() {
        cy += s(12);
        let mpad_x = s(16);
        let mpad_y = s(10);
        let msg_tr = tr_display(state.last_message);
        let mlines = wrap_lines(
            text,
            &msg_tr,
            12.0,
            scale,
            FontRole::UiRegular,
            (content_w - mpad_x * 2).max(s(80)),
        );
        let mh = (mlines.len().max(1) as i32) * (body_lh + s(2)) - s(2) + mpad_y * 2;
        if cy + mh > clip_y0 && cy < clip_y1 {
            let mrad = ModernTokens::radius_px(pal.tok.r_input, content_w, mh, scale);
            fill_rounded_rect(surf, content_x, cy, content_w, mh, mrad, pal.tok.card2);
            stroke_rounded_rect(surf, content_x, cy, content_w, mh, mrad, bw, pal.tok.border);
            let mut my = cy + mpad_y;
            for line in &mlines {
                draw_text_clipped(
                    surf,
                    text,
                    content_x + mpad_x,
                    my + body_asc,
                    content_x + content_w - mpad_x,
                    clip_y0,
                    clip_y1,
                    line,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
                my += body_lh + s(2);
            }
        }
        cy += mh;
    }

    // ------------------------------------------------------------------ Warning Visibility Setting Card (Toggle Switch)
    if matches!(t.state.as_str(), WARN | OFF | UNKNOWN) {
        cy += s(14);
        let tpad_x = s(18);
        let tpad_y = s(14);
        let sw_w = s(44);
        let sw_h = s(24);
        let on_lbl = i18n::tr("On");
        let off_lbl = i18n::tr("Off");
        let state_lbl = if t.dismissed { on_lbl } else { off_lbl };
        let state_lbl_w = text
            .measure_width(on_lbl, 12.0, scale, FontRole::UiBold)
            .max(text.measure_width(off_lbl, 12.0, scale, FontRole::UiBold));
        let right_block_w = state_lbl_w + s(10) + sw_w;
        let text_max_w = (content_w - tpad_x * 2 - right_block_w - s(16)).max(s(120));

        let (ttl_asc, _, ttl_lh) = text.line_metrics(13.0, scale, FontRole::UiBold);
        let desc = i18n::tr(
            "Hide this recommendation from the Security Overview summary until its status changes.",
        );
        let desc_lines = wrap_lines(text, desc, 11.5, scale, FontRole::UiRegular, text_max_w);
        let (d_asc, _, d_lh) = text.line_metrics(11.5, scale, FontRole::UiRegular);
        let text_h = ttl_lh + s(4) + (desc_lines.len().max(1) as i32) * (d_lh + s(2)) - s(2);
        let card_h = text_h.max(sw_h) + tpad_y * 2;
        let card_r = Rect::new(content_x, cy, content_w, card_h);
        let dis_target = HitTarget::AreaDismissBtn(area_str.clone());
        let hov = state.hovered == Some(&dis_target);

        if card_r.y + card_r.h > clip_y0 && card_r.y < clip_y1 {
            draw_surface_card(surf, card_r.x, card_r.y, card_r.w, card_r.h, hov, scale, pal);

            let mut ty = card_r.y + tpad_y;
            let ttl_txt = text.elide_right(
                i18n::tr("Dismiss this recommendation"),
                text_max_w,
                13.0,
                scale,
                FontRole::UiBold,
            );
            draw_text_clipped(
                surf,
                text,
                card_r.x + tpad_x,
                ty + ttl_asc,
                card_r.x + tpad_x + text_max_w,
                clip_y0,
                clip_y1,
                &ttl_txt,
                13.0,
                scale,
                FontRole::UiBold,
                pal.text,
            );
            ty += ttl_lh + s(4);
            for line in &desc_lines {
                draw_text_clipped(
                    surf,
                    text,
                    card_r.x + tpad_x,
                    ty + d_asc,
                    card_r.x + tpad_x + text_max_w,
                    clip_y0,
                    clip_y1,
                    line,
                    11.5,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                ty += d_lh + s(2);
            }

            let sw_x = card_r.x + card_r.w - tpad_x - sw_w;
            let sw_y = card_r.y + (card_r.h - sw_h) / 2;
            draw_toggle_switch(surf, sw_x, sw_y, sw_w, sw_h, t.dismissed, &pal.tok);

            let (sl_asc, sl_desc, _) = text.line_metrics(12.0, scale, FontRole::UiBold);
            let sl_w = text.measure_width(state_lbl, 12.0, scale, FontRole::UiBold);
            let sl_x = sw_x - s(10) - sl_w;
            let sl_y = card_r.y + (card_r.h - (sl_asc + sl_desc)) / 2 + sl_asc;
            draw_text_clipped(
                surf,
                text,
                sl_x,
                sl_y,
                sw_x - s(6),
                clip_y0,
                clip_y1,
                state_lbl,
                12.0,
                scale,
                FontRole::UiBold,
                if t.dismissed { pal.accent } else { pal.text_dim },
            );

            if let Some(hr) = clip_hit_rect(card_r, clip_y0, clip_y1) {
                layout.hits.push(HitBox {
                    rect: hr,
                    target: dis_target,
                    enabled: true,
                });
            }
        }
        cy += card_h;
    }

    // ------------------------------------------------------------------ System Details Card (12 lpx)
    if !t.details.is_empty() {
        cy += s(18);
        let (h2_asc, _, h2_lh) = text.line_metrics(15.0, scale, FontRole::UiBold);
        draw_text_clipped(
            surf,
            text,
            content_x,
            cy + h2_asc,
            content_x + content_w,
            clip_y0,
            clip_y1,
            i18n::tr("System details"),
            15.0,
            scale,
            FontRole::UiBold,
            pal.heading,
        );
        cy += h2_lh + s(10);

        let dpad_x = s(18);
        let dpad_y = s(12);
        let col_gap = s(24);
        let row_pad_y = s(9);

        let mut tr_details: Vec<(String, String)> = Vec::with_capacity(t.details.len());
        let mut max_key_w = 0i32;
        for [k, v] in &t.details {
            let kt = tr_display(k).into_owned();
            let vt = tr_display(v).into_owned();
            max_key_w = max_key_w.max(text.measure_width(&kt, 12.0, scale, FontRole::UiRegular));
            tr_details.push((kt, vt));
        }
        max_key_w = max_key_w.min((content_w - dpad_x * 2 - col_gap) / 2);
        let val_x = content_x + dpad_x + max_key_w + col_gap;
        let val_w = (content_x + content_w - dpad_x - val_x).max(s(80));

        let mut wrapped_rows: Vec<(String, Vec<String>, i32)> = Vec::with_capacity(tr_details.len());
        let mut inner_h = 0i32;
        let total_rows = tr_details.len();
        for (idx, (kt, vt)) in tr_details.into_iter().enumerate() {
            let vlines = wrap_lines(text, &vt, 12.0, scale, FontRole::UiRegular, val_w);
            let n = vlines.len().max(1) as i32;
            let rh = n * (body_lh + s(2)) - s(2);
            inner_h += rh;
            if idx + 1 < total_rows {
                inner_h += row_pad_y * 2 + bw;
            }
            wrapped_rows.push((kt, vlines, rh));
        }
        inner_h = inner_h.max(body_lh);
        let card_h = inner_h + dpad_y * 2;

        if cy + card_h > clip_y0 && cy < clip_y1 {
            draw_card(surf, content_x, cy, content_w, card_h, scale, &pal.tok);

            let divider_col = mix_rgb(pal.tok.card, pal.tok.border, 0.75);
            let mut ry = cy + dpad_y;
            for (idx, (k, vlines, rh)) in wrapped_rows.into_iter().enumerate() {
                // Narrow windows cap the key column at half the card: elide, never cut a glyph.
                let key_txt = text.elide_right(&k, max_key_w, 12.0, scale, FontRole::UiRegular);
                draw_text_clipped(
                    surf,
                    text,
                    content_x + dpad_x,
                    ry + body_asc,
                    val_x - col_gap + s(4),
                    clip_y0,
                    clip_y1,
                    &key_txt,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                let mut vy = ry;
                for vl in &vlines {
                    draw_text_clipped(
                        surf,
                        text,
                        val_x,
                        vy + body_asc,
                        content_x + content_w - dpad_x,
                        clip_y0,
                        clip_y1,
                        vl,
                        12.0,
                        scale,
                        FontRole::UiRegular,
                        pal.text,
                    );
                    vy += body_lh + s(2);
                }
                ry += rh;
                if idx + 1 < total_rows {
                    let div_y = ry + row_pad_y;
                    if div_y >= clip_y0 && div_y + bw <= clip_y1 {
                        surf.fill_rect(
                            content_x + dpad_x,
                            div_y,
                            content_w - dpad_x * 2,
                            bw,
                            divider_col,
                        );
                    }
                    ry += row_pad_y * 2 + bw;
                }
            }
        }
        cy += card_h;
    }

    // ------------------------------------------------------------------ Source Footer
    if !t.source.is_empty() {
        cy += s(12);
        let (sm_asc, _, sm_lh) = text.line_metrics(11.0, scale, FontRole::UiRegular);
        let src_line = format!("{} {}", i18n::tr("Read from:"), t.source);
        let slines = wrap_lines(text, &src_line, 11.0, scale, FontRole::UiRegular, content_w);
        for line in &slines {
            draw_text_clipped(
                surf,
                text,
                content_x,
                cy + sm_asc,
                content_x + content_w,
                clip_y0,
                clip_y1,
                line,
                11.0,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            cy += sm_lh + s(2);
        }
    }

    (cy + pad_y) - (viewport_y - state.scroll_y)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_common_rs::theme;

    fn hex(rgb: Rgb) -> String {
        format!("#{:02x}{:02x}{:02x}", rgb.0, rgb.1, rgb.2)
    }

    #[test]
    fn test_wcag_contrast_both_themes() {
        for light in [false, true] {
            let p = Palette::for_mode(light, "#0078d7");
            for fg in [p.good, p.warn, p.bad, p.off] {
                for bg in [p.tile, p.window] {
                    let ratio = theme::wcag_contrast(&hex(fg), &hex(bg));
                    assert!(
                        ratio >= 4.5,
                        "light={light}: contrast {:.2} < 4.5 for {} on {}",
                        ratio,
                        hex(fg),
                        hex(bg)
                    );
                }
            }
            assert!(theme::wcag_contrast(&hex(p.text_dim), &hex(p.tile)) >= 4.5);
            assert!(theme::wcag_contrast(&hex(p.gate_text), &hex(p.gate_bg)) >= 4.5);
            assert!(theme::wcag_contrast(&hex(p.pill_good_fg), &hex(p.pill_good_bg)) >= 4.5);
            assert!(theme::wcag_contrast(&hex(p.pill_warn_fg), &hex(p.pill_warn_bg)) >= 4.5);
            assert!(theme::wcag_contrast(&hex(p.pill_bad_fg), &hex(p.pill_bad_bg)) >= 4.5);
        }
    }

    #[test]
    fn test_modern_tokens_c6_titanium_neon() {
        use nfua_common_rs::modern_ui::ModernPaletteId;
        let dark = Palette::from_tokens(ModernTokens::for_palette(
            ModernPaletteId::TitaniumNeon,
            false,
            "#3898ff",
        ));
        assert_eq!(dark.window, (0x06, 0x07, 0x09));
        assert_eq!(dark.nav, (0x0c, 0x0e, 0x13));
        assert_eq!(dark.tile, (0x12, 0x15, 0x1c));
        assert_eq!(dark.tile_hover, (0x24, 0x2b, 0x3a));
        assert_eq!(dark.tile_line, (0x2c, 0x34, 0x45));
        assert_eq!(dark.tile_line_hover, (0x4a, 0x57, 0x72));
        assert_eq!(dark.text, (0xff, 0xff, 0xff));
        assert_eq!(dark.text_dim, (0x8f, 0x9b, 0xb0));
        assert_eq!(dark.tok.r_card, 12);
        assert_eq!(dark.tok.r_input, 10);
        assert_eq!(dark.tok.r_pill, 999);
        assert_eq!(dark.tok.accent_bar_w, 4);

        let light = Palette::from_tokens(ModernTokens::for_palette(
            ModernPaletteId::TitaniumNeon,
            true,
            "#0078d7",
        ));
        assert_eq!(light.window, (0xf5, 0xf6, 0xf9));
        assert_eq!(light.nav, (0xef, 0xf1, 0xf6));
        assert_eq!(light.tile, (0xff, 0xff, 0xff));
        assert_eq!(light.tile_hover, (0xeb, 0xef, 0xf5));
        assert_eq!(light.tile_line, (0xdf, 0xe3, 0xec));
        assert_eq!(light.tile_line_hover, (0xc3, 0xca, 0xd8));
        assert_eq!(light.text, (0x17, 0x19, 0x23));
        assert_eq!(light.text_dim, (0x60, 0x67, 0x7a));
    }

    /// Regression (2026-12-04 manual QA): Secondary buttons were measured in the regular
    /// font but drawn bold, so "Allow an app through the firewall" was cut off.
    #[test]
    fn test_button_measure_font_matches_draw_font() {
        assert!(button_is_bold(ButtonStyle::Primary, true));
        assert!(button_is_bold(ButtonStyle::Primary, false));
        assert!(button_is_bold(ButtonStyle::Secondary, true));
        assert!(!button_is_bold(ButtonStyle::Secondary, false));
        assert!(!button_is_bold(ButtonStyle::Header, true));
        assert!(!button_is_bold(ButtonStyle::Dismiss, true));

        let Some(mut text) = TextEngine::new(None) else {
            return; // no fonts on this machine: the font rule above is still checked
        };
        let label = "Allow an app through the firewall";
        for scale in [1.0f32, 2.0] {
            let (w, _) = measure_button(
                &mut text,
                label,
                scale,
                button_is_bold(ButtonStyle::Secondary, true),
                92,
                false,
            );
            let bold_w = text.measure_width(label, 12.0, scale, FontRole::UiBold);
            let pad = ((28.0 * scale).round()) as i32;
            assert!(w >= bold_w + pad, "scale {scale}: button {w} < bold text {bold_w} + {pad}");
        }
    }

    /// Regression (2026-12-04 manual QA): after wheel scrolling the hover highlight stayed
    /// on the tile that used to be under the (unmoved) pointer.
    #[test]
    fn test_hover_follows_fresh_layout() {
        let mut layout = FrameLayout::default();
        layout.hits.push(HitBox {
            rect: Rect::new(0, 0, 100, 100),
            target: HitTarget::TileBody("account".into()),
            enabled: true,
        });
        layout.hits.push(HitBox {
            rect: Rect::new(10, 10, 40, 20),
            target: HitTarget::TileFixBtn("account".into()),
            enabled: true,
        });
        assert_eq!(layout.hover_at(None), None);
        assert_eq!(layout.hover_at(Some((500, 500))), None);
        assert_eq!(
            layout.hover_at(Some((80, 80))),
            Some(HitTarget::TileBody("account".into()))
        );
        // Buttons are hit before the tile body that contains them.
        assert_eq!(
            layout.hover_at(Some((20, 20))),
            Some(HitTarget::TileFixBtn("account".into()))
        );
    }

    #[test]
    fn test_i18n_ukrainian_render_and_widths() {
        struct LocaleReset(String);
        impl Drop for LocaleReset {
            fn drop(&mut self) {
                let _ = i18n::set_active_locale(&self.0);
            }
        }
        let _guard = LocaleReset(i18n::active_locale());
        i18n::set_active_locale("uk").unwrap();
        assert_eq!(tr_display("Firewall").as_ref(), "Брандмауер");
        assert_eq!(tr_display("Turn on Firewall").as_ref(), "Увімкнути брандмауер");
        assert_eq!(tr_display("System details").as_ref(), "Деталі системи");
        assert_eq!(tr_display("Public network").as_ref(), "Публічна мережа");
        assert!(tr_display("3 security updates waiting").contains("оновлення безпеки"));
        assert!(tr_display("2 mitigated, 1 vulnerable, 5 not affected").contains("не зачеплено"));

        let pal = Palette::for_mode(false, "#3898ff");
        assert_eq!(pal.pill_spec(None).0, "Перевірка…");

        if let Some(mut text) = TextEngine::new(None) {
            let scale = 2.0f32;
            let label = i18n::tr("Allow an app through the firewall");
            let (w, _) = measure_button(&mut text, label, scale, true, 92, false);
            let tw = text.measure_width(label, 12.0, scale, FontRole::UiBold);
            assert!(w >= tw + 56, "Ukrainian button width must fit full label");

            let mut icons = SecurityIcons::new();
            let mut surf = ShmSurface::new_offscreen(2320, 1520);
            let mut tiles = HashMap::new();
            for &area in ORDER {
                tiles.insert(
                    area.to_string(),
                    Tile {
                        id: area.to_string(),
                        title: checks::title_of(area).to_string(),
                        state: WARN.to_string(),
                        tier: "recommended".into(),
                        status: "Off — recommended to turn on".into(),
                        details: vec![
                            ["Firewall".into(), "Off".into()],
                            ["Starts with the PC".into(), "No".into()],
                        ],
                        note: "Turning on the firewall helps block unexpected incoming connections from the network.".into(),
                        fix: Some(checks::Action::new("Turn on Firewall", "nfua-firewall", &["--page", "onoff"])),
                        more: vec![checks::Action::new("Allow an app through the firewall", "nfua-firewall", &["--page", "apps"])],
                        source: "nfua-firewall --list --json".into(),
                        took: 0.01,
                        dismissed: area == "mitigations",
                    },
                );
            }
            let probe = Probe::from_env(HashMap::new());
            for page in ["home", "firewall"] {
                let st = ViewState {
                    page,
                    tiles: &tiles,
                    checking: false,
                    checked_at: Some(1_700_000_000.0),
                    gate_text: crate::safety::READONLY_GATE,
                    last_message: "",
                    last_message_area: None,
                    dismissed_expanded: true,
                    scroll_y: 0,
                    dragging_scroll: false,
                    hovered: None,
                    light: false,
                    accent_hex: "#3898ff",
                    scale,
                    probe: &probe,
                };
                let layout = render_frame(&mut surf, &mut text, &mut icons, &st);
                assert!(!layout.hits.is_empty());
            }
        }
    }
}
