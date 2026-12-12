//! NFUA OS Modern Design Code (**C6 — Titanium Neon** + Code C plush shapes)
//! layout and renderer for NFUA Phone Link (Main Window + Quick-Reply Dialog)
//! across 100%–200%+ HiDPI displays (`1366×768@100%`, `1920×1080@150%`, `3840×2160@200%`).

use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::modern_ui::{
    draw_card, draw_toggle_switch, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

use crate::icons::{self, IconKind};
use crate::model::{
    self, BatteryState, DeviceInfo, NotificationItem, StatusSnapshot, TransferInfo, COMMAND,
    OPTION_ITEMS, PHONE_APP_NAME, PHONE_APP_STORES,
};
use crate::palette::{Palette, Rgb};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Help,
    Device,
    Settings,
    Offline,
}

impl Page {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Help => "help",
            Self::Device => "device",
            Self::Settings => "settings",
            Self::Offline => "offline",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "help" => Some(Self::Help),
            "device" => Some(Self::Device),
            "settings" => Some(Self::Settings),
            "offline" => Some(Self::Offline),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WidgetId {
    DeviceRow(String),
    LookForPhones,
    HowToConnect,
    SettingsLink,
    AddrInput,
    AddrConnect,
    FirewallHelp,
    PairKeyBadge,
    PairBtn,
    RefuseBtn,
    CancelPairBtn,
    SendFilesBtn,
    SendClipboardBtn,
    RingBtn,
    UnpairLink,
    NameInput,
    RenameBtn,
    OptionCheck(String),
    FolderBtn,
    FirewallSettings,
    StartDaemonBtn,
    NotifReply(String),
    NotifDismiss(String),
    ReplyInput,
    ReplySendBtn,
    ReplyCancelBtn,
}

#[derive(Debug, Clone)]
pub struct HitTarget {
    pub id: WidgetId,
    pub rect: Rect,
    pub enabled: bool,
    pub is_link: bool,
    pub is_input: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollTarget {
    Devices,
    Notifs,
}

#[derive(Debug, Clone, Default)]
pub struct HitMap {
    pub targets: Vec<HitTarget>,
    pub device_list_rect: Option<Rect>,
    pub right_pane_rect: Option<Rect>,
    pub notif_list_rect: Option<Rect>,
    pub device_sb: Option<VScrollbar>,
    pub notif_sb: Option<VScrollbar>,
}

impl HitMap {
    pub fn hit(&self, x: i32, y: i32) -> Option<&HitTarget> {
        self.targets.iter().rev().find(|t| t.rect.contains(x, y))
    }
}

#[derive(Debug, Clone, Default)]
pub struct TextFieldState {
    pub text: String,
    pub cursor: usize, // byte offset aligned to UTF-8 char boundary
    pub max_chars: usize,
    pub selected_all: bool,
}

impl TextFieldState {
    pub fn new(max_chars: usize) -> Self {
        Self {
            text: String::new(),
            cursor: 0,
            max_chars,
            selected_all: false,
        }
    }

    pub fn set_text(&mut self, s: String) {
        self.text = s.chars().take(self.max_chars).collect();
        self.cursor = self.text.len();
        self.selected_all = false;
    }

    pub fn insert_str(&mut self, s: &str) {
        if self.selected_all {
            self.text.clear();
            self.cursor = 0;
            self.selected_all = false;
        }
        let cur_chars = self.text.chars().count();
        let avail = self.max_chars.saturating_sub(cur_chars);
        if avail == 0 {
            return;
        }
        let add: String = s.chars().take(avail).collect();
        self.cursor = self.cursor.min(self.text.len());
        while !self.text.is_char_boundary(self.cursor) && self.cursor > 0 {
            self.cursor -= 1;
        }
        self.text.insert_str(self.cursor, &add);
        self.cursor += add.len();
    }

    pub fn backspace(&mut self) {
        if self.selected_all {
            self.text.clear();
            self.cursor = 0;
            self.selected_all = false;
            return;
        }
        if self.cursor == 0 || self.text.is_empty() {
            return;
        }
        self.cursor = self.cursor.min(self.text.len());
        let mut prev = self.cursor - 1;
        while prev > 0 && !self.text.is_char_boundary(prev) {
            prev -= 1;
        }
        self.text.drain(prev..self.cursor);
        self.cursor = prev;
    }

    pub fn delete_fwd(&mut self) {
        if self.selected_all {
            self.text.clear();
            self.cursor = 0;
            self.selected_all = false;
            return;
        }
        if self.cursor >= self.text.len() {
            return;
        }
        let mut next = self.cursor + 1;
        while next < self.text.len() && !self.text.is_char_boundary(next) {
            next += 1;
        }
        self.text.drain(self.cursor..next);
    }

    pub fn move_left(&mut self) {
        self.selected_all = false;
        if self.cursor == 0 {
            return;
        }
        let mut prev = self.cursor - 1;
        while prev > 0 && !self.text.is_char_boundary(prev) {
            prev -= 1;
        }
        self.cursor = prev;
    }

    pub fn move_right(&mut self) {
        self.selected_all = false;
        if self.cursor >= self.text.len() {
            return;
        }
        let mut next = self.cursor + 1;
        while next < self.text.len() && !self.text.is_char_boundary(next) {
            next += 1;
        }
        self.cursor = next;
    }

    pub fn home(&mut self) {
        self.selected_all = false;
        self.cursor = 0;
    }

    pub fn end(&mut self) {
        self.selected_all = false;
        self.cursor = self.text.len();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusField {
    None,
    AddrInput,
    NameInput,
}

pub fn tr_device_state_text(dev: &DeviceInfo) -> String {
    match dev.state.as_str() {
        "requested" => return i18n::tr("Pairing...").into(),
        "requested-by-peer" => return i18n::tr("Wants to pair").into(),
        _ => {}
    }
    if !dev.paired {
        return i18n::tr("Not paired").into();
    }
    if !dev.reachable {
        return i18n::tr("Not connected").into();
    }
    let mut text = i18n::tr("Connected").to_string();
    if let Some(ref b) = dev.battery {
        if b.charge >= 0 {
            text.push_str(&format!(" · {}%", b.charge));
            if b.charging {
                text.push_str(i18n::tr(" (charging)"));
            }
        }
    }
    text
}

pub fn tr_transfer_label_text(tr: &TransferInfo) -> String {
    let arrow = if tr.direction == "out" { "→" } else { "←" };
    match tr.ok {
        Some(true) => {
            let verb = if tr.direction == "out" {
                i18n::tr("Sent")
            } else {
                i18n::tr("Received")
            };
            format!("{arrow} {} — {verb}", tr.name)
        }
        Some(false) => {
            let why = if tr.why.is_empty() {
                std::borrow::Cow::Borrowed(i18n::tr("Failed"))
            } else {
                i18n::tr_dyn(&tr.why)
            };
            format!("{arrow} {} — {why}", tr.name)
        }
        None => format!("{arrow} {} — {}", tr.name, model::fmt_size(tr.total)),
    }
}

/// Complete immutable snapshot of UI state passed to `render_main`.
pub struct MainUiState<'a> {
    pub status: &'a StatusSnapshot,
    pub page: Page,
    pub selected_device: Option<&'a str>,
    pub hover: Option<&'a WidgetId>,
    pub pressed: Option<&'a WidgetId>,
    pub focus: FocusField,
    pub addr_field: &'a TextFieldState,
    pub name_field: &'a TextFieldState,
    pub read_only_reason: Option<&'a str>,
    pub error_text: Option<&'a str>,
    pub device_scroll: i32,
    pub notif_scroll: i32,
    pub sb_hover: Option<ScrollTarget>,
    pub sb_drag: Option<ScrollTarget>,
    pub xdnd_hover: bool,
    pub caret_visible: bool,
}

#[inline]
pub fn px(v: f32, scale: f32) -> i32 {
    (v * scale).round() as i32
}

#[inline]
pub fn px1(scale: f32) -> i32 {
    px(1.0, scale).max(1)
}

/// Word-wrap `text` into lines fitting within `max_w` physical pixels.
pub fn wrap_lines(
    text_engine: &mut TextEngine,
    text: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    max_w: i32,
) -> Vec<String> {
    let limit = max_w.max(40);
    let mut out = Vec::new();
    for para in text.split('\n') {
        if para.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            if text_engine
                .layout_line(&cand, logical_px, scale, role)
                .width_phys
                <= limit
            {
                cur = cand;
                continue;
            }
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            if text_engine
                .layout_line(word, logical_px, scale, role)
                .width_phys
                <= limit
            {
                cur = word.to_string();
                continue;
            }
            // Single long token (e.g. hex fingerprint) -> split by character, also when it
            // follows other words on the line (it used to overflow and get clipped then).
            for ch in word.chars() {
                let mut next = cur.clone();
                next.push(ch);
                let nw = text_engine
                    .layout_line(&next, logical_px, scale, role)
                    .width_phys;
                if nw > limit && !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    cur.push(ch);
                } else {
                    cur = next;
                }
            }
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// True when a row `[y, y + h)` shows at least one pixel inside the viewport `[top, bottom)`.
pub fn row_intersects(y: i32, h: i32, top: i32, bottom: i32) -> bool {
    y + h > top && y < bottom
}

/// The part of `r` inside the vertical band `[top, bottom)`, or `None` when nothing is left.
pub fn clip_rect_v(r: Rect, top: i32, bottom: i32) -> Option<Rect> {
    let y0 = r.y.max(top);
    let y1 = (r.y + r.h).min(bottom);
    (y1 > y0 && r.w > 0).then_some(Rect {
        x: r.x,
        y: y0,
        w: r.w,
        h: y1 - y0,
    })
}

/// Saved copy of a rectangle of the back buffer, put back after drawing that may overflow.
pub struct PixelBand {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    data: Vec<u8>,
}

impl PixelBand {
    pub fn save(surf: &ShmSurface, x: i32, y: i32, w: i32, h: i32) -> Self {
        let sw = surf.width() as i32;
        let sh = surf.height() as i32;
        let x0 = x.clamp(0, sw);
        let y0 = y.clamp(0, sh);
        let x1 = (x + w).clamp(0, sw);
        let y1 = (y + h).clamp(0, sh);
        let (w, h) = ((x1 - x0).max(0), (y1 - y0).max(0));
        let mut data = Vec::with_capacity((w * h * 4) as usize);
        let px = surf.pixels();
        for row in y0..y0 + h {
            let off = ((row * sw + x0) * 4) as usize;
            data.extend_from_slice(&px[off..off + (w * 4) as usize]);
        }
        Self {
            x: x0,
            y: y0,
            w,
            h,
            data,
        }
    }

    pub fn restore(&self, surf: &mut ShmSurface) {
        if self.w <= 0 || self.h <= 0 {
            return;
        }
        let sw = surf.width() as i32;
        let row_bytes = (self.w * 4) as usize;
        let px = surf.pixels_mut();
        for (i, row) in (self.y..self.y + self.h).enumerate() {
            let off = ((row * sw + self.x) * 4) as usize;
            px[off..off + row_bytes].copy_from_slice(&self.data[i * row_bytes..(i + 1) * row_bytes]);
        }
    }
}

/// Collapse newlines, tabs and runs of spaces into single spaces so phone-supplied text
/// (notification bodies, device names) renders as one clean line.
pub fn single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Single-line text clipped to `max_x` with a trailing ellipsis instead of a hard cut.
pub fn fit_line(
    text_engine: &mut TextEngine,
    text: &str,
    x: i32,
    max_x: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> String {
    text_engine.elide_right(&single_line(text), max_x - x, logical_px, scale, role)
}

#[allow(clippy::too_many_arguments)]
fn draw_text_fit(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    x: i32,
    baseline: i32,
    max_x: i32,
    text: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color: Rgb,
) {
    let fitted = fit_line(text_engine, text, x, max_x, logical_px, scale, role);
    if !fitted.is_empty() {
        surf.draw_text(text_engine, x, baseline, max_x, &fitted, logical_px, scale, role, color);
    }
}

#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
fn draw_wrapped(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    x: i32,
    y: i32,
    max_w: i32,
    text: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color: Rgb,
) -> i32 {
    let lines = wrap_lines(text_engine, text, logical_px, scale, role, max_w);
    let sample = text_engine.layout_line("Ag", logical_px, scale, role);
    let lh = sample.line_height_phys.max(px(logical_px * 1.35, scale));
    let asc = sample.ascent_phys.max(px(logical_px * 0.9, scale));
    let mut cy = y;
    for line in &lines {
        if !line.is_empty() {
            surf.draw_text(
                text_engine,
                x,
                cy + asc,
                x + max_w,
                line,
                logical_px,
                scale,
                role,
                color,
            );
        }
        cy += lh;
    }
    cy - y
}

/// Code C full-pill (`999 lpx`) button: solid accent primary, titanium secondary, or danger pill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PillStyle {
    Secondary,
    Primary,
    Danger,
}

#[allow(clippy::too_many_arguments)]
fn draw_pill_button(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    icon_loader: &mut IconLoader,
    pal: &Palette,
    scale: f32,
    rect: Rect,
    label: &str,
    icon: Option<IconKind>,
    enabled: bool,
    hovered: bool,
    pressed: bool,
    style: PillStyle,
) {
    let tok = &pal.tok;
    let r = ModernTokens::radius_px(tok.r_pill, rect.w, rect.h, scale);
    let bw = px1(scale);

    let (bg, border_opt, fg, role) = match style {
        PillStyle::Primary => {
            if !enabled {
                (tok.card2, Some(tok.border), pal.text_disabled, FontRole::UiBold)
            } else {
                let bg = if pressed {
                    pal.accent_pressed
                } else if hovered {
                    pal.accent_hover
                } else {
                    tok.accent
                };
                (bg, None, tok.accent_ink, FontRole::UiBold)
            }
        }
        PillStyle::Danger => {
            if !enabled {
                (tok.card, Some(tok.border), pal.text_disabled, FontRole::UiRegular)
            } else if pressed {
                (
                    mix_rgb(pal.danger_bg, tok.danger, 0.28),
                    Some(tok.danger),
                    tok.danger,
                    FontRole::UiBold,
                )
            } else if hovered {
                (pal.danger_bg, Some(pal.danger_border), pal.danger_text, FontRole::UiRegular)
            } else {
                (tok.card2, Some(tok.border), tok.danger, FontRole::UiRegular)
            }
        }
        PillStyle::Secondary => {
            if !enabled {
                (tok.card, Some(tok.border), pal.text_disabled, FontRole::UiRegular)
            } else if pressed {
                (pal.button_pressed, Some(tok.accent), tok.text, FontRole::UiRegular)
            } else if hovered {
                (tok.hover, Some(tok.border_strong), tok.text, FontRole::UiRegular)
            } else {
                (tok.card2, Some(tok.border), tok.text, FontRole::UiRegular)
            }
        }
    };

    fill_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, r, bg);
    if let Some(bcol) = border_opt {
        stroke_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, r, bw, bcol);
    }

    let metrics = text_engine.layout_line(label, 12.0, scale, role);
    let icon_sz = px(15.0, scale);
    let gap = if icon.is_some() { px(6.0, scale) } else { 0 };
    let content_w = metrics.width_phys + if icon.is_some() { icon_sz + gap } else { 0 };
    let start_x = rect.x + ((rect.w - content_w) / 2).max(px(10.0, scale));
    let baseline = rect.y + (rect.h + metrics.ascent_phys - metrics.descent_phys) / 2;

    if let Some(ik) = icon {
        let iy = rect.y + (rect.h - icon_sz) / 2;
        icons::draw_icon(surf, icon_loader, ik, start_x, iy, icon_sz, fg);
    }
    let tx = start_x + if icon.is_some() { icon_sz + gap } else { 0 };
    surf.draw_text(
        text_engine,
        tx,
        baseline,
        rect.x + rect.w - px(8.0, scale),
        label,
        12.0,
        scale,
        role,
        fg,
    );
}

fn measure_button_width(
    text_engine: &mut TextEngine,
    scale: f32,
    label: &str,
    has_icon: bool,
    min_logical_w: f32,
    bold: bool,
) -> i32 {
    let role = if bold {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let tw = text_engine
        .layout_line(label, 12.0, scale, role)
        .width_phys;
    let icon_w = if has_icon {
        px(15.0, scale) + px(6.0, scale)
    } else {
        0
    };
    (tw + icon_w + px(32.0, scale)).max(px(min_logical_w, scale))
}

/// Compact Code C full-pill (`999 lpx`) status / count / app badge with optional leading dot.
#[allow(clippy::too_many_arguments)]
fn draw_badge_pill(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    scale: f32,
    x: i32,
    y: i32,
    h: i32,
    max_w: i32,
    text: &str,
    bg: Rgb,
    border: Rgb,
    fg: Rgb,
    dot: Option<Rgb>,
) -> i32 {
    let pad_x = px(9.0, scale);
    let dot_sz = px(6.0, scale).max(4);
    let dot_gap = if dot.is_some() { px(6.0, scale) } else { 0 };
    let m = text_engine.layout_line(text, 11.0, scale, FontRole::UiBold);
    let want_w = pad_x * 2 + m.width_phys + if dot.is_some() { dot_sz + dot_gap } else { 0 };
    let w = want_w.min(max_w).max(h);
    let r = ModernTokens::radius_px(999, w, h, scale);
    fill_rounded_rect(surf, x, y, w, h, r, bg);
    stroke_rounded_rect(surf, x, y, w, h, r, px1(scale), border);

    let mut cx = x + pad_x;
    if let Some(dc) = dot {
        let dy = y + (h - dot_sz) / 2;
        fill_rounded_rect(surf, cx, dy, dot_sz, dot_sz, dot_sz / 2, dc);
        cx += dot_sz + dot_gap;
    }
    let baseline = y + (h + m.ascent_phys - m.descent_phys) / 2;
    draw_text_fit(
        surf,
        text_engine,
        cx,
        baseline,
        x + w - px(6.0, scale),
        text,
        11.0,
        scale,
        FontRole::UiBold,
        fg,
    );
    w
}

/// Full-pill (`999 lpx`) battery status badge with mini battery glyph and percentage.
#[allow(clippy::too_many_arguments)]
fn draw_battery_pill(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    x: i32,
    y: i32,
    h: i32,
    max_w: i32,
    bat: &BatteryState,
) -> i32 {
    let pct = bat.charge.clamp(0, 100);
    let label = if bat.charging {
        format!("{pct}% · {}", i18n::tr("Charging"))
    } else {
        format!("{pct}%")
    };
    let (bg, border, fg) = if bat.charging || pct > 30 {
        (pal.success_bg, pal.success_border, pal.success_text)
    } else if pct >= 15 {
        (pal.warning_bg, pal.warning_border, pal.warning_text)
    } else {
        (pal.danger_bg, pal.danger_border, pal.danger_text)
    };

    let pad_x = px(9.0, scale);
    let batt_w = px(15.0, scale);
    let batt_h = px(9.0, scale).max(6);
    let nub_w = px(2.0, scale).max(2);
    let gap = px(6.0, scale);
    let m = text_engine.layout_line(&label, 11.0, scale, FontRole::UiBold);
    let want_w = pad_x * 2 + batt_w + nub_w + gap + m.width_phys;
    let w = want_w.min(max_w).max(h);
    let r = ModernTokens::radius_px(999, w, h, scale);
    fill_rounded_rect(surf, x, y, w, h, r, bg);
    stroke_rounded_rect(surf, x, y, w, h, r, px1(scale), border);

    // Mini battery outline + fill + positive terminal nub
    let bx = x + pad_x;
    let by = y + (h - batt_h) / 2;
    let br = px(2.0, scale).max(1);
    let bw = px1(scale);
    stroke_rounded_rect(surf, bx, by, batt_w, batt_h, br, bw, fg);
    let nub_h = (batt_h / 2).max(2);
    surf.fill_rect(bx + batt_w, by + (batt_h - nub_h) / 2, nub_w, nub_h, fg);
    let inner_pad = bw + px(1.0, scale).max(1);
    let inner_max = (batt_w - inner_pad * 2).max(1);
    let fill_w = ((inner_max as f32) * (pct as f32 / 100.0)).round() as i32;
    if fill_w > 0 {
        let fh = (batt_h - inner_pad * 2).max(1);
        surf.fill_rect(bx + inner_pad, by + inner_pad, fill_w.min(inner_max), fh, fg);
    }

    let tx = bx + batt_w + nub_w + gap;
    let baseline = y + (h + m.ascent_phys - m.descent_phys) / 2;
    surf.draw_text(
        text_engine,
        tx,
        baseline,
        x + w - px(6.0, scale),
        &label,
        11.0,
        scale,
        FontRole::UiBold,
        fg,
    );
    w
}

/// Full-pill (`999 lpx`) sidebar tab or action pill ("Look for phones", "How to connect", "Settings").
#[allow(clippy::too_many_arguments)]
fn draw_sidebar_nav_pill(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    icon_loader: &mut IconLoader,
    pal: &Palette,
    scale: f32,
    rect: Rect,
    label: &str,
    icon: Option<IconKind>,
    active: bool,
    is_action: bool,
    enabled: bool,
    hovered: bool,
    pressed: bool,
) {
    let tok = &pal.tok;
    let r = ModernTokens::radius_px(tok.r_pill, rect.w, rect.h, scale);
    let bw = px1(scale);

    if active {
        fill_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, r, tok.accent_soft);
        stroke_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, r, bw, tok.accent);
    } else if is_action {
        let bg = if !enabled {
            tok.card
        } else if pressed {
            pal.button_pressed
        } else if hovered {
            tok.hover
        } else {
            tok.card2
        };
        let bdr = if !enabled {
            tok.border
        } else if hovered || pressed {
            tok.border_strong
        } else {
            tok.border
        };
        fill_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, r, bg);
        stroke_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, r, bw, bdr);
    } else if hovered && enabled {
        fill_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, r, tok.hover);
        stroke_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, r, bw, tok.border);
    }

    let pad_l = px(12.0, scale);
    let icon_sz = px(15.0, scale);
    let mut cx = rect.x + pad_l;
    let icon_col = if !enabled {
        pal.text_disabled
    } else if active || is_action {
        tok.accent
    } else {
        tok.muted
    };
    let fg = if !enabled {
        pal.text_disabled
    } else {
        tok.text
    };
    let role = if active {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };

    if let Some(ik) = icon {
        let iy = rect.y + (rect.h - icon_sz) / 2;
        icons::draw_icon(surf, icon_loader, ik, cx, iy, icon_sz, icon_col);
        cx += icon_sz + px(8.0, scale);
    } else {
        // Subtle alignment dot for text-only nav pill ("How to connect")
        let dot_sz = px(6.0, scale).max(4);
        let dx = cx + (icon_sz - dot_sz) / 2;
        let dy = rect.y + (rect.h - dot_sz) / 2;
        fill_rounded_rect(surf, dx, dy, dot_sz, dot_sz, dot_sz / 2, icon_col);
        cx += icon_sz + px(8.0, scale);
    }

    let m = text_engine.layout_line(label, 12.0, scale, role);
    let baseline = rect.y + (rect.h + m.ascent_phys - m.descent_phys) / 2;
    draw_text_fit(
        surf,
        text_engine,
        cx,
        baseline,
        rect.x + rect.w - px(10.0, scale),
        label,
        12.0,
        scale,
        role,
        fg,
    );
}

/// Code C `10 lpx` rounded single-line input field.
#[allow(clippy::too_many_arguments)]
fn draw_line_edit(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    rect: Rect,
    field: &TextFieldState,
    placeholder: &str,
    enabled: bool,
    focused: bool,
    hovered: bool,
    caret_visible: bool,
) {
    let tok = &pal.tok;
    let r = ModernTokens::radius_px(tok.r_input, rect.w, rect.h, scale);
    let border = if !enabled {
        tok.border
    } else if focused {
        tok.accent
    } else if hovered {
        tok.border_strong
    } else {
        tok.border
    };
    let bw = if focused && enabled {
        px(2.0, scale).max(2)
    } else {
        px1(scale)
    };
    let bg = if enabled {
        pal.field_bg
    } else {
        pal.field_disabled_bg
    };
    fill_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, r, bg);
    stroke_rounded_rect(surf, rect.x, rect.y, rect.w, rect.h, r, bw, border);

    let pad_x = px(10.0, scale);
    let inner_x = rect.x + pad_x;
    let inner_max = rect.x + rect.w - pad_x;
    let sample = text_engine.layout_line("Ag", 12.0, scale, FontRole::UiRegular);
    let baseline = rect.y + (rect.h + sample.ascent_phys - sample.descent_phys) / 2;

    if field.text.is_empty() {
        if !placeholder.is_empty() {
            surf.draw_text(
                text_engine,
                inner_x,
                baseline,
                inner_max,
                placeholder,
                12.0,
                scale,
                FontRole::UiRegular,
                tok.muted,
            );
        }
        if focused && enabled && caret_visible {
            let cy0 = rect.y + px(6.0, scale);
            let ch = rect.h - px(12.0, scale);
            surf.fill_rect(inner_x, cy0, px(1.5, scale).max(1), ch, tok.accent);
        }
        return;
    }

    let tw = text_engine
        .layout_line(&field.text, 12.0, scale, FontRole::UiRegular)
        .width_phys;
    if field.selected_all && focused {
        let sel_w = tw.min(inner_max - inner_x);
        fill_rounded_rect(
            surf,
            inner_x - px(2.0, scale),
            rect.y + px(4.0, scale),
            sel_w + px(4.0, scale),
            rect.h - px(8.0, scale),
            px(4.0, scale),
            tok.accent,
        );
    }
    let fg = if !enabled {
        pal.text_disabled
    } else if field.selected_all && focused {
        tok.accent_ink
    } else {
        tok.text
    };
    surf.draw_text(
        text_engine,
        inner_x,
        baseline,
        inner_max,
        &field.text,
        12.0,
        scale,
        FontRole::UiRegular,
        fg,
    );
    if focused && enabled && caret_visible && !field.selected_all {
        let prefix = &field.text[..field.cursor.min(field.text.len())];
        let pw = text_engine
            .layout_line(prefix, 12.0, scale, FontRole::UiRegular)
            .width_phys;
        let cx = (inner_x + pw).min(inner_max);
        let cy0 = rect.y + px(6.0, scale);
        let ch = rect.h - px(12.0, scale);
        surf.fill_rect(cx, cy0, px(1.5, scale).max(1), ch, tok.accent);
    }
}

fn toggle_row_metrics(
    text_engine: &mut TextEngine,
    scale: f32,
    w: i32,
    label: &str,
) -> (Vec<String>, i32, i32) {
    let sw = px(36.0, scale);
    let tx = px(6.0, scale);
    let max_w = (w - tx - sw - px(16.0, scale)).max(px(80.0, scale));
    let lines = wrap_lines(text_engine, label, 12.0, scale, FontRole::UiRegular, max_w);
    let sm = text_engine.layout_line("Ag", 12.0, scale, FontRole::UiRegular);
    let lh = sm.line_height_phys.max(px(16.0, scale));
    let row_h = (lines.len() as i32 * lh + px(8.0, scale)).max(px(26.0, scale));
    (lines, row_h, lh)
}

/// Code C settings preference row with `draw_toggle_switch` pill toggle on the right.
#[allow(clippy::too_many_arguments)]
fn draw_toggle_row(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    pal: &Palette,
    scale: f32,
    x: i32,
    y: i32,
    w: i32,
    row_h: i32,
    lines: &[String],
    lh: i32,
    checked: bool,
    enabled: bool,
    hovered: bool,
) -> Rect {
    let tok = &pal.tok;
    let rect = Rect { x, y, w, h: row_h };
    if hovered && enabled {
        let r = ModernTokens::radius_px(tok.r_tile, w, row_h, scale);
        fill_rounded_rect(surf, x, y, w, row_h, r, tok.hover);
    }

    let sw = px(36.0, scale);
    let sh = px(18.0, scale);
    let sx = x + w - sw - px(6.0, scale);
    let sy = y + (row_h - sh) / 2;

    if enabled {
        draw_toggle_switch(surf, sx, sy, sw, sh, checked, tok);
    } else {
        // Muted read-only toggle appearance
        let r = sh / 2;
        let track = if checked {
            mix_rgb(tok.card2, tok.accent, 0.35)
        } else {
            tok.border
        };
        fill_rounded_rect(surf, sx, sy, sw, sh, r, track);
        let pad = (sh / 8).max(2);
        let knob = (sh - pad * 2).max(4);
        let kx = if checked { sx + sw - pad - knob } else { sx + pad };
        fill_rounded_rect(surf, kx, sy + pad, knob, knob, knob / 2, pal.text_disabled);
    }

    let tx = x + px(6.0, scale);
    let max_tx = sx - px(10.0, scale);
    let fg = if enabled { tok.text } else { pal.text_disabled };
    let sm = text_engine.layout_line("Ag", 12.0, scale, FontRole::UiRegular);
    let total_h = (lines.len() as i32 * lh).max(lh);
    let mut ty = y + (row_h - total_h) / 2;
    for ln in lines {
        if !ln.is_empty() {
            surf.draw_text(
                text_engine,
                tx,
                ty + sm.ascent_phys,
                max_tx,
                ln,
                12.0,
                scale,
                FontRole::UiRegular,
                fg,
            );
        }
        ty += lh;
    }
    rect
}

/// Render the full Main Phone Link Window into `surf` and return the interactive `HitMap`.
pub fn render_main(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    icon_loader: &mut IconLoader,
    pal: &Palette,
    scale: f32,
    st: &MainUiState<'_>,
) -> HitMap {
    let tok = &pal.tok;
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let mut hits = HitMap::default();
    let ro = st.read_only_reason.is_some();

    // Base C6 canvas fill
    surf.clear(tok.canvas);

    // ------------------------------------------------------------------
    // Left sidebar (#0c0e13 dark / #eff1f6 light)
    // ------------------------------------------------------------------
    let side_w = px(270.0, scale)
        .min((w as f32 * 0.34).round() as i32)
        .max(px(200.0, scale))
        .min(w / 2);
    surf.fill_rect(0, 0, side_w, h, tok.sidebar);
    surf.fill_rect(side_w - px1(scale), 0, px1(scale), h, tok.border);

    let pad_l = px(12.0, scale);
    let pad_r = px(12.0, scale);
    let pad_t = px(18.0, scale);
    let pad_b = px(12.0, scale);
    let inner_side_w = (side_w - pad_l - pad_r).max(40);

    let devs = st.status.sorted_devices();
    let online_count = devs.iter().filter(|d| d.paired && d.reachable).count();

    // "Devices" heading + right-aligned online status pill
    let dev_heading = i18n::tr("Devices");
    let h2_m = text_engine.layout_line(dev_heading, 15.0, scale, FontRole::UiBold);
    let count_badge_h = px(20.0, scale);
    let count_badge_y = pad_t + (h2_m.line_height_phys - count_badge_h) / 2;
    let (badge_txt, badge_bg, badge_bdr, badge_fg, badge_dot) = if online_count > 0 {
        let online_lbl = if i18n::current_locale() == "en" {
            "online".to_string()
        } else {
            i18n::tr("Online").to_lowercase()
        };
        (
            format!("{online_count} {online_lbl}"),
            pal.success_bg,
            pal.success_border,
            pal.success_text,
            Some(tok.success),
        )
    } else {
        (
            format!("{}", devs.len()),
            tok.card2,
            tok.border,
            tok.muted,
            None,
        )
    };
    let bm = text_engine.layout_line(&badge_txt, 11.0, scale, FontRole::UiBold);
    let est_bw = bm.width_phys
        + px(18.0, scale)
        + if badge_dot.is_some() {
            px(12.0, scale)
        } else {
            0
        };
    let min_heading_space = (h2_m.width_phys + px(12.0, scale)).min(inner_side_w / 2);
    let count_x = (side_w - pad_r - est_bw).max(pad_l + min_heading_space);
    draw_text_fit(
        surf,
        text_engine,
        pad_l + px(4.0, scale),
        pad_t + h2_m.ascent_phys,
        count_x - px(8.0, scale),
        dev_heading,
        15.0,
        scale,
        FontRole::UiBold,
        tok.text,
    );
    let _ = draw_badge_pill(
        surf,
        text_engine,
        scale,
        count_x,
        count_badge_y,
        count_badge_h,
        (side_w - pad_r - count_x).max(count_badge_h),
        &badge_txt,
        badge_bg,
        badge_bdr,
        badge_fg,
        badge_dot,
    );

    // Bottom sidebar full-pill nav / action tabs (anchored cleanly at bottom)
    let nav_h = px(26.0, scale);
    let nav_gap = px(5.0, scale);
    let links_block_h = nav_h * 3 + nav_gap * 2;
    let list_top = pad_t + h2_m.line_height_phys + px(12.0, scale);
    let links_top = (h - pad_b - links_block_h).max(list_top + px(40.0, scale));

    // Hairline separator above bottom nav pills
    let sep_y = links_top - px(10.0, scale);
    if sep_y > list_top {
        surf.fill_rect(pad_l, sep_y, inner_side_w, px1(scale), tok.border);
    }

    let list_bottom = (sep_y - px(8.0, scale)).max(list_top);
    hits.device_list_rect = Some(Rect {
        x: pad_l,
        y: list_top,
        w: inner_side_w,
        h: (list_bottom - list_top).max(0),
    });

    if devs.is_empty() {
        let empty_title = i18n::tr("No phones yet");
        let empty_hint = i18n::tr("Click Look for phones below to scan your network.");
        let m1 = text_engine.layout_line(empty_title, 12.5, scale, FontRole::UiBold);
        let hm = text_engine.layout_line("Ag", 11.0, scale, FontRole::UiRegular);
        let hlh = hm.line_height_phys.max(px(15.0, scale));
        let hlines = wrap_lines(
            text_engine,
            empty_hint,
            11.0,
            scale,
            FontRole::UiRegular,
            (inner_side_w - px(24.0, scale)).max(40),
        );
        let empty_h =
            (px(16.0, scale) + m1.line_height_phys + hlines.len() as i32 * hlh + px(14.0, scale))
                .max(px(72.0, scale));
        if list_top + empty_h <= list_bottom {
            draw_card(surf, pad_l, list_top, inner_side_w, empty_h, scale, tok);
            draw_text_fit(
                surf,
                text_engine,
                pad_l + px(12.0, scale),
                list_top + px(14.0, scale) + m1.ascent_phys,
                pad_l + inner_side_w - px(12.0, scale),
                empty_title,
                12.5,
                scale,
                FontRole::UiBold,
                tok.text,
            );
            let mut hy = list_top + px(16.0, scale) + m1.line_height_phys;
            for ln in &hlines {
                surf.draw_text(
                    text_engine,
                    pad_l + px(12.0, scale),
                    hy + hm.ascent_phys,
                    pad_l + inner_side_w - px(12.0, scale),
                    ln,
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    tok.muted,
                );
                hy += hlh;
            }
        }
    } else {
        let row_h = px(56.0, scale);
        let row_gap = px(6.0, scale);
        let tile_sz = px(36.0, scale);
        let icon_sz = px(20.0, scale);
        let line1_m = text_engine.layout_line("Ag", 12.5, scale, FontRole::UiBold);
        let line2_m = text_engine.layout_line("Ag", 11.0, scale, FontRole::UiRegular);
        let line1_h = line1_m.line_height_phys.max(px(16.0, scale));
        let line2_h = line2_m.line_height_phys.max(px(14.0, scale));
        let lines_gap = px(2.0, scale);

        let list_h = (list_bottom - list_top).max(1);
        let total_dev_h = (devs.len() as i32) * (row_h + row_gap) - row_gap;
        let sb_w = px(6.0, scale).max(4);
        hits.device_sb = VScrollbar::compute(
            pad_l + inner_side_w - sb_w,
            list_top,
            sb_w,
            list_h,
            list_h,
            total_dev_h,
            st.device_scroll,
            px(24.0, scale),
            (14.0 * scale).round() as i32,
        );
        let dev_scroll = st
            .device_scroll
            .clamp(0, hits.device_sb.map(|s| s.max_scroll).unwrap_or(0));
        let row_w = if hits.device_sb.is_some() {
            (inner_side_w - sb_w - px(4.0, scale)).max(px(60.0, scale))
        } else {
            inner_side_w
        };

        let mut ry = list_top - dev_scroll;
        for dev in &devs {
            if ry + row_h > list_top && ry < list_bottom {
                let row_rect = Rect {
                    x: pad_l,
                    y: ry,
                    w: row_w,
                    h: row_h,
                };
                let wid = WidgetId::DeviceRow(dev.id.clone());
                let is_sel =
                    st.page == Page::Device && st.selected_device == Some(dev.id.as_str());
                let is_hov = st.hover == Some(&wid);
                let r_card = ModernTokens::radius_px(tok.r_card, row_rect.w, row_rect.h, scale);

                if is_sel {
                    fill_rounded_rect(
                        surf,
                        row_rect.x,
                        row_rect.y,
                        row_rect.w,
                        row_rect.h,
                        r_card,
                        tok.accent_soft,
                    );
                    stroke_rounded_rect(
                        surf,
                        row_rect.x,
                        row_rect.y,
                        row_rect.w,
                        row_rect.h,
                        r_card,
                        px1(scale),
                        tok.accent,
                    );
                    // Code C left vertical accent bar (4 lpx)
                    let bar_w = px(tok.accent_bar_w as f32, scale).max(3);
                    let bar_inset = px(10.0, scale);
                    let bar_h = (row_rect.h - bar_inset * 2).max(px(12.0, scale));
                    fill_rounded_rect(
                        surf,
                        row_rect.x + px(4.0, scale),
                        row_rect.y + bar_inset,
                        bar_w,
                        bar_h,
                        bar_w / 2,
                        tok.accent,
                    );
                } else if is_hov {
                    fill_rounded_rect(
                        surf,
                        row_rect.x,
                        row_rect.y,
                        row_rect.w,
                        row_rect.h,
                        r_card,
                        tok.hover,
                    );
                    stroke_rounded_rect(
                        surf,
                        row_rect.x,
                        row_rect.y,
                        row_rect.w,
                        row_rect.h,
                        r_card,
                        px1(scale),
                        tok.border_strong,
                    );
                } else {
                    draw_card(
                        surf,
                        row_rect.x,
                        row_rect.y,
                        row_rect.w,
                        row_rect.h,
                        scale,
                        tok,
                    );
                }

                // Rounded device icon tile + live status dot
                let tile_x = row_rect.x + px(13.0, scale);
                let tile_y = row_rect.y + (row_h - tile_sz) / 2;
                let tile_r = ModernTokens::radius_px(tok.r_tile, tile_sz, tile_sz, scale);
                let tile_bg = if is_sel {
                    mix_rgb(tok.accent_soft, tok.accent, 0.22)
                } else {
                    tok.card2
                };
                fill_rounded_rect(surf, tile_x, tile_y, tile_sz, tile_sz, tile_r, tile_bg);
                stroke_rounded_rect(
                    surf,
                    tile_x,
                    tile_y,
                    tile_sz,
                    tile_sz,
                    tile_r,
                    px1(scale),
                    if is_sel { tok.accent } else { tok.border },
                );

                let ik = if dev.device_type == "tablet" {
                    IconKind::Tablet
                } else {
                    IconKind::Phone
                };
                let ix = tile_x + (tile_sz - icon_sz) / 2;
                let iy = tile_y + (tile_sz - icon_sz) / 2;
                let icon_col = if is_sel || (dev.paired && dev.reachable) {
                    tok.accent
                } else {
                    tok.muted
                };
                icons::draw_icon(surf, icon_loader, ik, ix, iy, icon_sz, icon_col);

                // Status dot at bottom-right of device tile
                let dot_col = if dev.paired && dev.reachable {
                    tok.success
                } else if matches!(dev.state.as_str(), "requested" | "requested-by-peer") {
                    tok.warning
                } else {
                    tok.muted
                };
                let dot_outer = px(10.0, scale).max(6);
                let dot_inner = px(6.0, scale).max(4);
                let ring_bg = if is_sel {
                    tok.accent_soft
                } else if is_hov {
                    tok.hover
                } else {
                    tok.card
                };
                let dox = tile_x + tile_sz - dot_outer + px(2.0, scale);
                let doy = tile_y + tile_sz - dot_outer + px(2.0, scale);
                fill_rounded_rect(surf, dox, doy, dot_outer, dot_outer, dot_outer / 2, ring_bg);
                let d_off = (dot_outer - dot_inner) / 2;
                fill_rounded_rect(
                    surf,
                    dox + d_off,
                    doy + d_off,
                    dot_inner,
                    dot_inner,
                    dot_inner / 2,
                    dot_col,
                );

                // Two-line device name + semantic status text
                let tx = tile_x + tile_sz + px(10.0, scale);
                let tx_max = row_rect.x + row_rect.w - px(10.0, scale);
                let text_top = row_rect.y + (row_h - (line1_h + lines_gap + line2_h)) / 2;
                draw_text_fit(
                    surf,
                    text_engine,
                    tx,
                    text_top + line1_m.ascent_phys,
                    tx_max,
                    &dev.name,
                    12.5,
                    scale,
                    FontRole::UiBold,
                    tok.text,
                );
                let st_txt = tr_device_state_text(dev);
                let st_col = if dev.paired && dev.reachable {
                    tok.success
                } else if matches!(dev.state.as_str(), "requested" | "requested-by-peer") {
                    tok.warning
                } else {
                    tok.muted
                };
                draw_text_fit(
                    surf,
                    text_engine,
                    tx,
                    text_top + line1_h + lines_gap + line2_m.ascent_phys,
                    tx_max,
                    &st_txt,
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    st_col,
                );

                hits.targets.push(HitTarget {
                    id: wid,
                    rect: row_rect,
                    enabled: true,
                    is_link: true,
                    is_input: false,
                });
            }
            ry += row_h + row_gap;
        }
        if let Some(sb) = hits.device_sb {
            let dragging = st.sb_drag == Some(ScrollTarget::Devices);
            let hovered = st.sb_hover == Some(ScrollTarget::Devices);
            if dragging || hovered {
                let tr_col = mix_rgb(tok.sidebar, tok.border_strong, 0.25);
                fill_rounded_rect(surf, sb.track_x, sb.track_y, sb.track_w, sb.track_h, sb.track_w / 2, tr_col);
            }
            let th_col = if dragging {
                tok.accent
            } else if hovered {
                mix_rgb(tok.border_strong, tok.accent, 0.5)
            } else {
                tok.border_strong
            };
            fill_rounded_rect(surf, sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h, sb.track_w / 2, th_col);
        }
    }

    // Bottom sidebar full-pill nav items
    let r_look = Rect {
        x: pad_l,
        y: links_top,
        w: inner_side_w,
        h: nav_h,
    };
    draw_sidebar_nav_pill(
        surf,
        text_engine,
        icon_loader,
        pal,
        scale,
        r_look,
        i18n::tr("Look for phones"),
        Some(IconKind::Refresh),
        false,
        true,
        !ro,
        st.hover == Some(&WidgetId::LookForPhones),
        st.pressed == Some(&WidgetId::LookForPhones),
    );
    hits.targets.push(HitTarget {
        id: WidgetId::LookForPhones,
        rect: r_look,
        enabled: !ro,
        is_link: true,
        is_input: false,
    });

    let r_how = Rect {
        x: pad_l,
        y: links_top + nav_h + nav_gap,
        w: inner_side_w,
        h: nav_h,
    };
    draw_sidebar_nav_pill(
        surf,
        text_engine,
        icon_loader,
        pal,
        scale,
        r_how,
        i18n::tr("How to connect"),
        None,
        st.page == Page::Help,
        false,
        true,
        st.hover == Some(&WidgetId::HowToConnect),
        st.pressed == Some(&WidgetId::HowToConnect),
    );
    hits.targets.push(HitTarget {
        id: WidgetId::HowToConnect,
        rect: r_how,
        enabled: true,
        is_link: true,
        is_input: false,
    });

    let r_set = Rect {
        x: pad_l,
        y: links_top + (nav_h + nav_gap) * 2,
        w: inner_side_w,
        h: nav_h,
    };
    draw_sidebar_nav_pill(
        surf,
        text_engine,
        icon_loader,
        pal,
        scale,
        r_set,
        i18n::tr("Settings"),
        Some(IconKind::Settings),
        st.page == Page::Settings,
        false,
        true,
        st.hover == Some(&WidgetId::SettingsLink),
        st.pressed == Some(&WidgetId::SettingsLink),
    );
    hits.targets.push(HitTarget {
        id: WidgetId::SettingsLink,
        rect: r_set,
        enabled: true,
        is_link: true,
        is_input: false,
    });

    // ------------------------------------------------------------------
    // Right Content Area
    // ------------------------------------------------------------------
    let rx = side_w + px(24.0, scale);
    let rw = (w - rx - px(24.0, scale)).max(200);
    let mut ry = px(18.0, scale);
    let bottom_limit = h - px(16.0, scale);
    hits.right_pane_rect = Some(Rect {
        x: side_w,
        y: 0,
        w: (w - side_w).max(0),
        h,
    });

    // Optional read-only safety gate banner (rounded C6 warning card)
    if let Some(why) = st.read_only_reason {
        let bpad_x = px(14.0, scale);
        let bpad_y = px(8.0, scale);
        let lines = wrap_lines(
            text_engine,
            why,
            11.5,
            scale,
            FontRole::UiRegular,
            rw - bpad_x * 2,
        );
        let sm = text_engine.layout_line("Ag", 11.5, scale, FontRole::UiRegular);
        let lh = sm.line_height_phys.max(px(15.0, scale));
        let bh = lines.len() as i32 * lh + bpad_y * 2;
        let br = ModernTokens::radius_px(tok.r_input, rw, bh, scale);
        fill_rounded_rect(surf, rx, ry, rw, bh, br, pal.warning_bg);
        stroke_rounded_rect(surf, rx, ry, rw, bh, br, px1(scale), pal.warning_border);
        let mut ty = ry + bpad_y;
        for ln in &lines {
            surf.draw_text(
                text_engine,
                rx + bpad_x,
                ty + sm.ascent_phys,
                rx + rw - bpad_x,
                ln,
                11.5,
                scale,
                FontRole::UiRegular,
                pal.warning_text,
            );
            ty += lh;
        }
        ry += bh + px(12.0, scale);
    }

    match st.page {
        Page::Help => render_help_page(
            surf,
            text_engine,
            icon_loader,
            pal,
            scale,
            rx,
            ry,
            rw,
            st,
            &mut hits,
        ),
        Page::Device => {
            if let Some(dev) = st
                .selected_device
                .and_then(|id| st.status.device(id))
            {
                render_device_page(
                    surf,
                    text_engine,
                    icon_loader,
                    pal,
                    scale,
                    rx,
                    ry,
                    rw,
                    bottom_limit,
                    dev,
                    st,
                    &mut hits,
                );
            } else {
                render_help_page(
                    surf,
                    text_engine,
                    icon_loader,
                    pal,
                    scale,
                    rx,
                    ry,
                    rw,
                    st,
                    &mut hits,
                );
            }
        }
        Page::Settings => render_settings_page(
            surf,
            text_engine,
            icon_loader,
            pal,
            scale,
            rx,
            ry,
            rw,
            bottom_limit,
            st,
            &mut hits,
        ),
        Page::Offline => render_offline_page(
            surf,
            text_engine,
            icon_loader,
            pal,
            scale,
            rx,
            ry,
            rw,
            st,
            &mut hits,
        ),
    }

    // Optional transient error toast pill at bottom-right
    if let Some(err) = st.error_text {
        if !err.is_empty() {
            let err_disp = i18n::tr_dyn(err);
            let em = text_engine.layout_line(&err_disp, 11.5, scale, FontRole::UiBold);
            let pad_x = px(14.0, scale);
            let eh = px(28.0, scale);
            let ew = (em.width_phys + pad_x * 2).min(rw);
            let ex = rx + rw - ew;
            let ey = bottom_limit - eh;
            let er = ModernTokens::radius_px(tok.r_pill, ew, eh, scale);
            fill_rounded_rect(surf, ex, ey, ew, eh, er, pal.danger_bg);
            stroke_rounded_rect(surf, ex, ey, ew, eh, er, px1(scale), pal.danger_border);
            draw_text_fit(
                surf,
                text_engine,
                ex + pad_x,
                ey + (eh + em.ascent_phys - em.descent_phys) / 2,
                ex + ew - pad_x,
                &err_disp,
                11.5,
                scale,
                FontRole::UiBold,
                pal.danger_text,
            );
        }
    }

    // Visual XDND drag-and-drop overlay when hovering files over window
    if st.xdnd_hover {
        let b = px(3.0, scale).max(2);
        let ox = side_w + px(8.0, scale);
        let oy = px(8.0, scale);
        let ow = (w - side_w - px(16.0, scale)).max(20);
        let oh = (h - px(16.0, scale)).max(20);
        let r_drop = ModernTokens::radius_px(tok.r_card, ow, oh, scale);
        stroke_rounded_rect(surf, ox, oy, ow, oh, r_drop, b, tok.accent);
        let msg = if let Some(dev) = st.selected_device.and_then(|id| st.status.device(id)) {
            if i18n::current_locale() == "en" {
                format!("Drop files to send to {}", dev.name)
            } else {
                format!("{} ({})", i18n::tr("Drop files to send to connected phone"), dev.name)
            }
        } else {
            i18n::tr("Drop files to send to connected phone").to_string()
        };
        let mm = text_engine.layout_line(&msg, 12.5, scale, FontRole::UiBold);
        let max_bw = (w - side_w - px(24.0, scale)).max(px(120.0, scale));
        let bw = (mm.width_phys + px(32.0, scale)).min(max_bw);
        let bh = px(38.0, scale);
        let bx = side_w + (w - side_w - bw) / 2;
        let by = h - bh - px(24.0, scale);
        let r_toast = ModernTokens::radius_px(tok.r_pill, bw, bh, scale);
        fill_rounded_rect(surf, bx, by, bw, bh, r_toast, tok.accent);
        draw_text_fit(
            surf,
            text_engine,
            bx + px(16.0, scale),
            by + (bh + mm.ascent_phys - mm.descent_phys) / 2,
            bx + bw - px(12.0, scale),
            &msg,
            12.5,
            scale,
            FontRole::UiBold,
            tok.accent_ink,
        );
    }

    hits
}

#[allow(clippy::too_many_arguments)]
fn render_help_page(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    icon_loader: &mut IconLoader,
    pal: &Palette,
    scale: f32,
    rx: i32,
    mut ry: i32,
    rw: i32,
    st: &MainUiState<'_>,
    hits: &mut HitMap,
) {
    let tok = &pal.tok;
    let ro = st.read_only_reason.is_some();
    let help_title = i18n::tr("Connect your phone");
    let h1_m = text_engine.layout_line(help_title, 20.0, scale, FontRole::UiBold);
    draw_text_fit(
        surf,
        text_engine,
        rx,
        ry + h1_m.ascent_phys,
        rx + rw,
        help_title,
        20.0,
        scale,
        FontRole::UiBold,
        tok.text,
    );
    ry += h1_m.line_height_phys + px(12.0, scale);

    let card_pad_x = px(16.0, scale);
    let card_pad_y = px(12.0, scale);
    let inner_w = (rw - card_pad_x * 2).max(120);

    // ------------------------------------------------------------------
    // Card 1: Numbered setup steps
    // ------------------------------------------------------------------
    let stores = PHONE_APP_STORES.join(", ");
    let pc_name = if st.status.pc_name.is_empty() {
        COMMAND
    } else {
        st.status.pc_name.as_str()
    };
    let step1 = if i18n::current_locale() == "en" {
        format!("On the phone, install the free app {PHONE_APP_NAME} ({stores}).")
    } else {
        format!("{}: {PHONE_APP_NAME} ({stores})", i18n::tr("Phone"))
    };
    let step3 = if i18n::current_locale() == "en" {
        format!("Open the app: this PC shows up as “{pc_name}”. Pick it there and tap Pair, or pick the phone in the list here.")
    } else {
        format!("{}: “{pc_name}” — {}", i18n::tr("This PC"), i18n::tr("Pair"))
    };
    let steps = [
        step1,
        i18n::tr("Connect the phone to the same network as this PC.").to_string(),
        step3,
        i18n::tr("Check that both screens show the same key, then accept on the other side.")
            .to_string(),
    ];
    let badge_sz = px(22.0, scale);
    let step_text_x_off = badge_sz + px(10.0, scale);
    let step_text_w = (inner_w - step_text_x_off).max(80);
    let body_m = text_engine.layout_line("Ag", 12.0, scale, FontRole::UiRegular);
    let body_lh = body_m.line_height_phys.max(px(16.0, scale));
    let mut step_blocks: Vec<Vec<String>> = Vec::with_capacity(steps.len());
    let mut steps_total_h = 0i32;
    for step in &steps {
        let lines = wrap_lines(text_engine, step, 12.0, scale, FontRole::UiRegular, step_text_w);
        let bh = (lines.len() as i32 * body_lh).max(badge_sz);
        steps_total_h += bh + px(8.0, scale);
        step_blocks.push(lines);
    }
    let note_txt = i18n::tr("Some phones let the app send files, links and text to this PC only while it is open, and their system lets no app share the phone's notifications or messages.");
    let note_lines = wrap_lines(text_engine, note_txt, 11.5, scale, FontRole::UiRegular, inner_w);
    let note_m = text_engine.layout_line("Ag", 11.5, scale, FontRole::UiRegular);
    let note_lh = note_m.line_height_phys.max(px(15.0, scale));
    let note_h = note_lines.len() as i32 * note_lh;

    let steps_card_h = card_pad_y * 2 + steps_total_h + px(10.0, scale) + note_h;
    draw_card(surf, rx, ry, rw, steps_card_h, scale, tok);

    let mut cy = ry + card_pad_y;
    for (idx, lines) in step_blocks.iter().enumerate() {
        let bx = rx + card_pad_x;
        let br = badge_sz / 2;
        fill_rounded_rect(surf, bx, cy, badge_sz, badge_sz, br, tok.accent_soft);
        stroke_rounded_rect(surf, bx, cy, badge_sz, badge_sz, br, px1(scale), tok.accent);
        let num_str = format!("{}", idx + 1);
        let nm = text_engine.layout_line(&num_str, 11.5, scale, FontRole::UiBold);
        surf.draw_text(
            text_engine,
            bx + (badge_sz - nm.width_phys) / 2,
            cy + (badge_sz + nm.ascent_phys - nm.descent_phys) / 2,
            bx + badge_sz,
            &num_str,
            11.5,
            scale,
            FontRole::UiBold,
            tok.accent,
        );
        let mut ly = cy + px(2.0, scale);
        for ln in lines {
            surf.draw_text(
                text_engine,
                bx + step_text_x_off,
                ly + body_m.ascent_phys,
                rx + rw - card_pad_x,
                ln,
                12.0,
                scale,
                FontRole::UiRegular,
                tok.text,
            );
            ly += body_lh;
        }
        cy += (lines.len() as i32 * body_lh).max(badge_sz) + px(8.0, scale);
    }

    // Subtle divider before note
    surf.fill_rect(rx + card_pad_x, cy, inner_w, px1(scale), tok.border);
    cy += px(9.0, scale);
    for ln in &note_lines {
        surf.draw_text(
            text_engine,
            rx + card_pad_x,
            cy + note_m.ascent_phys,
            rx + rw - card_pad_x,
            ln,
            11.5,
            scale,
            FontRole::UiRegular,
            tok.muted,
        );
        cy += note_lh;
    }
    ry += steps_card_h + px(12.0, scale);

    // ------------------------------------------------------------------
    // Card 2: Direct IP connection
    // ------------------------------------------------------------------
    let lbl = i18n::tr("Phone's address on this network");
    let lbl_m = text_engine.layout_line(lbl, 12.5, scale, FontRole::UiBold);
    let row_h = px(30.0, scale);
    let gap = px(10.0, scale);
    let conn_lbl = i18n::tr("Connect");
    let btn_w = measure_button_width(text_engine, scale, conn_lbl, false, 92.0, true).min(inner_w / 2);
    let hint_txt = i18n::tr("If the phone and this PC do not see each other, type the address the phone app shows for the phone (or the one the router lists for it).");
    let hint_lines = wrap_lines(text_engine, hint_txt, 11.5, scale, FontRole::UiRegular, inner_w);
    let hint_h = hint_lines.len() as i32 * note_lh;
    let addr_card_h =
        card_pad_y * 2 + lbl_m.line_height_phys + px(8.0, scale) + row_h + px(8.0, scale) + hint_h;
    draw_card(surf, rx, ry, rw, addr_card_h, scale, tok);

    let mut ay = ry + card_pad_y;
    draw_text_fit(
        surf,
        text_engine,
        rx + card_pad_x,
        ay + lbl_m.ascent_phys,
        rx + rw - card_pad_x,
        lbl,
        12.5,
        scale,
        FontRole::UiBold,
        tok.text,
    );
    ay += lbl_m.line_height_phys + px(8.0, scale);

    let input_w = (inner_w - btn_w - gap).max(px(120.0, scale));
    let input_rect = Rect {
        x: rx + card_pad_x,
        y: ay,
        w: input_w,
        h: row_h,
    };
    draw_line_edit(
        surf,
        text_engine,
        pal,
        scale,
        input_rect,
        st.addr_field,
        i18n::tr("the IP address the phone app shows"),
        !ro,
        st.focus == FocusField::AddrInput,
        st.hover == Some(&WidgetId::AddrInput),
        st.caret_visible,
    );
    hits.targets.push(HitTarget {
        id: WidgetId::AddrInput,
        rect: input_rect,
        enabled: !ro,
        is_link: false,
        is_input: true,
    });

    let btn_rect = Rect {
        x: input_rect.x + input_rect.w + gap,
        y: ay,
        w: btn_w,
        h: row_h,
    };
    draw_pill_button(
        surf,
        text_engine,
        icon_loader,
        pal,
        scale,
        btn_rect,
        conn_lbl,
        None,
        !ro,
        st.hover == Some(&WidgetId::AddrConnect),
        st.pressed == Some(&WidgetId::AddrConnect),
        PillStyle::Primary,
    );
    hits.targets.push(HitTarget {
        id: WidgetId::AddrConnect,
        rect: btn_rect,
        enabled: !ro,
        is_link: false,
        is_input: false,
    });
    ay += row_h + px(8.0, scale);

    for ln in &hint_lines {
        surf.draw_text(
            text_engine,
            rx + card_pad_x,
            ay + note_m.ascent_phys,
            rx + rw - card_pad_x,
            ln,
            11.5,
            scale,
            FontRole::UiRegular,
            tok.muted,
        );
        ay += note_lh;
    }
    ry += addr_card_h + px(12.0, scale);

    // ------------------------------------------------------------------
    // Card 3: Firewall helper (responsive stack on narrow panes)
    // ------------------------------------------------------------------
    let fw_label = i18n::tr("Allow through the firewall...");
    let fw_w = measure_button_width(text_engine, scale, fw_label, true, 168.0, false).min(inner_w);
    let q_txt = i18n::tr("Does the phone not find this PC?");
    let qm = text_engine.layout_line(q_txt, 12.0, scale, FontRole::UiRegular);
    let stack_fw = qm.width_phys + fw_w + px(16.0, scale) > inner_w;
    let fw_card_h = if stack_fw {
        card_pad_y * 2 + qm.line_height_phys + px(8.0, scale) + row_h
    } else {
        card_pad_y * 2 + row_h
    };
    draw_card(surf, rx, ry, rw, fw_card_h, scale, tok);

    let fw_rect = if stack_fw {
        surf.draw_text(
            text_engine,
            rx + card_pad_x,
            ry + card_pad_y + qm.ascent_phys,
            rx + rw - card_pad_x,
            q_txt,
            12.0,
            scale,
            FontRole::UiRegular,
            tok.text,
        );
        Rect {
            x: rx + card_pad_x,
            y: ry + card_pad_y + qm.line_height_phys + px(8.0, scale),
            w: fw_w.min(inner_w),
            h: row_h,
        }
    } else {
        let r = Rect {
            x: rx + rw - card_pad_x - fw_w,
            y: ry + card_pad_y,
            w: fw_w,
            h: row_h,
        };
        surf.draw_text(
            text_engine,
            rx + card_pad_x,
            r.y + (row_h + qm.ascent_phys - qm.descent_phys) / 2,
            r.x - px(10.0, scale),
            q_txt,
            12.0,
            scale,
            FontRole::UiRegular,
            tok.text,
        );
        r
    };

    draw_pill_button(
        surf,
        text_engine,
        icon_loader,
        pal,
        scale,
        fw_rect,
        fw_label,
        Some(IconKind::Firewall),
        true,
        st.hover == Some(&WidgetId::FirewallHelp),
        st.pressed == Some(&WidgetId::FirewallHelp),
        PillStyle::Secondary,
    );
    hits.targets.push(HitTarget {
        id: WidgetId::FirewallHelp,
        rect: fw_rect,
        enabled: true,
        is_link: false,
        is_input: false,
    });
}

#[allow(clippy::too_many_arguments)]
fn render_device_page(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    icon_loader: &mut IconLoader,
    pal: &Palette,
    scale: f32,
    rx: i32,
    mut ry: i32,
    rw: i32,
    bottom_limit: i32,
    dev: &DeviceInfo,
    st: &MainUiState<'_>,
    hits: &mut HitMap,
) {
    let tok = &pal.tok;
    let ro = st.read_only_reason.is_some();
    let up = dev.reachable;
    let paired = dev.paired;

    let card_pad_x = px(14.0, scale);
    let card_pad_y = px(12.0, scale);
    let inner_w = (rw - card_pad_x * 2).max(120);
    let tile_sz = px(48.0, scale);
    let badge_h = px(22.0, scale);
    let h1_m = text_engine.layout_line(&dev.name, 20.0, scale, FontRole::UiBold);
    let sm = text_engine.layout_line("Ag", 12.0, scale, FontRole::UiRegular);
    let header_h = tile_sz.max(h1_m.line_height_phys + px(4.0, scale) + badge_h);
    let btn_h = px(32.0, scale);
    let btn_gap = px(8.0, scale);
    let ik = if dev.device_type == "tablet" {
        IconKind::Tablet
    } else {
        IconKind::Phone
    };

    if !paired {
        // ------------------------------------------------------------------
        // Unpaired / Pairing Hero Card
        // ------------------------------------------------------------------
        let hero_h = card_pad_y * 2 + header_h;
        draw_card(surf, rx, ry, rw, hero_h, scale, tok);

        let tile_x = rx + card_pad_x;
        let tile_y = ry + card_pad_y + (header_h - tile_sz) / 2;
        let tile_r = ModernTokens::radius_px(tok.r_tile, tile_sz, tile_sz, scale);
        fill_rounded_rect(surf, tile_x, tile_y, tile_sz, tile_sz, tile_r, tok.card2);
        stroke_rounded_rect(surf, tile_x, tile_y, tile_sz, tile_sz, tile_r, px1(scale), tok.border);
        let icon_sz = px(26.0, scale);
        icons::draw_icon(
            surf,
            icon_loader,
            ik,
            tile_x + (tile_sz - icon_sz) / 2,
            tile_y + (tile_sz - icon_sz) / 2,
            icon_sz,
            if up { tok.accent } else { tok.muted },
        );

        let hx = tile_x + tile_sz + px(14.0, scale);
        let hy = ry + card_pad_y;
        draw_text_fit(
            surf,
            text_engine,
            hx,
            hy + h1_m.ascent_phys,
            rx + rw - card_pad_x,
            &dev.name,
            20.0,
            scale,
            FontRole::UiBold,
            tok.text,
        );
        let (st_lbl, st_bg, st_bdr, st_fg, st_dot) = match dev.state.as_str() {
            "requested" => (
                i18n::tr("Pairing..."),
                pal.warning_bg,
                pal.warning_border,
                pal.warning_text,
                Some(tok.warning),
            ),
            "requested-by-peer" => (
                i18n::tr("Wants to pair"),
                tok.accent_soft,
                tok.accent,
                tok.accent,
                Some(tok.accent),
            ),
            _ => (i18n::tr("Not paired"), tok.card2, tok.border, tok.muted, Some(tok.muted)),
        };
        let _ = draw_badge_pill(
            surf,
            text_engine,
            scale,
            hx,
            hy + h1_m.line_height_phys + px(4.0, scale),
            badge_h,
            (rx + rw - card_pad_x - hx).max(badge_h),
            st_lbl,
            st_bg,
            st_bdr,
            st_fg,
            st_dot,
        );
        ry += hero_h + px(14.0, scale);

        // ------------------------------------------------------------------
        // Pairing Card (verification key + full-pill Pair / Refuse / Cancel)
        // ------------------------------------------------------------------
        let pair_msg = match dev.state.as_str() {
            "requested" => i18n::tr("Check that the phone shows this key, then accept there:")
                .to_string(),
            "requested-by-peer" => {
                if i18n::current_locale() == "en" {
                    format!(
                        "{} wants to pair with this PC. Pair only if the phone shows this key:",
                        dev.name
                    )
                } else {
                    format!(
                        "{}: {} — {}",
                        dev.name,
                        i18n::tr("Wants to pair"),
                        i18n::tr("Check that the phone shows this key, then accept there:")
                    )
                }
            }
            _ if !up => i18n::tr("The phone is not connected.").to_string(),
            _ => i18n::tr("This phone is not paired with this PC. Pairing lets it share notifications, files, links and the clipboard with this PC.").to_string(),
        };
        let show_key = dev.key.as_ref().is_some_and(|k| !k.is_empty())
            && matches!(dev.state.as_str(), "requested" | "requested-by-peer");

        let msg_lines = wrap_lines(
            text_engine,
            &pair_msg,
            12.0,
            scale,
            FontRole::UiRegular,
            inner_w,
        );
        let msg_lh = sm.line_height_phys.max(px(16.0, scale));
        let msg_h = msg_lines.len() as i32 * msg_lh;

        let key_h = if show_key {
            px(54.0, scale) + px(12.0, scale)
        } else {
            0
        };
        let card_h = card_pad_y * 2 + msg_h + px(12.0, scale) + key_h + btn_h;
        draw_card(surf, rx, ry, rw, card_h, scale, tok);

        let mut cy = ry + card_pad_y;
        for ln in &msg_lines {
            surf.draw_text(
                text_engine,
                rx + card_pad_x,
                cy + sm.ascent_phys,
                rx + rw - card_pad_x,
                ln,
                12.0,
                scale,
                FontRole::UiRegular,
                tok.text,
            );
            cy += msg_lh;
        }
        cy += px(12.0, scale);

        if show_key {
            if let Some(ref key) = dev.key {
                let copy_hint = i18n::tr("Click to copy");
                let km = text_engine.layout_line(key, 26.0, scale, FontRole::UiBold);
                let hint_m = text_engine.layout_line(copy_hint, 11.0, scale, FontRole::UiRegular);
                let kw = (km.width_phys + hint_m.width_phys + px(54.0, scale))
                    .max(px(220.0, scale))
                    .min(inner_w);
                let kh = px(54.0, scale);
                let krect = Rect {
                    x: rx + card_pad_x,
                    y: cy,
                    w: kw,
                    h: kh,
                };
                let kr = ModernTokens::radius_px(tok.r_input, krect.w, krect.h, scale);
                let hovered_key = st.hover == Some(&WidgetId::PairKeyBadge);
                fill_rounded_rect(
                    surf,
                    krect.x,
                    krect.y,
                    krect.w,
                    krect.h,
                    kr,
                    if hovered_key {
                        mix_rgb(pal.key_bg, tok.accent, 0.14)
                    } else {
                        pal.key_bg
                    },
                );
                stroke_rounded_rect(
                    surf,
                    krect.x,
                    krect.y,
                    krect.w,
                    krect.h,
                    kr,
                    px(2.0, scale).max(2),
                    pal.key_border,
                );
                surf.draw_text(
                    text_engine,
                    krect.x + px(18.0, scale),
                    krect.y + (krect.h + km.ascent_phys - km.descent_phys) / 2,
                    krect.x + krect.w - hint_m.width_phys - px(20.0, scale),
                    key,
                    26.0,
                    scale,
                    FontRole::UiBold,
                    tok.text,
                );
                surf.draw_text(
                    text_engine,
                    krect.x + krect.w - hint_m.width_phys - px(14.0, scale),
                    krect.y + (krect.h + hint_m.ascent_phys - hint_m.descent_phys) / 2,
                    krect.x + krect.w - px(8.0, scale),
                    copy_hint,
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    tok.muted,
                );
                hits.targets.push(HitTarget {
                    id: WidgetId::PairKeyBadge,
                    rect: krect,
                    enabled: true,
                    is_link: true,
                    is_input: false,
                });
                cy += kh + px(12.0, scale);
            }
        }

        let mut bx = rx + card_pad_x;
        let pair_lbl = i18n::tr("Pair");
        let refuse_lbl = i18n::tr("Refuse");
        let cancel_lbl = i18n::tr("Cancel");
        if matches!(dev.state.as_str(), "unpaired" | "requested-by-peer") {
            let bw = measure_button_width(text_engine, scale, pair_lbl, false, 92.0, true).min(inner_w);
            let brect = Rect { x: bx, y: cy, w: bw, h: btn_h };
            let en = !ro && up;
            draw_pill_button(
                surf,
                text_engine,
                icon_loader,
                pal,
                scale,
                brect,
                pair_lbl,
                None,
                en,
                st.hover == Some(&WidgetId::PairBtn),
                st.pressed == Some(&WidgetId::PairBtn),
                PillStyle::Primary,
            );
            hits.targets.push(HitTarget {
                id: WidgetId::PairBtn,
                rect: brect,
                enabled: en,
                is_link: false,
                is_input: false,
            });
            bx += bw + btn_gap;
        }
        if dev.state == "requested-by-peer" {
            let bw = measure_button_width(text_engine, scale, refuse_lbl, false, 92.0, false).min(inner_w);
            let brect = Rect { x: bx, y: cy, w: bw, h: btn_h };
            let en = !ro && up;
            draw_pill_button(
                surf,
                text_engine,
                icon_loader,
                pal,
                scale,
                brect,
                refuse_lbl,
                None,
                en,
                st.hover == Some(&WidgetId::RefuseBtn),
                st.pressed == Some(&WidgetId::RefuseBtn),
                PillStyle::Danger,
            );
            hits.targets.push(HitTarget {
                id: WidgetId::RefuseBtn,
                rect: brect,
                enabled: en,
                is_link: false,
                is_input: false,
            });
        }
        if dev.state == "requested" {
            let bw = measure_button_width(text_engine, scale, cancel_lbl, false, 92.0, false).min(inner_w);
            let brect = Rect { x: bx, y: cy, w: bw, h: btn_h };
            let en = !ro && up;
            draw_pill_button(
                surf,
                text_engine,
                icon_loader,
                pal,
                scale,
                brect,
                cancel_lbl,
                None,
                en,
                st.hover == Some(&WidgetId::CancelPairBtn),
                st.pressed == Some(&WidgetId::CancelPairBtn),
                PillStyle::Secondary,
            );
            hits.targets.push(HitTarget {
                id: WidgetId::CancelPairBtn,
                rect: brect,
                enabled: en,
                is_link: false,
                is_input: false,
            });
        }
        return;
    }

    // ------------------------------------------------------------------
    // Paired Device Hero Card + Quick-Action Pill Bar
    // (Preserves exact 200% HiDPI XTest hit coordinates for RingBtn!)
    // ------------------------------------------------------------------
    let lbl_send = i18n::tr("Send files...");
    let lbl_clip = i18n::tr("Send clipboard");
    let lbl_ring = i18n::tr("Ring phone");
    let w_send = measure_button_width(text_engine, scale, lbl_send, true, 114.0, false);
    let w_clip = measure_button_width(text_engine, scale, lbl_clip, true, 130.0, false);
    let w_ring = measure_button_width(text_engine, scale, lbl_ring, true, 112.0, false);

    let hy = ry + card_pad_y;
    let div_y = hy + header_h + px(6.0, scale);
    let by0 = div_y + px(8.0, scale);
    let max_x = rx + rw - card_pad_x;

    // Pre-layout the 3 quick-action pills with responsive row wrapping on narrow panes
    let mut bx = rx + card_pad_x;
    let mut by = by0;
    let r_send = Rect { x: bx, y: by, w: w_send.min(inner_w), h: btn_h };
    bx += r_send.w + btn_gap;
    if bx + w_clip > max_x && bx > rx + card_pad_x {
        bx = rx + card_pad_x;
        by += btn_h + btn_gap;
    }
    let r_clip = Rect { x: bx, y: by, w: w_clip.min(inner_w), h: btn_h };
    bx += r_clip.w + btn_gap;
    if bx + w_ring > max_x && bx > rx + card_pad_x {
        bx = rx + card_pad_x;
        by += btn_h + btn_gap;
    }
    let r_ring = Rect { x: bx, y: by, w: w_ring.min(inner_w), h: btn_h };
    let btns_bottom = by + btn_h;

    let away_msg = i18n::tr("The phone is not connected. Open the phone app with the phone on the same network as this PC.");
    let away_lines = if !up {
        wrap_lines(
            text_engine,
            away_msg,
            11.5,
            scale,
            FontRole::UiRegular,
            inner_w - px(20.0, scale),
        )
    } else {
        Vec::new()
    };
    let away_m = text_engine.layout_line("Ag", 11.5, scale, FontRole::UiRegular);
    let away_lh = away_m.line_height_phys.max(px(15.0, scale));
    let away_box_h = if !up {
        away_lines.len() as i32 * away_lh + px(14.0, scale)
    } else {
        0
    };
    let away_extra = if !up { px(10.0, scale) + away_box_h } else { 0 };
    let hero_card_h = (btns_bottom - ry) + away_extra + card_pad_y;

    draw_card(surf, rx, ry, rw, hero_card_h, scale, tok);

    // Hero device icon tile
    let tile_x = rx + card_pad_x;
    let tile_y = hy + (header_h - tile_sz) / 2;
    let tile_r = ModernTokens::radius_px(tok.r_tile, tile_sz, tile_sz, scale);
    let tile_bg = if up {
        mix_rgb(tok.card2, tok.accent, if pal.light { 0.10 } else { 0.16 })
    } else {
        tok.card2
    };
    fill_rounded_rect(surf, tile_x, tile_y, tile_sz, tile_sz, tile_r, tile_bg);
    stroke_rounded_rect(
        surf,
        tile_x,
        tile_y,
        tile_sz,
        tile_sz,
        tile_r,
        px1(scale),
        if up { tok.accent } else { tok.border },
    );
    let icon_sz = px(26.0, scale);
    icons::draw_icon(
        surf,
        icon_loader,
        ik,
        tile_x + (tile_sz - icon_sz) / 2,
        tile_y + (tile_sz - icon_sz) / 2,
        icon_sz,
        if up { tok.accent } else { tok.muted },
    );

    // Hero title + Connected emerald pill + Battery pill (+ optional IP pill)
    let hx = tile_x + tile_sz + px(14.0, scale);
    draw_text_fit(
        surf,
        text_engine,
        hx,
        hy + h1_m.ascent_phys,
        max_x,
        &dev.name,
        20.0,
        scale,
        FontRole::UiBold,
        tok.text,
    );

    let badge_y = hy + h1_m.line_height_phys + px(4.0, scale);
    let mut pill_x = hx;
    let status_w = if up {
        draw_badge_pill(
            surf,
            text_engine,
            scale,
            pill_x,
            badge_y,
            badge_h,
            (max_x - pill_x).max(badge_h),
            i18n::tr("Connected"),
            pal.success_bg,
            pal.success_border,
            pal.success_text,
            Some(tok.success),
        )
    } else {
        draw_badge_pill(
            surf,
            text_engine,
            scale,
            pill_x,
            badge_y,
            badge_h,
            (max_x - pill_x).max(badge_h),
            i18n::tr("Not connected"),
            tok.card2,
            tok.border,
            tok.muted,
            Some(tok.muted),
        )
    };
    pill_x += status_w + px(8.0, scale);

    if up {
        if let Some(ref bat) = dev.battery {
            if bat.charge >= 0 && pill_x + px(60.0, scale) <= max_x {
                let bw = draw_battery_pill(
                    surf,
                    text_engine,
                    pal,
                    scale,
                    pill_x,
                    badge_y,
                    badge_h,
                    max_x - pill_x,
                    bat,
                );
                pill_x += bw + px(8.0, scale);
            }
        }
    }
    if let Some(ref addr) = dev.address {
        if !addr.is_empty() && pill_x + px(90.0, scale) <= max_x {
            let _ = draw_badge_pill(
                surf,
                text_engine,
                scale,
                pill_x,
                badge_y,
                badge_h,
                max_x - pill_x,
                addr,
                tok.card2,
                tok.border,
                tok.muted,
                None,
            );
        }
    }

    // Subtle divider between hero header and quick-action pill bar
    surf.fill_rect(rx + card_pad_x, div_y, inner_w, px1(scale), tok.border);

    // Quick-action full-pill buttons
    let send_en = !ro && up && dev.can_share();
    draw_pill_button(
        surf,
        text_engine,
        icon_loader,
        pal,
        scale,
        r_send,
        lbl_send,
        Some(IconKind::Send),
        send_en,
        st.hover == Some(&WidgetId::SendFilesBtn),
        st.pressed == Some(&WidgetId::SendFilesBtn),
        PillStyle::Secondary,
    );
    hits.targets.push(HitTarget {
        id: WidgetId::SendFilesBtn,
        rect: r_send,
        enabled: send_en,
        is_link: false,
        is_input: false,
    });

    draw_pill_button(
        surf,
        text_engine,
        icon_loader,
        pal,
        scale,
        r_clip,
        lbl_clip,
        Some(IconKind::Clipboard),
        send_en,
        st.hover == Some(&WidgetId::SendClipboardBtn),
        st.pressed == Some(&WidgetId::SendClipboardBtn),
        PillStyle::Secondary,
    );
    hits.targets.push(HitTarget {
        id: WidgetId::SendClipboardBtn,
        rect: r_clip,
        enabled: send_en,
        is_link: false,
        is_input: false,
    });

    let ring_en = !ro && up && dev.can_ring();
    draw_pill_button(
        surf,
        text_engine,
        icon_loader,
        pal,
        scale,
        r_ring,
        lbl_ring,
        Some(IconKind::Ring),
        ring_en,
        st.hover == Some(&WidgetId::RingBtn),
        st.pressed == Some(&WidgetId::RingBtn),
        PillStyle::Secondary,
    );
    hits.targets.push(HitTarget {
        id: WidgetId::RingBtn,
        rect: r_ring,
        enabled: ring_en,
        is_link: false,
        is_input: false,
    });

    if !up {
        let ay0 = btns_bottom + px(10.0, scale);
        let ar = ModernTokens::radius_px(tok.r_input, inner_w, away_box_h, scale);
        fill_rounded_rect(surf, rx + card_pad_x, ay0, inner_w, away_box_h, ar, tok.card2);
        stroke_rounded_rect(
            surf,
            rx + card_pad_x,
            ay0,
            inner_w,
            away_box_h,
            ar,
            px1(scale),
            tok.border,
        );
        let mut ay = ay0 + px(7.0, scale);
        for ln in &away_lines {
            surf.draw_text(
                text_engine,
                rx + card_pad_x + px(10.0, scale),
                ay + away_m.ascent_phys,
                max_x - px(10.0, scale),
                ln,
                11.5,
                scale,
                FontRole::UiRegular,
                tok.muted,
            );
            ay += away_lh;
        }
    }
    ry += hero_card_h + px(14.0, scale);

    let footer_reserve = px(40.0, scale);

    // ------------------------------------------------------------------
    // Transfers Card (shown when transfers exist)
    // ------------------------------------------------------------------
    let dev_transfers: Vec<&TransferInfo> = st
        .status
        .transfers
        .iter()
        .filter(|t| t.device_id.is_empty() || t.device_id == dev.id)
        .take(6)
        .collect();
    if !dev_transfers.is_empty() && ry + px(64.0, scale) < bottom_limit - footer_reserve {
        let tr_heading = i18n::tr("Transfers");
        let th_m = text_engine.layout_line(tr_heading, 14.0, scale, FontRole::UiBold);
        surf.draw_text(
            text_engine,
            rx,
            ry + th_m.ascent_phys,
            rx + rw - px(52.0, scale),
            tr_heading,
            14.0,
            scale,
            FontRole::UiBold,
            tok.text,
        );
        let cnt_str = format!("{}", dev_transfers.len());
        let cnt_h = px(18.0, scale);
        let _ = draw_badge_pill(
            surf,
            text_engine,
            scale,
            rx + th_m.width_phys + px(8.0, scale),
            ry + (th_m.line_height_phys - cnt_h) / 2,
            cnt_h,
            px(44.0, scale),
            &cnt_str,
            tok.card2,
            tok.border,
            tok.muted,
            None,
        );
        ry += th_m.line_height_phys + px(8.0, scale);

        let row_h = px(32.0, scale);
        let max_rows = ((bottom_limit - footer_reserve - ry - px(16.0, scale)) / row_h)
            .clamp(1, (dev_transfers.len() as i32).max(1)) as usize;
        let visible_tr = &dev_transfers[..max_rows];
        let tr_card_h = px(12.0, scale) + visible_tr.len() as i32 * row_h;
        draw_card(surf, rx, ry, rw, tr_card_h, scale, tok);

        let bar_w = px(150.0, scale).min((inner_w / 3).max(px(80.0, scale)));
        let bar_h = px(10.0, scale).max(6);
        let mut ty = ry + px(6.0, scale);
        for (idx, tr) in visible_tr.iter().enumerate() {
            if idx > 0 {
                surf.fill_rect(rx + card_pad_x, ty, inner_w, px1(scale), tok.border);
            }
            let lbl = tr_transfer_label_text(tr);
            let fg = if tr.ok == Some(false) {
                tok.danger
            } else {
                tok.text
            };
            draw_text_fit(
                surf,
                text_engine,
                rx + card_pad_x,
                ty + (row_h + sm.ascent_phys - sm.descent_phys) / 2,
                rx + rw - card_pad_x - bar_w - px(12.0, scale),
                &lbl,
                12.0,
                scale,
                FontRole::UiRegular,
                fg,
            );
            let bx_bar = rx + rw - card_pad_x - bar_w;
            let by_bar = ty + (row_h - bar_h) / 2;
            let br = bar_h / 2;
            fill_rounded_rect(surf, bx_bar, by_bar, bar_w, bar_h, br, tok.card2);
            stroke_rounded_rect(surf, bx_bar, by_bar, bar_w, bar_h, br, px1(scale), tok.border);
            let fill_w = ((bar_w as f32) * tr.progress_fraction()).round() as i32;
            if fill_w > 0 {
                let bar_col = match tr.ok {
                    Some(true) => tok.success,
                    Some(false) => tok.danger,
                    None => tok.accent,
                };
                fill_rounded_rect(
                    surf,
                    bx_bar,
                    by_bar,
                    fill_w.min(bar_w).max(bar_h.min(fill_w)),
                    bar_h,
                    br,
                    bar_col,
                );
            }
            ty += row_h;
        }
        ry += tr_card_h + px(12.0, scale);
    }

    // ------------------------------------------------------------------
    // Notifications / Messages Feed (C6 cards with full-pill Reply/Dismiss)
    // ------------------------------------------------------------------
    let dev_notes: Vec<&NotificationItem> = st
        .status
        .notifications
        .iter()
        .filter(|n| n.device_id.is_empty() || n.device_id == dev.id)
        .collect();
    if !dev_notes.is_empty() && ry + px(78.0, scale) < bottom_limit - footer_reserve {
        let notifs_heading = i18n::tr("Notifications");
        let nh_m = text_engine.layout_line(notifs_heading, 14.0, scale, FontRole::UiBold);
        surf.draw_text(
            text_engine,
            rx,
            ry + nh_m.ascent_phys,
            rx + rw - px(52.0, scale),
            notifs_heading,
            14.0,
            scale,
            FontRole::UiBold,
            tok.text,
        );
        let cnt_str = format!("{}", dev_notes.len());
        let cnt_h = px(18.0, scale);
        let _ = draw_badge_pill(
            surf,
            text_engine,
            scale,
            rx + nh_m.width_phys + px(8.0, scale),
            ry + (nh_m.line_height_phys - cnt_h) / 2,
            cnt_h,
            px(44.0, scale),
            &cnt_str,
            tok.accent_soft,
            tok.accent,
            tok.accent,
            None,
        );
        ry += nh_m.line_height_phys + px(8.0, scale);

        let nh_card = px(60.0, scale);
        let card_gap = px(8.0, scale);
        let nb_h = px(26.0, scale);
        let notif_top = ry;
        let notif_bot = bottom_limit - footer_reserve;
        let notif_h = (notif_bot - notif_top).max(1);
        let total_notif_h = (dev_notes.len() as i32) * (nh_card + card_gap) - card_gap;
        let sb_w = px(6.0, scale).max(4);
        hits.notif_list_rect = Some(Rect {
            x: rx,
            y: notif_top,
            w: rw,
            h: notif_h,
        });
        hits.notif_sb = VScrollbar::compute(
            rx + rw - sb_w,
            notif_top,
            sb_w,
            notif_h,
            notif_h,
            total_notif_h,
            st.notif_scroll,
            px(24.0, scale),
            (14.0 * scale).round() as i32,
        );
        let nscroll = st
            .notif_scroll
            .clamp(0, hits.notif_sb.map(|s| s.max_scroll).unwrap_or(0));
        let rw = if hits.notif_sb.is_some() {
            (rw - sb_w - px(6.0, scale)).max(px(120.0, scale))
        } else {
            rw
        };
        ry = notif_top - nscroll;
        // Cards cut by the viewport edges are drawn whole, then the pixels outside the
        // viewport are put back, so a half-scrolled card shows its visible part instead of
        // leaving an empty band (the old code skipped every card not fully inside).
        let band_x = rx;
        let band_w = rw + sb_w + px(6.0, scale);
        let above = PixelBand::save(surf, band_x, notif_top - nh_card, band_w, nh_card);
        let below = PixelBand::save(surf, band_x, notif_bot, band_w, nh_card);
        for note in &dev_notes {
            if !row_intersects(ry, nh_card, notif_top, notif_bot) {
                if ry >= notif_bot {
                    break;
                }
                ry += nh_card + card_gap;
                continue;
            }
            draw_card(surf, rx, ry, rw, nh_card, scale, tok);

            // Left vertical accent indicator
            let strip_w = px(3.0, scale).max(2);
            let strip_inset = px(10.0, scale);
            fill_rounded_rect(
                surf,
                rx + px(6.0, scale),
                ry + strip_inset,
                strip_w,
                nh_card - strip_inset * 2,
                strip_w / 2,
                if note.reply_id.is_some() {
                    tok.accent
                } else {
                    tok.border_strong
                },
            );

            let dis_lbl = i18n::tr("Dismiss");
            let rep_lbl = i18n::tr("Reply");
            let dis_w = measure_button_width(text_engine, scale, dis_lbl, false, 72.0, false);
            let rep_w = measure_button_width(text_engine, scale, rep_lbl, false, 64.0, true);
            let btn_area_w = if note.reply_id.is_some() {
                dis_w + rep_w + px(22.0, scale)
            } else {
                dis_w + px(16.0, scale)
            };
            let text_left = rx + px(16.0, scale);
            let text_right = (rx + rw - btn_area_w - px(10.0, scale)).max(text_left + px(80.0, scale));

            // Line 1: compact app badge pill + sender title
            let app_pill_h = px(18.0, scale);
            let app_pill_y = ry + px(9.0, scale);
            let app_w = draw_badge_pill(
                surf,
                text_engine,
                scale,
                text_left,
                app_pill_y,
                app_pill_h,
                (text_right - text_left).min(px(120.0, scale)),
                &note.app,
                if note.reply_id.is_some() {
                    tok.accent_soft
                } else {
                    tok.card2
                },
                if note.reply_id.is_some() {
                    tok.accent
                } else {
                    tok.border
                },
                if note.reply_id.is_some() {
                    tok.accent
                } else {
                    tok.muted
                },
                None,
            );
            if !note.title.is_empty() && text_left + app_w + px(8.0, scale) < text_right {
                let tm = text_engine.layout_line(&note.title, 12.0, scale, FontRole::UiBold);
                draw_text_fit(
                    surf,
                    text_engine,
                    text_left + app_w + px(8.0, scale),
                    app_pill_y + (app_pill_h + tm.ascent_phys - tm.descent_phys) / 2,
                    text_right,
                    &note.title,
                    12.0,
                    scale,
                    FontRole::UiBold,
                    tok.text,
                );
            }

            // Line 2: notification / SMS message snippet
            if !note.text.is_empty() {
                draw_text_fit(
                    surf,
                    text_engine,
                    text_left,
                    ry + px(33.0, scale) + sm.ascent_phys,
                    text_right,
                    &note.text,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    tok.muted,
                );
            }

            // Right-aligned full-pill Dismiss & Reply buttons
            let nb_y = ry + (nh_card - nb_h) / 2;
            let mut nbx = rx + rw - px(12.0, scale);
            nbx -= dis_w;
            let dis_id = WidgetId::NotifDismiss(note.id.clone());
            let dis_rect = Rect {
                x: nbx,
                y: nb_y,
                w: dis_w,
                h: nb_h,
            };
            draw_pill_button(
                surf,
                text_engine,
                icon_loader,
                pal,
                scale,
                dis_rect,
                dis_lbl,
                None,
                !ro,
                st.hover == Some(&dis_id),
                st.pressed == Some(&dis_id),
                PillStyle::Secondary,
            );
            if let Some(vis) = clip_rect_v(dis_rect, notif_top, notif_bot) {
                hits.targets.push(HitTarget {
                    id: dis_id,
                    rect: vis,
                    enabled: !ro,
                    is_link: false,
                    is_input: false,
                });
            }

            if note.reply_id.is_some() {
                nbx -= rep_w + px(6.0, scale);
                let rep_id = WidgetId::NotifReply(note.id.clone());
                let rep_rect = Rect {
                    x: nbx,
                    y: nb_y,
                    w: rep_w,
                    h: nb_h,
                };
                draw_pill_button(
                    surf,
                    text_engine,
                    icon_loader,
                    pal,
                    scale,
                    rep_rect,
                    rep_lbl,
                    None,
                    !ro && up,
                    st.hover == Some(&rep_id),
                    st.pressed == Some(&rep_id),
                    PillStyle::Primary,
                );
                if let Some(vis) = clip_rect_v(rep_rect, notif_top, notif_bot) {
                    hits.targets.push(HitTarget {
                        id: rep_id,
                        rect: vis,
                        enabled: !ro && up,
                        is_link: false,
                        is_input: false,
                    });
                }
            }
            ry += nh_card + card_gap;
        }
        above.restore(surf);
        below.restore(surf);
        if let Some(sb) = hits.notif_sb {
            let dragging = st.sb_drag == Some(ScrollTarget::Notifs);
            let hovered = st.sb_hover == Some(ScrollTarget::Notifs);
            if dragging || hovered {
                let tr_col = mix_rgb(tok.canvas, tok.border_strong, 0.25);
                fill_rounded_rect(surf, sb.track_x, sb.track_y, sb.track_w, sb.track_h, sb.track_w / 2, tr_col);
            }
            let th_col = if dragging {
                tok.accent
            } else if hovered {
                mix_rgb(tok.border_strong, tok.accent, 0.5)
            } else {
                tok.border_strong
            };
            fill_rounded_rect(surf, sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h, sb.track_w / 2, th_col);
        }
    }

    // Bottom-left danger-tinted "Unpair this phone" pill button
    let unpair_lbl = i18n::tr("Unpair this phone");
    let unpair_h = px(28.0, scale);
    let unpair_w = measure_button_width(text_engine, scale, unpair_lbl, false, 130.0, false).min(rw);
    let r_unpair = Rect {
        x: rx,
        y: bottom_limit - unpair_h,
        w: unpair_w,
        h: unpair_h,
    };
    draw_pill_button(
        surf,
        text_engine,
        icon_loader,
        pal,
        scale,
        r_unpair,
        unpair_lbl,
        None,
        !ro,
        st.hover == Some(&WidgetId::UnpairLink),
        st.pressed == Some(&WidgetId::UnpairLink),
        PillStyle::Danger,
    );
    hits.targets.push(HitTarget {
        id: WidgetId::UnpairLink,
        rect: r_unpair,
        enabled: !ro,
        is_link: true,
        is_input: false,
    });
}

#[allow(clippy::too_many_arguments)]
fn render_settings_page(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    icon_loader: &mut IconLoader,
    pal: &Palette,
    scale: f32,
    rx: i32,
    mut ry: i32,
    rw: i32,
    bottom_limit: i32,
    st: &MainUiState<'_>,
    hits: &mut HitMap,
) {
    let tok = &pal.tok;
    let ro = st.read_only_reason.is_some();
    let set_title = i18n::tr("Settings");
    let h1_m = text_engine.layout_line(set_title, 20.0, scale, FontRole::UiBold);
    draw_text_fit(
        surf,
        text_engine,
        rx,
        ry + h1_m.ascent_phys,
        rx + rw,
        set_title,
        20.0,
        scale,
        FontRole::UiBold,
        tok.text,
    );
    ry += h1_m.line_height_phys + px(10.0, scale);

    let card_pad_x = px(14.0, scale);
    let card_pad_y = px(10.0, scale);
    let inner_w = (rw - card_pad_x * 2).max(120);
    let pc_name_heading = i18n::tr("This PC's name on the phone");
    let h2_m = text_engine.layout_line(pc_name_heading, 13.0, scale, FontRole::UiBold);

    // ------------------------------------------------------------------
    // Card 1: PC Identity / Rename
    // ------------------------------------------------------------------
    let row_h = px(28.0, scale);
    let gap = px(10.0, scale);
    let name_card_h = card_pad_y * 2 + h2_m.line_height_phys + px(6.0, scale) + row_h;
    draw_card(surf, rx, ry, rw, name_card_h, scale, tok);

    let mut cy = ry + card_pad_y;
    draw_text_fit(
        surf,
        text_engine,
        rx + card_pad_x,
        cy + h2_m.ascent_phys,
        rx + rw - card_pad_x,
        pc_name_heading,
        13.0,
        scale,
        FontRole::UiBold,
        tok.text,
    );
    cy += h2_m.line_height_phys + px(6.0, scale);

    let rename_lbl = i18n::tr("Rename");
    let rename_w = measure_button_width(text_engine, scale, rename_lbl, false, 88.0, true).min(inner_w / 2);
    let name_w = (inner_w - rename_w - gap).max(px(120.0, scale));
    let name_rect = Rect {
        x: rx + card_pad_x,
        y: cy,
        w: name_w,
        h: row_h,
    };
    draw_line_edit(
        surf,
        text_engine,
        pal,
        scale,
        name_rect,
        st.name_field,
        i18n::tr("PC name"),
        !ro,
        st.focus == FocusField::NameInput,
        st.hover == Some(&WidgetId::NameInput),
        st.caret_visible,
    );
    hits.targets.push(HitTarget {
        id: WidgetId::NameInput,
        rect: name_rect,
        enabled: !ro,
        is_link: false,
        is_input: true,
    });

    let ren_rect = Rect {
        x: name_rect.x + name_rect.w + gap,
        y: cy,
        w: rename_w,
        h: row_h,
    };
    draw_pill_button(
        surf,
        text_engine,
        icon_loader,
        pal,
        scale,
        ren_rect,
        rename_lbl,
        None,
        !ro,
        st.hover == Some(&WidgetId::RenameBtn),
        st.pressed == Some(&WidgetId::RenameBtn),
        PillStyle::Primary,
    );
    hits.targets.push(HitTarget {
        id: WidgetId::RenameBtn,
        rect: ren_rect,
        enabled: !ro,
        is_link: false,
        is_input: false,
    });
    ry += name_card_h + px(10.0, scale);

    // ------------------------------------------------------------------
    // Card 2: Preferences (Code C `draw_toggle_switch` toggle rows)
    // ------------------------------------------------------------------
    let option_rows: Vec<(&'static str, Vec<String>, i32, i32)> = OPTION_ITEMS
        .iter()
        .map(|&(key, label)| {
            let (lines, rh, lh) = toggle_row_metrics(text_engine, scale, inner_w, i18n::tr(label));
            (key, lines, rh, lh)
        })
        .collect();
    let opts_total_h: i32 = option_rows.iter().map(|r| r.2).sum();
    let prefs_card_h = card_pad_y * 2 + h2_m.line_height_phys + px(6.0, scale) + opts_total_h;
    draw_card(surf, rx, ry, rw, prefs_card_h, scale, tok);

    cy = ry + card_pad_y;
    let what_heading = i18n::tr("What Phone Link does");
    draw_text_fit(
        surf,
        text_engine,
        rx + card_pad_x,
        cy + h2_m.ascent_phys,
        rx + rw - card_pad_x,
        what_heading,
        13.0,
        scale,
        FontRole::UiBold,
        tok.text,
    );
    cy += h2_m.line_height_phys + px(6.0, scale);

    for (idx, (key, lines, th, lh)) in option_rows.iter().enumerate() {
        if idx > 0 {
            surf.fill_rect(
                rx + card_pad_x + px(4.0, scale),
                cy,
                inner_w - px(8.0, scale),
                px1(scale),
                tok.border,
            );
        }
        let wid = WidgetId::OptionCheck((*key).to_string());
        let checked = st.status.settings.get_bool(key).unwrap_or(true);
        let crect = draw_toggle_row(
            surf,
            text_engine,
            pal,
            scale,
            rx + card_pad_x,
            cy,
            inner_w,
            *th,
            lines,
            *lh,
            checked,
            !ro,
            st.hover == Some(&wid),
        );
        hits.targets.push(HitTarget {
            id: wid,
            rect: crect,
            enabled: !ro,
            is_link: true,
            is_input: false,
        });
        cy += *th;
    }
    ry += prefs_card_h + px(10.0, scale);

    // ------------------------------------------------------------------
    // Card 3: Received Files Folder + Firewall Helper (responsive rows)
    // ------------------------------------------------------------------
    let chg_lbl = i18n::tr("Change...");
    let chg_w = measure_button_width(text_engine, scale, chg_lbl, false, 88.0, false).min(inner_w);
    let rx_lbl = i18n::tr("Received files go to:");
    let folder_txt = if st.status.settings.downloads.is_empty() {
        i18n::tr("the Downloads folder")
    } else {
        st.status.settings.downloads.as_str()
    };
    let rm = text_engine.layout_line(rx_lbl, 12.0, scale, FontRole::UiRegular);
    let fm = text_engine.layout_line(folder_txt, 12.0, scale, FontRole::UiRegular);
    let min_folder_w = fm.width_phys.min(px(120.0, scale));
    let stack_rx = rm.width_phys + px(18.0, scale) + min_folder_w + chg_w > inner_w;
    let rx_row_h = if stack_rx {
        rm.line_height_phys + px(6.0, scale) + row_h
    } else {
        row_h
    };

    let fw_txt = i18n::tr("The firewall must let phones on this network reach Phone Link.");
    let fw_label = i18n::tr("Allow through the firewall...");
    let fw_w = measure_button_width(text_engine, scale, fw_label, true, 164.0, false).min(inner_w);
    let fw_m = text_engine.layout_line(fw_txt, 12.0, scale, FontRole::UiRegular);
    let fw_lh = fw_m.line_height_phys.max(px(16.0, scale));
    let stack_fw = fw_m.width_phys + fw_w + px(16.0, scale) > inner_w;
    let fw_lines = if stack_fw {
        wrap_lines(text_engine, fw_txt, 12.0, scale, FontRole::UiRegular, inner_w)
    } else {
        Vec::new()
    };
    let fw_row_h = if stack_fw {
        fw_lines.len() as i32 * fw_lh + px(8.0, scale) + row_h
    } else {
        row_h
    };

    let div_pad = px(10.0, scale);
    let net_card_h = card_pad_y * 2 + rx_row_h + div_pad + fw_row_h;
    draw_card(surf, rx, ry, rw, net_card_h, scale, tok);

    cy = ry + card_pad_y;
    let chg_rect = if stack_rx {
        draw_text_fit(
            surf,
            text_engine,
            rx + card_pad_x,
            cy + rm.ascent_phys,
            rx + rw - card_pad_x,
            rx_lbl,
            12.0,
            scale,
            FontRole::UiRegular,
            tok.text,
        );
        let btn_y = cy + rm.line_height_phys + px(6.0, scale);
        let r = Rect {
            x: rx + rw - card_pad_x - chg_w,
            y: btn_y,
            w: chg_w,
            h: row_h,
        };
        draw_text_fit(
            surf,
            text_engine,
            rx + card_pad_x,
            btn_y + (row_h + fm.ascent_phys - fm.descent_phys) / 2,
            r.x - px(8.0, scale),
            folder_txt,
            12.0,
            scale,
            FontRole::UiRegular,
            tok.muted,
        );
        r
    } else {
        let r = Rect {
            x: rx + rw - card_pad_x - chg_w,
            y: cy,
            w: chg_w,
            h: row_h,
        };
        let base_y = cy + (row_h + rm.ascent_phys - rm.descent_phys) / 2;
        surf.draw_text(
            text_engine,
            rx + card_pad_x,
            base_y,
            rx + card_pad_x + rm.width_phys + px(6.0, scale),
            rx_lbl,
            12.0,
            scale,
            FontRole::UiRegular,
            tok.text,
        );
        draw_text_fit(
            surf,
            text_engine,
            rx + card_pad_x + rm.width_phys + px(8.0, scale),
            base_y,
            r.x - px(8.0, scale),
            folder_txt,
            12.0,
            scale,
            FontRole::UiRegular,
            tok.muted,
        );
        r
    };
    draw_pill_button(
        surf,
        text_engine,
        icon_loader,
        pal,
        scale,
        chg_rect,
        chg_lbl,
        None,
        !ro,
        st.hover == Some(&WidgetId::FolderBtn),
        st.pressed == Some(&WidgetId::FolderBtn),
        PillStyle::Secondary,
    );
    hits.targets.push(HitTarget {
        id: WidgetId::FolderBtn,
        rect: chg_rect,
        enabled: !ro,
        is_link: false,
        is_input: false,
    });

    cy += rx_row_h + px(4.0, scale);
    surf.fill_rect(rx + card_pad_x, cy, inner_w, px1(scale), tok.border);
    cy += px(6.0, scale);

    let fw_rect = if stack_fw {
        let mut fy = cy;
        for ln in &fw_lines {
            surf.draw_text(
                text_engine,
                rx + card_pad_x,
                fy + fw_m.ascent_phys,
                rx + rw - card_pad_x,
                ln,
                12.0,
                scale,
                FontRole::UiRegular,
                tok.text,
            );
            fy += fw_lh;
        }
        Rect {
            x: rx + card_pad_x,
            y: fy + px(6.0, scale),
            w: fw_w,
            h: row_h,
        }
    } else {
        let r = Rect {
            x: rx + rw - card_pad_x - fw_w,
            y: cy,
            w: fw_w,
            h: row_h,
        };
        surf.draw_text(
            text_engine,
            rx + card_pad_x,
            cy + (row_h + fw_m.ascent_phys - fw_m.descent_phys) / 2,
            r.x - px(10.0, scale),
            fw_txt,
            12.0,
            scale,
            FontRole::UiRegular,
            tok.text,
        );
        r
    };
    draw_pill_button(
        surf,
        text_engine,
        icon_loader,
        pal,
        scale,
        fw_rect,
        fw_label,
        Some(IconKind::Firewall),
        true,
        st.hover == Some(&WidgetId::FirewallSettings),
        st.pressed == Some(&WidgetId::FirewallSettings),
        PillStyle::Secondary,
    );
    hits.targets.push(HitTarget {
        id: WidgetId::FirewallSettings,
        rect: fw_rect,
        enabled: true,
        is_link: false,
        is_input: false,
    });
    ry += net_card_h + px(10.0, scale);

    // ------------------------------------------------------------------
    // Fingerprint strip (when space permits)
    // ------------------------------------------------------------------
    if !st.status.fingerprint.is_empty() && ry + px(34.0, scale) <= bottom_limit {
        let fp_text = if i18n::current_locale() == "en" {
            format!("This PC's key: {}", st.status.fingerprint)
        } else {
            format!("{}: {}", i18n::tr("Key"), st.status.fingerprint)
        };
        let fp_lines = wrap_lines(
            text_engine,
            &fp_text,
            11.0,
            scale,
            FontRole::UiRegular,
            inner_w,
        );
        let fm = text_engine.layout_line("Ag", 11.0, scale, FontRole::UiRegular);
        let flh = fm.line_height_phys.max(px(14.0, scale));
        let max_lines = ((bottom_limit - ry - px(14.0, scale)) / flh).max(1) as usize;
        let show_lines = &fp_lines[..fp_lines.len().min(max_lines)];
        let fp_h = show_lines.len() as i32 * flh + px(14.0, scale);
        let r_fp = ModernTokens::radius_px(tok.r_input, rw, fp_h, scale);
        fill_rounded_rect(surf, rx, ry, rw, fp_h, r_fp, tok.card2);
        stroke_rounded_rect(surf, rx, ry, rw, fp_h, r_fp, px1(scale), tok.border);
        let mut fy = ry + px(7.0, scale);
        for ln in show_lines {
            surf.draw_text(
                text_engine,
                rx + card_pad_x,
                fy + fm.ascent_phys,
                rx + rw - card_pad_x,
                ln,
                11.0,
                scale,
                FontRole::UiRegular,
                tok.muted,
            );
            fy += flh;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_offline_page(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    icon_loader: &mut IconLoader,
    pal: &Palette,
    scale: f32,
    rx: i32,
    ry: i32,
    rw: i32,
    st: &MainUiState<'_>,
    hits: &mut HitMap,
) {
    let tok = &pal.tok;
    let ro = st.read_only_reason.is_some();
    let card_pad_x = px(18.0, scale);
    let card_pad_y = px(16.0, scale);
    let inner_w = (rw - card_pad_x * 2).max(120);
    let badge_h = px(22.0, scale);
    let offline_title = i18n::tr("Phone Link is not running");
    let h1_lines = wrap_lines(text_engine, offline_title, 20.0, scale, FontRole::UiBold, inner_w);
    let h1_m = text_engine.layout_line("Ag", 20.0, scale, FontRole::UiBold);
    let h1_lh = h1_m.line_height_phys.max(px(26.0, scale));
    let h1_h = h1_lines.len() as i32 * h1_lh;
    let body_txt = i18n::tr("The part of Phone Link that talks to your phones runs in the background. It starts when you open Phone Link, and by itself when you sign in once a phone is paired.");
    let body_lines = wrap_lines(text_engine, body_txt, 12.0, scale, FontRole::UiRegular, inner_w);
    let bm = text_engine.layout_line("Ag", 12.0, scale, FontRole::UiRegular);
    let blh = bm.line_height_phys.max(px(16.0, scale));
    let body_h = body_lines.len() as i32 * blh;
    let btn_h = px(32.0, scale);

    let card_h = card_pad_y * 2
        + badge_h
        + px(10.0, scale)
        + h1_h
        + px(10.0, scale)
        + body_h
        + px(16.0, scale)
        + btn_h;
    draw_card(surf, rx, ry, rw, card_h, scale, tok);

    let mut cy = ry + card_pad_y;
    let _ = draw_badge_pill(
        surf,
        text_engine,
        scale,
        rx + card_pad_x,
        cy,
        badge_h,
        inner_w,
        i18n::tr("Background service stopped"),
        pal.warning_bg,
        pal.warning_border,
        pal.warning_text,
        Some(tok.warning),
    );
    cy += badge_h + px(10.0, scale);

    for ln in &h1_lines {
        surf.draw_text(
            text_engine,
            rx + card_pad_x,
            cy + h1_m.ascent_phys,
            rx + rw - card_pad_x,
            ln,
            20.0,
            scale,
            FontRole::UiBold,
            tok.text,
        );
        cy += h1_lh;
    }
    cy += px(10.0, scale);

    for ln in &body_lines {
        surf.draw_text(
            text_engine,
            rx + card_pad_x,
            cy + bm.ascent_phys,
            rx + rw - card_pad_x,
            ln,
            12.0,
            scale,
            FontRole::UiRegular,
            tok.muted,
        );
        cy += blh;
    }
    cy += px(16.0, scale);

    let start_lbl = i18n::tr("Start Phone Link");
    let bw = measure_button_width(text_engine, scale, start_lbl, false, 140.0, true).min(inner_w);
    let brect = Rect {
        x: rx + card_pad_x,
        y: cy,
        w: bw,
        h: btn_h,
    };
    draw_pill_button(
        surf,
        text_engine,
        icon_loader,
        pal,
        scale,
        brect,
        start_lbl,
        None,
        !ro,
        st.hover == Some(&WidgetId::StartDaemonBtn),
        st.pressed == Some(&WidgetId::StartDaemonBtn),
        PillStyle::Primary,
    );
    hits.targets.push(HitTarget {
        id: WidgetId::StartDaemonBtn,
        rect: brect,
        enabled: !ro,
        is_link: false,
        is_input: false,
    });
}

// ---------------------------------------------------------------------------
// Quick-Reply Box Renderer (`--reply`, 420x300 logical -> 840x600 @ 200% HiDPI)
// ---------------------------------------------------------------------------

pub struct ReplyUiState<'a> {
    pub app: &'a str,
    pub title: &'a str,
    pub msg_text: &'a str,
    pub field: &'a TextFieldState,
    pub note: Option<&'a str>,
    pub send_enabled: bool,
    pub hover: Option<&'a WidgetId>,
    pub pressed: Option<&'a WidgetId>,
    pub caret_visible: bool,
}

pub fn render_reply(
    surf: &mut ShmSurface,
    text_engine: &mut TextEngine,
    icon_loader: &mut IconLoader,
    pal: &Palette,
    scale: f32,
    st: &ReplyUiState<'_>,
) -> HitMap {
    let tok = &pal.tok;
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let mut hits = HitMap::default();

    surf.clear(tok.canvas);

    let pad_x = px(16.0, scale);
    let pad_y = px(14.0, scale);
    let inner_w = (w - pad_x * 2).max(120);
    let mut cy = pad_y;

    let heading = if !st.title.is_empty() {
        st.title
    } else if !st.app.is_empty() {
        st.app
    } else {
        i18n::tr("Message")
    };

    // Incoming message header card
    let card_pad_x = px(12.0, scale);
    let card_pad_y = px(10.0, scale);
    let card_inner_w = (inner_w - card_pad_x * 2).max(80);
    let h2_m = text_engine.layout_line(heading, 14.5, scale, FontRole::UiBold);
    let sm = text_engine.layout_line("Ag", 12.0, scale, FontRole::UiRegular);
    let slh = sm.line_height_phys.max(px(16.0, scale));
    let trunc: String = st.msg_text.chars().take(2000).collect();
    let msg_lines = if trunc.is_empty() {
        Vec::new()
    } else {
        let mut l = wrap_lines(
            text_engine,
            &trunc,
            12.0,
            scale,
            FontRole::UiRegular,
            card_inner_w,
        );
        l.truncate(4);
        l
    };
    let msg_h = if msg_lines.is_empty() {
        0
    } else {
        px(6.0, scale) + msg_lines.len() as i32 * slh
    };
    let head_card_h = card_pad_y * 2 + h2_m.line_height_phys.max(px(20.0, scale)) + msg_h;
    draw_card(surf, pad_x, cy, inner_w, head_card_h, scale, tok);

    let mut hx = pad_x + card_pad_x;
    let hy = cy + card_pad_y;
    if !st.app.is_empty() {
        let app_h = px(20.0, scale);
        let aw = draw_badge_pill(
            surf,
            text_engine,
            scale,
            hx,
            hy + (h2_m.line_height_phys.max(app_h) - app_h) / 2,
            app_h,
            (card_inner_w / 2).max(px(64.0, scale)),
            st.app,
            tok.accent_soft,
            tok.accent,
            tok.accent,
            None,
        );
        hx += aw + px(8.0, scale);
    }
    draw_text_fit(
        surf,
        text_engine,
        hx,
        hy + h2_m.ascent_phys,
        pad_x + inner_w - card_pad_x,
        heading,
        14.5,
        scale,
        FontRole::UiBold,
        tok.text,
    );
    if !msg_lines.is_empty() {
        let mut my = hy + h2_m.line_height_phys.max(px(20.0, scale)) + px(6.0, scale);
        for ln in &msg_lines {
            surf.draw_text(
                text_engine,
                pad_x + card_pad_x,
                my + sm.ascent_phys,
                pad_x + inner_w - card_pad_x,
                ln,
                12.0,
                scale,
                FontRole::UiRegular,
                tok.muted,
            );
            my += slh;
        }
    }
    cy += head_card_h + px(12.0, scale);

    // Multi-line rounded 10 lpx reply input
    let btn_h = px(30.0, scale);
    let note_h = if st.note.is_some() { px(22.0, scale) } else { 0 };
    let btn_y = h - pad_y - btn_h;
    let edit_h = (btn_y - note_h - px(12.0, scale) - cy).max(px(72.0, scale));
    let edit_rect = Rect {
        x: pad_x,
        y: cy,
        w: inner_w,
        h: edit_h,
    };

    let er = ModernTokens::radius_px(tok.r_input, edit_rect.w, edit_rect.h, scale);
    fill_rounded_rect(surf, edit_rect.x, edit_rect.y, edit_rect.w, edit_rect.h, er, pal.field_bg);
    stroke_rounded_rect(
        surf,
        edit_rect.x,
        edit_rect.y,
        edit_rect.w,
        edit_rect.h,
        er,
        px(2.0, scale).max(2),
        tok.accent,
    );

    let tx = edit_rect.x + px(10.0, scale);
    let ty = edit_rect.y + px(10.0, scale);
    let tw = (edit_rect.w - px(20.0, scale)).max(40);
    if st.field.text.is_empty() {
        draw_text_fit(
            surf,
            text_engine,
            tx,
            ty + sm.ascent_phys,
            tx + tw,
            i18n::tr("Your reply"),
            12.0,
            scale,
            FontRole::UiRegular,
            tok.muted,
        );
        if st.caret_visible {
            surf.fill_rect(tx, ty, px(1.5, scale).max(1), sm.line_height_phys, tok.accent);
        }
    } else {
        let lines = wrap_lines(
            text_engine,
            &st.field.text,
            12.0,
            scale,
            FontRole::UiRegular,
            tw,
        );
        let mut ly = ty;
        let mut last_end_x = tx;
        let mut last_y = ty;
        for ln in &lines {
            if ly + slh > edit_rect.y + edit_rect.h - px(6.0, scale) {
                break;
            }
            let mw = text_engine
                .layout_line(ln, 12.0, scale, FontRole::UiRegular)
                .width_phys;
            surf.draw_text(
                text_engine,
                tx,
                ly + sm.ascent_phys,
                tx + tw,
                ln,
                12.0,
                scale,
                FontRole::UiRegular,
                tok.text,
            );
            last_end_x = tx + mw;
            last_y = ly;
            ly += slh;
        }
        if st.caret_visible {
            surf.fill_rect(
                last_end_x.min(tx + tw),
                last_y,
                px(1.5, scale).max(1),
                slh,
                tok.accent,
            );
        }
    }
    hits.targets.push(HitTarget {
        id: WidgetId::ReplyInput,
        rect: edit_rect,
        enabled: true,
        is_link: false,
        is_input: true,
    });

    if let Some(note) = st.note {
        let note_disp = i18n::tr_dyn(note);
        let nm = text_engine.layout_line(&note_disp, 11.5, scale, FontRole::UiRegular);
        draw_text_fit(
            surf,
            text_engine,
            pad_x,
            btn_y - px(8.0, scale) - nm.descent_phys,
            pad_x + inner_w,
            &note_disp,
            11.5,
            scale,
            FontRole::UiRegular,
            tok.danger,
        );
    }

    let cancel_lbl = i18n::tr("Cancel");
    let send_lbl = i18n::tr("Send");
    let gap = px(8.0, scale);
    let max_each = ((inner_w - gap) / 2).max(px(64.0, scale));
    let cancel_w = measure_button_width(text_engine, scale, cancel_lbl, false, 88.0, false).min(max_each);
    let send_w = measure_button_width(text_engine, scale, send_lbl, false, 88.0, true).min(max_each);
    let cancel_rect = Rect {
        x: pad_x + inner_w - cancel_w,
        y: btn_y,
        w: cancel_w,
        h: btn_h,
    };
    let send_rect = Rect {
        x: cancel_rect.x - gap - send_w,
        y: btn_y,
        w: send_w,
        h: btn_h,
    };

    draw_pill_button(
        surf,
        text_engine,
        icon_loader,
        pal,
        scale,
        send_rect,
        send_lbl,
        None,
        st.send_enabled,
        st.hover == Some(&WidgetId::ReplySendBtn),
        st.pressed == Some(&WidgetId::ReplySendBtn),
        PillStyle::Primary,
    );
    hits.targets.push(HitTarget {
        id: WidgetId::ReplySendBtn,
        rect: send_rect,
        enabled: st.send_enabled,
        is_link: false,
        is_input: false,
    });

    draw_pill_button(
        surf,
        text_engine,
        icon_loader,
        pal,
        scale,
        cancel_rect,
        cancel_lbl,
        None,
        true,
        st.hover == Some(&WidgetId::ReplyCancelBtn),
        st.pressed == Some(&WidgetId::ReplyCancelBtn),
        PillStyle::Secondary,
    );
    hits.targets.push(HitTarget {
        id: WidgetId::ReplyCancelBtn,
        rect: cancel_rect,
        enabled: true,
        is_link: false,
        is_input: false,
    });

    hits
}

/// Ensure we never leak `model::VERSION` unused warnings.
pub fn _touch_model() {
    let _ = model::VERSION;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn engine() -> Option<TextEngine> {
        TextEngine::new(None)
    }

    #[test]
    fn single_line_joins_newlines_with_spaces() {
        // Regression: "Рядок1\nРядок2" rendered as "Рядок1Рядок2" in the notification card.
        assert_eq!(single_line("Рядок1\nРядок2  з\tпереносом "), "Рядок1 Рядок2 з переносом");
        assert_eq!(single_line(""), "");
    }

    #[test]
    fn row_and_rect_clipping() {
        assert!(row_intersects(90, 20, 100, 200)); // cut at the top
        assert!(row_intersects(190, 20, 100, 200)); // cut at the bottom
        assert!(!row_intersects(80, 20, 100, 200));
        assert!(!row_intersects(200, 20, 100, 200));
        let r = Rect { x: 5, y: 90, w: 40, h: 20 };
        assert_eq!(clip_rect_v(r, 100, 200), Some(Rect { x: 5, y: 100, w: 40, h: 10 }));
        assert_eq!(clip_rect_v(r, 110, 200), None);
        let inside = Rect { x: 5, y: 120, w: 40, h: 20 };
        assert_eq!(clip_rect_v(inside, 100, 200), Some(inside));
    }

    #[test]
    fn pixel_band_round_trip() {
        let mut surf = ShmSurface::new_offscreen(40, 30);
        surf.fill_rect(0, 0, 40, 30, (10, 20, 30));
        let band = PixelBand::save(&surf, 5, -5, 20, 15); // clamped at the top edge
        surf.fill_rect(0, 0, 40, 30, (200, 200, 200));
        band.restore(&mut surf);
        let px = surf.pixels();
        let at = |x: usize, y: usize| &px[(y * 40 + x) * 4..(y * 40 + x) * 4 + 3];
        assert_eq!(at(6, 2), &[30, 20, 10]); // restored (BGR)
        assert_eq!(at(30, 2), &[200, 200, 200]); // outside the band
        assert_eq!(at(6, 20), &[200, 200, 200]);
    }

    #[test]
    fn fit_line_elides_instead_of_hard_cut() {
        let Some(mut te) = engine() else { return };
        let long = "Дуже довга назва телефона користувача Олександра для перевірки";
        let out = fit_line(&mut te, long, 0, 300, 12.0, 2.0, FontRole::UiBold);
        assert!(out.ends_with('…'), "got {out:?}");
        assert!(te.layout_line(&out, 12.0, 2.0, FontRole::UiBold).width_phys <= 300);
        let short = fit_line(&mut te, "Pixel\nTest", 0, 2000, 12.0, 2.0, FontRole::UiBold);
        assert_eq!(short, "Pixel Test");
    }

    #[test]
    fn wrap_lines_splits_long_token_after_words() {
        let Some(mut te) = engine() else { return };
        let fp = "6c:7b:5e:69:06:a5:60:42:d2:00:41:24:fa:0e:8e:cb:4e:ed:3d:cf:bc:16:2f:80:0b:43";
        let text = format!("This PC's key: {fp}");
        let limit = 400;
        let lines = wrap_lines(&mut te, &text, 11.0, 2.0, FontRole::UiRegular, limit);
        assert!(lines.len() >= 3, "{lines:?}");
        for l in &lines {
            let w = te.layout_line(l, 11.0, 2.0, FontRole::UiRegular).width_phys;
            assert!(w <= limit, "line {l:?} is {w}px > {limit}px");
        }
        assert_eq!(lines.concat().replace(' ', ""), text.replace(' ', ""));
    }

    fn snapshot_with_notes(n: usize) -> StatusSnapshot {
        let notes: Vec<_> = (0..n)
            .map(|i| {
                json!({"app": "Chat", "device": "pixel-001", "id": format!("n-{i}"),
                       "reply_id": format!("r-{i}"), "text": format!("Повідомлення {i}"),
                       "timestamp": 1, "title": format!("Олена {i}")})
            })
            .collect();
        StatusSnapshot::from_json(&json!({
            "running": true, "id": "pc", "name": "demo-pc", "fingerprint": "aa:bb",
            "devices": [{"id": "pixel-001", "name": "Pixel Test", "paired": true,
                         "reachable": true, "state": "paired", "type": "phone",
                         "battery": {"charge": 50, "charging": false},
                         "incoming": ["kdeconnect.ping", "kdeconnect.notification",
                                      "kdeconnect.notification.reply"]}],
            "notifications": notes,
        }))
    }

    fn render_device(status: &StatusSnapshot, notif_scroll: i32) -> Option<(ShmSurface, HitMap, Palette)> {
        let mut te = engine()?;
        let mut icons = IconLoader::new();
        let pal = Palette::from_mode(false, "#3898ff");
        let mut surf = ShmSurface::new_offscreen(1800, 1200);
        let empty = TextFieldState::new(64);
        let st = MainUiState {
            status,
            page: Page::Device,
            selected_device: Some("pixel-001"),
            hover: None,
            pressed: None,
            focus: FocusField::None,
            addr_field: &empty,
            name_field: &empty,
            read_only_reason: None,
            error_text: None,
            device_scroll: 0,
            notif_scroll,
            sb_hover: None,
            sb_drag: None,
            xdnd_hover: false,
            caret_visible: false,
        };
        let hits = render_main(&mut surf, &mut te, &mut icons, &pal, 2.0, &st);
        Some((surf, hits, pal))
    }

    /// Regression: with the list scrolled half a card, the card cut by the top edge was
    /// skipped entirely, leaving an empty band under the "Notifications" heading.
    #[test]
    fn scrolled_notification_list_has_no_blank_band() {
        let status = snapshot_with_notes(14);
        let Some((_, hits0, _)) = render_device(&status, 0) else { return };
        let list = hits0.notif_list_rect.expect("notification list");
        let half_card = px(30.0, 2.0);
        let Some((surf, hits, pal)) = render_device(&status, half_card) else { return };
        let canvas = pal.tok.canvas;
        let px_at = |x: i32, y: i32| {
            let o = ((y * surf.width() as i32 + x) * 4) as usize;
            let p = surf.pixels();
            (p[o + 2], p[o + 1], p[o])
        };
        let x = list.x + list.w / 3;
        let top_band_has_card = (list.y..list.y + px(20.0, 2.0)).any(|y| px_at(x, y) != canvas);
        assert!(top_band_has_card, "blank band at the top of the scrolled list");
        // Nothing of a cut card may be drawn above the list (over the heading).
        assert_eq!(px_at(x, list.y - 2), canvas);
        // Every clickable notification button stays inside the visible list.
        for t in &hits.targets {
            if matches!(t.id, WidgetId::NotifReply(_) | WidgetId::NotifDismiss(_)) {
                assert!(t.rect.y >= list.y && t.rect.y + t.rect.h <= list.y + list.h, "{t:?}");
            }
        }
    }

    static TEST_I18N_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn i18n_pages_render_without_overlap_or_clipping() {
        let _guard = TEST_I18N_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(mut te) = engine() else { return };
        let mut icons = IconLoader::new();
        let pal = Palette::from_mode(false, "#3898ff");
        let prev_loc = i18n::current_locale();

        let status = StatusSnapshot::from_json(&json!({
            "running": true,
            "id": "pc-001",
            "name": "nfua-test",
            "fingerprint": "6c:7b:5e:69:06:a5:60:42:d2:00:41:24:fa:0e:8e:cb",
            "devices": [
                {
                    "id": "pixel-001",
                    "name": "Pixel 9 Pro",
                    "paired": true,
                    "reachable": true,
                    "state": "paired",
                    "type": "phone",
                    "address": "192.168.1.44",
                    "battery": {"charge": 82, "charging": true},
                    "incoming": ["kdeconnect.ping", "kdeconnect.share.request", "kdeconnect.findmyphone.request", "kdeconnect.notification", "kdeconnect.notification.reply"]
                },
                {
                    "id": "tab-002",
                    "name": "Galaxy Tab",
                    "paired": false,
                    "reachable": true,
                    "state": "requested-by-peer",
                    "key": "A1B2C3D4",
                    "type": "tablet"
                }
            ],
            "transfers": [
                {"tag": "t1", "device": "pixel-001", "direction": "out", "name": "photo.png", "total": 4096, "done": 4096, "ok": true, "why": ""},
                {"tag": "t2", "device": "pixel-001", "direction": "in", "name": "notes.txt", "total": 1024, "done": 512, "ok": false, "why": ""}
            ],
            "notifications": [
                {"id": "n-1", "device": "pixel-001", "app": "Chat", "title": "Olena", "text": "Hello!", "reply_id": "r-1", "timestamp": 1}
            ]
        }));
        let empty = TextFieldState::new(64);

        let rects_overlap = |a: Rect, b: Rect| -> bool {
            a.x < b.x + b.w && a.x + a.w > b.x && a.y < b.y + b.h && a.y + a.h > b.y
        };

        for loc in ["en", "uk", "de"] {
            let _ = i18n::set_active_locale(loc);
            let paired_txt = tr_device_state_text(&status.devices[0]);
            let req_txt = tr_device_state_text(&status.devices[1]);
            assert!(!paired_txt.is_empty());
            assert!(!req_txt.is_empty());
            if loc == "uk" {
                assert!(paired_txt.contains("Підключено"), "got {paired_txt}");
                assert!(paired_txt.contains("заряджається"), "got {paired_txt}");
                assert_eq!(req_txt, "Хоче утворити пару");
            }

            for (w, h, scale, check_v_bounds) in [
                (1800u32, 1200u32, 2.0f32, true),
                (900u32, 600u32, 1.0f32, true),
                (680u32, 440u32, 1.0f32, false),
            ] {
                let mut surf = ShmSurface::new_offscreen(w, h);
                for (page, sel) in [
                    (Page::Help, None),
                    (Page::Device, Some("pixel-001")),
                    (Page::Device, Some("tab-002")),
                    (Page::Settings, None),
                    (Page::Offline, None),
                ] {
                    let st = MainUiState {
                        status: &status,
                        page,
                        selected_device: sel,
                        hover: None,
                        pressed: None,
                        focus: FocusField::None,
                        addr_field: &empty,
                        name_field: &empty,
                        read_only_reason: if check_v_bounds {
                            Some(i18n::tr(model::AGENT_GATE_MSG))
                        } else {
                            None
                        },
                        error_text: None,
                        device_scroll: 0,
                        notif_scroll: 0,
                        sb_hover: None,
                        sb_drag: None,
                        xdnd_hover: false,
                        caret_visible: false,
                    };
                    let hm = render_main(&mut surf, &mut te, &mut icons, &pal, scale, &st);
                    for (i, a) in hm.targets.iter().enumerate() {
                        assert!(a.rect.x >= 0 && a.rect.y >= 0, "{loc} {page:?} negative rect {:?}", a);
                        assert!(
                            a.rect.x + a.rect.w <= w as i32,
                            "{loc} {page:?} horizontal overflow {:?} in {w}x{h}",
                            a
                        );
                        if check_v_bounds {
                            assert!(
                                a.rect.y + a.rect.h <= h as i32,
                                "{loc} {page:?} vertical overflow {:?} in {w}x{h}",
                                a
                            );
                        }
                        for b in hm.targets.iter().skip(i + 1) {
                            assert!(
                                !rects_overlap(a.rect, b.rect),
                                "{loc} {page:?} overlapping targets: {:?} vs {:?}",
                                a.id,
                                b.id
                            );
                        }
                    }
                }
            }

            let mut rsurf = ShmSurface::new_offscreen(840, 600);
            let rst = ReplyUiState {
                app: "Chat",
                title: "Olena",
                msg_text: "See you soon!",
                field: &empty,
                note: Some("Phone Link is not running"),
                send_enabled: true,
                hover: None,
                pressed: None,
                caret_visible: false,
            };
            let rhm = render_reply(&mut rsurf, &mut te, &mut icons, &pal, 2.0, &rst);
            for (i, a) in rhm.targets.iter().enumerate() {
                assert!(
                    a.rect.x >= 0 && a.rect.y >= 0 && a.rect.x + a.rect.w <= 840 && a.rect.y + a.rect.h <= 600,
                    "{loc} reply out of bounds: {a:?}"
                );
                for b in rhm.targets.iter().skip(i + 1) {
                    assert!(!rects_overlap(a.rect, b.rect), "{loc} reply overlap: {:?} vs {:?}", a.id, b.id);
                }
            }
        }
        let _ = i18n::set_active_locale(prev_loc);
    }
}
