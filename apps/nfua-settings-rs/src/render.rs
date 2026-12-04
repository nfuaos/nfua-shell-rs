//! 1:1 pixel-perfect 200% HiDPI renderer for:
//! - NFUA Settings Home (centered 5-col stacked / side tile grid + search box)
//! - Category View (320px left nav pane + scrollable 680px content column + custom widgets)
//! - Classic Control Panel > System (`--classic-system` + NFUA Performance Index ELO Card)

use std::collections::HashSet;

use nfua_common_rs::modern_ui::{ModernPaletteId, ModernTokens};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme;
use nfua_common_rs::xcursor::CursorKind;

use crate::adv_display::{self, AdvancedDisplayInfo, Tone};
use crate::assets::{
    draw_arrow_icon, draw_chevron_down, draw_chevron_right, draw_gauge_icon,
    draw_monitor_icon, draw_radio_circle, draw_search_magnifier, draw_toggle_switch,
    draw_update_status_glyph, fill_circle, fill_radial_glow, fill_round_rect,
    fill_round_rect_hgrad, stroke_round_rect, SettingsAssets,
};
use crate::backends;
use crate::catalog::{
    self, CustomKind, ItemKind, NoteTone, PageItem, SearchHit, ACCENT_SWATCHES, CATEGORIES,
    COMMUNITY_LINKS, PATCH_NOTES_URL,
};
use crate::display_layout::Monitor;
use crate::sys_backends;
use crate::sysdata::{self, BenchElo, HardwareInfo, StorageDrive, UpdateSnapshot};

pub const FIRST_W: i32 = 1130;
pub const FIRST_H: i32 = 800;
pub const CLASSIC_W: i32 = 1090;
pub const CLASSIC_H: i32 = 600;
pub const NAV_W: i32 = 320;
pub const NFUA_CYAN: (u8, u8, u8) = (0x38, 0xbd, 0xf8);

#[derive(Debug, Clone)]
pub struct HitRect {
    pub id: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub cursor: CursorKind,
}

impl HitRect {
    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone)]
pub struct OpenDropdown {
    pub key: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub options: Vec<(String, String)>,
    pub current: String,
}

#[derive(Debug, Clone)]
pub struct SliderTrack {
    pub key: String,
    pub x: i32,
    pub w: i32,
    pub min: i64,
    pub max: i64,
    pub step: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    Home,
    Page(&'static str),
    ClassicSystem,
    MouseProperties(crate::mouseprops::MouseTab),
}

pub struct Palette {
    pub light: bool,
    pub bg: (u8, u8, u8),
    pub nav: (u8, u8, u8),
    pub hover: (u8, u8, u8),
    pub text: (u8, u8, u8),
    pub dim: (u8, u8, u8),
    pub accent: (u8, u8, u8),
    pub link: (u8, u8, u8),
    pub ok: (u8, u8, u8),
    pub err: (u8, u8, u8),
    pub warn: (u8, u8, u8),
    pub control: (u8, u8, u8),
    pub button_hover: (u8, u8, u8),
    pub field: (u8, u8, u8),
    pub field_border: (u8, u8, u8),
    pub field_hover: (u8, u8, u8),
    pub search_bg: (u8, u8, u8),
    pub search_glyph: (u8, u8, u8),
    pub popup: (u8, u8, u8),
    pub popup_border: (u8, u8, u8),
    pub popup_hover: (u8, u8, u8),
    pub scroll: (u8, u8, u8),
    pub scroll_handle: (u8, u8, u8),
    pub tile_border: (u8, u8, u8),
    pub groove: (u8, u8, u8),
    pub bar_bg: (u8, u8, u8),
    pub card: (u8, u8, u8),
}

impl Palette {
    pub fn for_mode(light: bool, accent_hex: &str) -> Self {
        let raw_accent = theme::hex_to_rgb(accent_hex).unwrap_or((0x00, 0x78, 0xd7));
        if light {
            let bg = (0xff, 0xff, 0xff);
            let accent = theme::ensure_visible_on_bg(raw_accent, bg, 3.5);
            Self {
                light: true,
                bg,
                nav: (0xf2, 0xf2, 0xf2),
                hover: (0xda, 0xda, 0xda),
                text: (0x00, 0x00, 0x00),
                dim: (0x5c, 0x5c, 0x5c),
                accent,
                link: (0x00, 0x63, 0xb1),
                ok: (0x0f, 0x7b, 0x0f),
                err: (0xc5, 0x0f, 0x1f),
                warn: (0x8a, 0x5a, 0x00),
                control: (0xcc, 0xcc, 0xcc),
                button_hover: (0x7a, 0x7a, 0x7a),
                field: (0xff, 0xff, 0xff),
                field_border: (0x7a, 0x7a, 0x7a),
                field_hover: (0x1f, 0x1f, 0x1f),
                search_bg: (0xff, 0xff, 0xff),
                search_glyph: (0x5c, 0x5c, 0x5c),
                popup: (0xf2, 0xf2, 0xf2),
                popup_border: (0xc6, 0xc6, 0xc6),
                popup_hover: (0xda, 0xda, 0xda),
                scroll: (0xf0, 0xf0, 0xf0),
                scroll_handle: (0xc2, 0xc2, 0xc2),
                tile_border: (0x99, 0x99, 0x99),
                groove: (0x8a, 0x8a, 0x8a),
                bar_bg: (0xe6, 0xe6, 0xe6),
                card: (0xf2, 0xf2, 0xf2),
            }
        } else {
            let bg = (0x00, 0x00, 0x00);
            let accent = theme::ensure_visible_on_bg(raw_accent, bg, 3.5);
            Self {
                light: false,
                bg,
                nav: (0x1f, 0x1f, 0x1f),
                hover: (0x2f, 0x2f, 0x2f),
                text: (0xff, 0xff, 0xff),
                dim: (0xa0, 0xa0, 0xa0),
                accent,
                link: (0x4c, 0xa6, 0xe8),
                ok: (0x6c, 0xcb, 0x5f),
                err: (0xff, 0x6b, 0x6b),
                warn: (0xff, 0xb9, 0x00),
                control: (0x33, 0x33, 0x33),
                button_hover: (0x85, 0x85, 0x85),
                field: (0x00, 0x00, 0x00),
                field_border: (0x8a, 0x8a, 0x8a),
                field_hover: (0xc8, 0xc8, 0xc8),
                search_bg: (0x1f, 0x1f, 0x1f),
                search_glyph: (0xc8, 0xc8, 0xc8),
                popup: (0x2b, 0x2b, 0x2b),
                popup_border: (0x55, 0x55, 0x55),
                popup_hover: (0x45, 0x45, 0x45),
                scroll: (0x17, 0x17, 0x17),
                scroll_handle: (0x4d, 0x4d, 0x4d),
                tile_border: (0x6b, 0x6b, 0x6b),
                groove: (0xa0, 0xa0, 0xa0),
                bar_bg: (0x3b, 0x3b, 0x3b),
                card: (0x1f, 0x1f, 0x1f),
            }
        }
    }
}

pub struct RenderView<'a> {
    pub mode: ViewMode,
    pub shell_light: bool,
    pub apps_light: bool,
    pub custom_colour_mode: bool,
    pub ui_style: theme::UiStyle,
    pub modern_palette: ModernPaletteId,
    pub accent_hex: &'a str,
    pub palette_target: &'a str,
    pub icon_style: &'a str,
    pub home_layout: &'a str,
    pub show_details: bool,
    pub search_text: &'a str,
    pub search_focused: bool,
    pub search_hits: &'a [SearchHit],
    pub search_sel: usize,
    pub hover_id: Option<&'a str>,
    pub scroll_y: i32,
    pub sidebar_scroll_y: i32,
    pub ensure_sidebar_active_visible: bool,
    pub dragging_scrollbar: bool,
    pub dragging_sidebar_scrollbar: bool,
    pub open_expanders: &'a HashSet<String>,
    pub show_update_history: bool,
    pub show_font_details: bool,
    pub status_banner: &'a str,
    pub open_dropdown: Option<&'a OpenDropdown>,
    pub focused_text_key: Option<&'a str>,
    pub focused_text_buf: &'a str,
    /// Ctrl+A selected the whole focused text field.
    pub focused_text_all: bool,
    /// Ctrl+A selected the whole search query.
    pub search_all: bool,
    pub hw: &'a HardwareInfo,
    pub bench: &'a BenchElo,
    pub drives: &'a [StorageDrive],
    pub randr_displays: &'a [String],
    pub adv_display: Option<&'a AdvancedDisplayInfo>,
    pub adv_loading: bool,
    pub adv_sel_output: Option<&'a str>,
    pub adv_sel_res: Option<(u32, u32)>,
    pub adv_sel_rate: Option<f64>,
    pub adv_mode_msg: &'a str,
    pub adv_sel_scales: &'a std::collections::HashMap<String, f64>,
    /// The active monitors when each can have a scale of its own, else empty.
    pub monitors: &'a [Monitor],
    /// Seconds left to answer "Keep these display settings?".
    pub display_secs: Option<u64>,
    pub updates: Option<&'a UpdateSnapshot>,
    pub update_auto: Option<&'a sys_backends::UpdateAutoState>,
    pub apps_cache: Option<&'a (usize, Vec<(String, String)>)>,
    pub mouse_state: Option<&'a sys_backends::MouseState>,
    pub brightness: Option<&'a sys_backends::BrightnessState>,
    pub gpu_power: Option<&'a sys_backends::GpuPowerLimitState>,
    pub gpu_pl_draft: Option<u32>,
    pub sound_state: Option<&'a sys_backends::SoundState>,
    pub vfx_state: Option<&'a sys_backends::VisualEffectsState>,
    pub a11y_kb_state: Option<&'a sys_backends::A11yKeyboardState>,
    pub battery_state: Option<&'a sys_backends::BatteryState>,
    pub mitigations: Option<&'a sys_backends::MitigationsState>,
    pub mit_draft: Option<bool>,
    pub mem_zram: Option<&'a sys_backends::MemoryZramState>,
    pub accounts_state: Option<&'a sys_backends::AccountsState>,
    pub timelang_state: Option<&'a sys_backends::TimeLangState>,
    pub default_apps: Option<&'a [sys_backends::DefaultAppRow]>,
    pub network_state: Option<&'a sys_backends::NetworkStatusState>,
    pub steam_shader: Option<&'a sys_backends::SteamShaderState>,
    pub gaming_status: Option<&'a sys_backends::GamingLiveStatus>,
    pub framepace: Option<&'a crate::framepace::State>,
    pub touchpad_state: Option<&'a sys_backends::TouchpadState>,
    pub bluetooth_state: Option<&'a sys_backends::BluetoothState>,
    pub notif_senders: Option<&'a sys_backends::NotifSendersState>,
    pub page_items: &'a [PageItem],
}

pub struct FrameLayout {
    pub hits: Vec<HitRect>,
    pub sliders: Vec<SliderTrack>,
    pub max_scroll: i32,
    pub scrollbar: Option<VScrollbar>,
    pub sidebar_max_scroll: i32,
    pub sidebar_scroll_applied: i32,
    pub sidebar_nav_w: i32,
    pub sidebar_scrollbar: Option<VScrollbar>,
}

/// Compute the minimal clamped scroll offset that ensures row `row_idx` is fully visible
/// inside a viewport of height `viewport_h`.
pub fn scroll_offset_to_show_row(
    current_scroll: i32,
    row_idx: usize,
    row_h: i32,
    viewport_h: i32,
    max_scroll: i32,
) -> i32 {
    let top = (row_idx as i32) * row_h;
    let bot = top + row_h;
    let mut s = current_scroll.clamp(0, max_scroll.max(0));
    if top < s {
        s = top;
    } else if bot > s + viewport_h {
        s = bot - viewport_h;
    }
    s.clamp(0, max_scroll.max(0))
}

pub(crate) fn sc(v: i32, scale: f32) -> i32 {
    ((v as f32) * scale).round() as i32
}

pub(crate) fn blend_rgb(fg: (u8, u8, u8), bg: (u8, u8, u8), alpha: f32) -> (u8, u8, u8) {
    let f = |a: u8, b: u8| -> u8 {
        (b as f32 + alpha * (a as f32 - b as f32))
            .round()
            .clamp(0.0, 255.0) as u8
    };
    (f(fg.0, bg.0), f(fg.1, bg.1), f(fg.2, bg.2))
}

fn darken_rgb(c: (u8, u8, u8), factor: f32) -> (u8, u8, u8) {
    (
        ((c.0 as f32) * factor).round().clamp(0.0, 255.0) as u8,
        ((c.1 as f32) * factor).round().clamp(0.0, 255.0) as u8,
        ((c.2 as f32) * factor).round().clamp(0.0, 255.0) as u8,
    )
}

pub(crate) fn wrap_lines(
    text: &mut TextEngine,
    s: &str,
    max_w: i32,
    px: f32,
    scale: f32,
    role: FontRole,
    max_lines: usize,
) -> Vec<String> {
    let mut lines = Vec::new();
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
            if lines.len() >= max_lines {
                return lines;
            }
            cur = word.to_string();
        }
    }
    if !cur.is_empty() && lines.len() < max_lines {
        lines.push(cur);
    }
    lines
}

pub fn render_frame(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    assets: &mut SettingsAssets,
    view: &RenderView<'_>,
    scale: f32,
) -> FrameLayout {
    let mut layout = match view.mode {
        ViewMode::ClassicSystem => render_classic_system(surf, text, assets, view, scale),
        ViewMode::Home => render_home(surf, text, assets, view, scale),
        ViewMode::Page(pid) => render_category_page(surf, text, assets, view, pid, scale),
        ViewMode::MouseProperties(_) => render_category_page(surf, text, assets, view, "mouse", scale),
    };
    if let Some(secs) = view.display_secs {
        draw_display_question(surf, text, &mut layout.hits, view, secs, scale);
    }
    layout
}

/// "Keep these display settings?" over the whole window. It takes every click.
fn draw_display_question(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    view: &RenderView<'_>,
    secs: u64,
    scale: f32,
) {
    let s = |v: i32| sc(v, scale);
    let pal = Palette::for_mode(view.apps_light, view.accent_hex);
    let at = AdvTheme::from_view(&pal, view, scale);
    let (pw, ph) = (surf.width() as i32, surf.height() as i32);
    hits.clear();
    hits.push(HitRect { id: "display:question".into(), x: 0, y: 0, w: pw, h: ph, cursor: CursorKind::Arrow });
    let (w, h) = (s(430).min(pw - s(16)), s(150));
    let (x, y) = ((pw - w) / 2, ((ph - h) / 2).max(0));
    draw_styled_card(surf, &at, x, y, w, h, pal.popup, pal.accent);
    let (ix, right) = (x + s(20), x + w - s(20));
    let (a, _, lh) = text.line_metrics(18.0, scale, FontRole::UiRegular);
    surf.draw_text(text, ix, y + s(18) + a, right, "Keep these display settings?", 18.0, scale, FontRole::UiRegular, pal.text);
    let left = format!("Going back to the previous settings in {secs} second{}.", if secs == 1 { "" } else { "s" });
    let (a2, _, _) = text.line_metrics(13.5, scale, FontRole::UiRegular);
    surf.draw_text(text, ix, y + s(18) + lh + s(8) + a2, right, &left, 13.5, scale, FontRole::UiRegular, pal.dim);
    let (bw, bh) = ((right - ix - s(10)) / 2, s(32));
    let by = y + h - bh - s(18);
    draw_styled_btn(surf, text, hits, &at, "display:keep", "Keep changes", ix, by, bw, bh, false, true, view.hover_id, scale);
    draw_styled_btn(surf, text, hits, &at, "display:revert", "Revert", ix + bw + s(10), by, bw, bh, true, true, view.hover_id, scale);
}

// ===========================================================================
// 1. SETTINGS HOME (1:1 app.py:SettingsWindow.home + TileGrid)
// ===========================================================================

fn render_home(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    assets: &mut SettingsAssets,
    view: &RenderView<'_>,
    scale: f32,
) -> FrameLayout {
    let pal = Palette::for_mode(view.apps_light, view.accent_hex);
    let s = |v: i32| sc(v, scale);
    let pw = surf.width() as i32;
    let ph = surf.height() as i32;

    surf.clear(pal.bg);
    let mut hits = Vec::new();

    // "Settings" centered title at y = 34 logical
    let title = "Settings";
    let tw = text.measure_width(title, 28.0, scale, FontRole::UiRegular);
    let (ta, _, th) = text.line_metrics(28.0, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        (pw - tw) / 2,
        s(34) + ta,
        pw - s(16),
        title,
        28.0,
        scale,
        FontRole::UiRegular,
        pal.text,
    );

    // Search box (380 x 36 logical, centered, 22px below title)
    let sb_w = s(380).min(pw - s(40));
    let sb_h = s(36);
    let sb_x = (pw - sb_w) / 2;
    let sb_y = s(34) + th + s(22);
    draw_search_box(surf, text, &mut hits, &pal, sb_x, sb_y, sb_w, sb_h, view, scale, "Find a setting");

    // TileGrid (40px below search box)
    let grid_top = sb_y + sb_h + s(40);
    let stacked = view.home_layout != "side";
    let (tile_w, tile_h, gx, gy, margin) = if stacked {
        (s(212), s(146), s(12), s(14), s(10))
    } else {
        (s(250), s(84), s(14), s(14), s(40))
    };

    let cols = (((pw - margin + gx) / (tile_w + gx).max(1)).clamp(1, 5)).min(CATEGORIES.len() as i32);
    let total_w = cols * tile_w + (cols - 1) * gx;
    let x0 = ((pw - total_w) / 2).max(s(8));

    let rows = ((CATEGORIES.len() as i32) + cols - 1) / cols;
    let content_h = grid_top + rows * (tile_h + gy) + s(24);
    let max_scroll = (content_h - ph).max(0);
    let scroll_y = view.scroll_y.clamp(0, max_scroll);

    for (i, cat) in CATEGORIES.iter().enumerate() {
        let r = (i as i32) / cols;
        let c = (i as i32) % cols;
        let tx = x0 + c * (tile_w + gx);
        let ty = grid_top + r * (tile_h + gy) - scroll_y;
        if ty + tile_h < grid_top - s(20) || ty > ph {
            continue;
        }
        let hit_id = format!("cat:{}", cat.id);
        let hovered = view.hover_id == Some(hit_id.as_str());
        if hovered {
            surf.stroke_rect(tx + 1, ty + 1, tile_w - 2, tile_h - 2, s(2).max(2), pal.tile_border);
        }

        if stacked {
            // Exact stacked layout: 64px icon centered at y+8, title at y+77, 2-line desc (170px) at y+100
            let ico_px = s(64);
            let ix = tx + (tile_w - ico_px) / 2;
            let iy = ty + s(8);
            assets.blit_settings_icon(surf, ix, iy, view.icon_style, cat.icon, ico_px as u32, pal.accent);

            let (a1, _, _) = text.line_metrics(15.0, scale, FontRole::UiRegular);
            let cw = text.measure_width(cat.title, 15.0, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                tx + (tile_w - cw) / 2,
                ty + s(8 + 69) + a1,
                tx + tile_w - s(4),
                cat.title,
                15.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );

            let (a2, _, lh2) = text.line_metrics(12.0, scale, FontRole::UiRegular);
            let desc_lines = wrap_lines(text, cat.desc, s(170), 12.0, scale, FontRole::UiRegular, 2);
            let mut dy = ty + s(8 + 69 + 23);
            for dl in &desc_lines {
                let dw = text.measure_width(dl, 12.0, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    tx + (tile_w - dw) / 2,
                    dy + a2,
                    tx + tile_w - s(4),
                    dl,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.dim,
                );
                dy += lh2 + s(1);
            }
        } else {
            // Side layout: 48px icon at left (12, 10), title + desc right
            let ico_px = s(48);
            assets.blit_settings_icon(surf, tx + s(12), ty + s(12), view.icon_style, cat.icon, ico_px as u32, pal.accent);
            let rx = tx + s(12 + 48 + 14);
            let rw = tile_w - s(12 + 48 + 14 + 8);
            let (a1, _, lh1) = text.line_metrics(15.0, scale, FontRole::UiRegular);
            surf.draw_text(text, rx, ty + s(12) + a1, tx + tile_w - s(8), cat.title, 15.0, scale, FontRole::UiRegular, pal.text);
            let (a2, _, lh2) = text.line_metrics(12.0, scale, FontRole::UiRegular);
            let desc_lines = wrap_lines(text, cat.desc, rw, 12.0, scale, FontRole::UiRegular, 2);
            let mut dy = ty + s(14) + lh1;
            for dl in &desc_lines {
                surf.draw_text(text, rx, dy + a2, tx + tile_w - s(8), dl, 12.0, scale, FontRole::UiRegular, pal.dim);
                dy += lh2;
            }
        }

        hits.push(HitRect {
            id: hit_id,
            x: tx,
            y: ty,
            w: tile_w,
            h: tile_h,
            cursor: CursorKind::Pointer,
        });
    }

    let min_hit_w = s(14).max(14);
    let scrollbar = if max_scroll > 0 {
        let sb_w = s(12);
        let sb_x = pw - sb_w;
        if let Some(sb) = VScrollbar::compute(sb_x, 0, sb_w, ph, ph, content_h, scroll_y, s(28), min_hit_w) {
            surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll);
            let sb_hov = view.dragging_scrollbar
                || matches!(view.hover_id, Some("scrollbar:thumb" | "scrollbar:track"));
            let thumb_col = if sb_hov { pal.button_hover } else { pal.scroll_handle };
            surf.fill_rect(sb.track_x + 1, sb.thumb_y, sb.track_w - 2, sb.thumb_h, thumb_col);
            hits.push(HitRect {
                id: "scrollbar:track".into(),
                x: sb.hit_x,
                y: sb.track_y,
                w: sb.hit_w,
                h: sb.track_h,
                cursor: CursorKind::Pointer,
            });
            hits.push(HitRect {
                id: "scrollbar:thumb".into(),
                x: sb.hit_x,
                y: sb.thumb_y,
                w: sb.hit_w,
                h: sb.thumb_h,
                cursor: CursorKind::Pointer,
            });
            Some(sb)
        } else {
            None
        }
    } else {
        None
    };

    // Floating search results overlay if search query is active
    if !view.search_text.trim().is_empty() {
        draw_search_results(surf, text, &mut hits, &pal, sb_x, sb_y + sb_h + s(2), sb_w.max(s(420)), view, scale);
    }

    FrameLayout {
        hits,
        sliders: Vec::new(),
        max_scroll,
        scrollbar,
        sidebar_max_scroll: 0,
        sidebar_scroll_applied: 0,
        sidebar_nav_w: 0,
        sidebar_scrollbar: None,
    }
}

/// Width of the left navigation pane: the full `NAV_W` while the content column still gets
/// its 260 px minimum; on narrower windows the pane gives way (down to 180 px) so page
/// text is not cut off at the right edge.
pub fn responsive_nav_w(pw: i32, scale: f32) -> i32 {
    let full = sc(NAV_W, scale);
    let content_min = sc(260 + 48, scale);
    if pw >= full + content_min {
        full
    } else {
        (pw - content_min).clamp(sc(180, scale), full)
    }
}

/// Most lines a status toast shows before it ends with "…".
pub const TOAST_MAX_LINES: usize = 3;

/// Wrap a status message at word boundaries into at most `max_lines` lines of at most `max_w`.
///
/// Words never break in the middle unless one alone is wider than the line (a long path). Only a
/// message that still does not fit gets "…", after the last whole word that fits.
pub fn wrap_toast_text(
    measure: &mut dyn FnMut(&str) -> i32,
    msg: &str,
    max_w: i32,
    max_lines: usize,
) -> Vec<String> {
    let max_lines = max_lines.max(1);
    let max_w = max_w.max(1);
    // Words, with any single word wider than a line split into line-sized pieces.
    let mut words: Vec<String> = Vec::new();
    for word in msg.split_whitespace() {
        if measure(word) <= max_w {
            words.push(word.to_string());
            continue;
        }
        let mut piece = String::new();
        for ch in word.chars() {
            piece.push(ch);
            if measure(&piece) > max_w && piece.chars().count() > 1 {
                piece.pop();
                words.push(std::mem::take(&mut piece));
                piece.push(ch);
            }
        }
        if !piece.is_empty() {
            words.push(piece);
        }
    }
    let mut lines: Vec<Vec<String>> = Vec::new();
    for word in words {
        match lines.last_mut() {
            Some(line) if measure(&format!("{} {word}", line.join(" "))) <= max_w => line.push(word),
            _ => lines.push(vec![word]),
        }
    }
    let overflow = lines.len() > max_lines;
    lines.truncate(max_lines);
    let mut out: Vec<String> = lines.iter().map(|l| l.join(" ")).collect();
    if overflow {
        if let Some(last) = lines.last_mut() {
            let mut cut = loop {
                let cand = format!("{}…", last.join(" "));
                if measure(&cand) <= max_w || last.len() <= 1 {
                    break cand;
                }
                last.pop();
            };
            // A single piece that cannot take the "…" too: drop characters instead.
            while measure(&cut) > max_w && cut.chars().count() > 1 {
                cut.pop();
                cut.pop();
                cut.push('…');
            }
            *out.last_mut().unwrap() = cut;
        }
    }
    out
}

/// Lines and height of the pinned status toast at the bottom of the content pane.
pub struct ToastLayout {
    pub lines: Vec<String>,
    pub h: i32,
}

const TOAST_PX: f32 = 13.0;
const TOAST_CLOSE_W: i32 = 28;

/// Lay out a status toast `toast_w` wide inside a pane `pane_h` high: up to
/// [`TOAST_MAX_LINES`] lines, never taller than about 40 % of the pane.
pub fn status_toast_layout(text: &mut TextEngine, msg: &str, toast_w: i32, pane_h: i32, scale: f32) -> ToastLayout {
    let s = |v: i32| sc(v, scale);
    let (_, _, lh) = text.line_metrics(TOAST_PX, scale, FontRole::UiRegular);
    let (pad, gap) = (s(10), s(3));
    let fit = ((pane_h * 2 / 5 - 2 * pad + gap) / (lh + gap).max(1)).max(1) as usize;
    let text_w = toast_w - s(14) - s(TOAST_CLOSE_W) - s(10);
    let mut measure = |t: &str| text.measure_width(t, TOAST_PX, scale, FontRole::UiRegular);
    let lines = wrap_toast_text(&mut measure, msg, text_w, fit.min(TOAST_MAX_LINES));
    let n = lines.len().max(1) as i32;
    ToastLayout { lines, h: 2 * pad + n * lh + (n - 1) * gap }
}

/// Whether a status message reports a failure (drawn with the error stripe).
pub fn status_is_error(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    ["could not", "couldn't", "failed", "not saved", "error", "invalid", "refused", "not a valid"]
        .iter()
        .any(|k| m.contains(k))
}

#[allow(clippy::too_many_arguments)]
fn draw_status_toast(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    pal: &Palette,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    msg: &str,
    lines: &[String],
    scale: f32,
) {
    let s = |v: i32| sc(v, scale);
    let stripe = if status_is_error(msg) { pal.err } else { pal.ok };
    surf.fill_rect(x, y, w, h, pal.popup);
    surf.stroke_rect(x, y, w, h, s(1).max(1), pal.popup_border);
    surf.fill_rect(x, y, s(4).max(3), h, stripe);
    let (a, _, lh) = text.line_metrics(TOAST_PX, scale, FontRole::UiRegular);
    let close_w = s(TOAST_CLOSE_W);
    let (pad, gap) = (s(10), s(3));
    let right = x + w - close_w - s(4);
    for (i, line) in lines.iter().enumerate() {
        let ly = y + pad + i as i32 * (lh + gap);
        surf.draw_text(text, x + s(14), ly + a, right, line, TOAST_PX, scale, FontRole::UiRegular, pal.text);
    }
    // Small "x" to dismiss, level with the first line (the middle of a one-line toast).
    let cx = x + w - close_w / 2 - s(4);
    let cy = y + pad + lh / 2;
    let r = s(4);
    for i in -r..=r {
        surf.fill_rect(cx + i, cy + i, s(1).max(2), s(1).max(2), pal.dim);
        surf.fill_rect(cx + i, cy - i, s(1).max(2), s(1).max(2), pal.dim);
    }
    hits.push(HitRect { id: "toast:dismiss".into(), x, y, w, h, cursor: CursorKind::Pointer });
}

fn draw_search_box(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    pal: &Palette,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    view: &RenderView<'_>,
    scale: f32,
    placeholder: &str,
) {
    let s = |v: i32| sc(v, scale);
    let fill = if view.search_focused { pal.field } else { pal.search_bg };
    let border = if view.search_focused {
        pal.accent
    } else if view.hover_id == Some("search") {
        pal.field_hover
    } else {
        pal.field_border
    };
    let bw = if view.search_focused { s(2).max(2) } else { s(1).max(1) };
    surf.fill_rect(x, y, w, h, fill);
    surf.stroke_rect(x, y, w, h, bw, border);

    let (a, _, lh) = text.line_metrics(14.5, scale, FontRole::UiRegular);
    let shown = if view.search_text.is_empty() {
        placeholder
    } else {
        view.search_text
    };
    let mut ink = if view.search_text.is_empty() { pal.dim } else { pal.text };
    let text_x = x + s(10);
    let text_y = y + (h - lh) / 2 + a;
    let all_sel = view.search_focused && view.search_all && !view.search_text.is_empty();
    if all_sel {
        let tw = text.measure_width(view.search_text, 14.5, scale, FontRole::UiRegular);
        surf.fill_rect(text_x - s(1), y + s(6), (tw + s(2)).min(w - s(44)), h - s(12), pal.accent);
        ink = (0xff, 0xff, 0xff);
    }
    surf.draw_text(text, text_x, text_y, x + w - s(34), shown, 14.5, scale, FontRole::UiRegular, ink);

    if view.search_focused && !all_sel {
        let cur_w = if view.search_text.is_empty() {
            0
        } else {
            text.measure_width(view.search_text, 14.5, scale, FontRole::UiRegular)
        };
        let cx = (text_x + cur_w + s(1)).min(x + w - s(34));
        surf.fill_rect(cx, y + s(7), s(1).max(2), h - s(14), pal.text);
    }

    draw_search_magnifier(surf, x + w - s(18), y + h / 2, s(15), pal.search_glyph);

    hits.push(HitRect {
        id: "search".into(),
        x,
        y,
        w,
        h,
        cursor: CursorKind::Text,
    });
}

#[allow(clippy::too_many_arguments)]
fn draw_search_results(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    pal: &Palette,
    x: i32,
    y: i32,
    w: i32,
    view: &RenderView<'_>,
    scale: f32,
) {
    let s = |v: i32| sc(v, scale);
    let row_h = s(34);
    let count = view.search_hits.len().clamp(1, 10);
    let h = (count as i32) * row_h + s(4);
    surf.fill_rect(x, y, w, h, pal.popup);
    surf.stroke_rect(x, y, w, h, s(1).max(1), pal.popup_border);

    let (a, _, lh) = text.line_metrics(13.5, scale, FontRole::UiRegular);
    if view.search_hits.is_empty() {
        let msg = format!("No results for {}", view.search_text.trim());
        surf.draw_text(text, x + s(12), y + s(2) + (row_h - lh) / 2 + a, x + w - s(10), &msg, 13.5, scale, FontRole::UiRegular, pal.dim);
        return;
    }
    for (i, hit) in view.search_hits.iter().take(10).enumerate() {
        let ry = y + s(2) + (i as i32) * row_h;
        let hid = format!("search_hit:{i}");
        let sel = i == view.search_sel || view.hover_id == Some(hid.as_str());
        if sel {
            surf.fill_rect(x + 1, ry, w - 2, row_h, pal.popup_hover);
        }
        let el = text.elide_right(&hit.display, w - s(24), 13.5, scale, FontRole::UiRegular);
        surf.draw_text(text, x + s(12), ry + (row_h - lh) / 2 + a, x + w - s(10), &el, 13.5, scale, FontRole::UiRegular, pal.text);
        hits.push(HitRect {
            id: hid,
            x,
            y: ry,
            w,
            h: row_h,
            cursor: CursorKind::Pointer,
        });
    }
}

// ===========================================================================
// 2. CATEGORY VIEW (320px Nav Pane + 680px Scrollable Content)
// ===========================================================================

fn render_category_page(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    assets: &mut SettingsAssets,
    view: &RenderView<'_>,
    page_id: &'static str,
    scale: f32,
) -> FrameLayout {
    let pal = Palette::for_mode(view.apps_light, view.accent_hex);
    let s = |v: i32| sc(v, scale);
    let pw = surf.width() as i32;
    let ph = surf.height() as i32;
    let nav_w = responsive_nav_w(pw, scale);

    surf.clear(pal.bg);
    let mut hits = Vec::new();
    let mut sliders = Vec::new();

    // ---- Content Pane (rendered first so scroll never bleeds over left nav) ----
    let content_x = nav_w + s(24);
    let content_w = (pw - nav_w - s(48)).min(s(680)).max(s(260));
    let mut y = s(34) - view.scroll_y;

    let page_def = catalog::find_page(page_id).unwrap_or(&catalog::PAGES[0]);
    let cat_def = catalog::find_category(page_def.cat_id).unwrap_or(&CATEGORIES[0]);

    // Page Title (28px Regular)
    let (ta, _, th) = text.line_metrics(28.0, scale, FontRole::UiRegular);
    if y + th > 0 && y < ph {
        surf.draw_text(text, content_x, y + ta, content_x + content_w, page_def.title, 28.0, scale, FontRole::UiRegular, pal.text);
    }
    y += th + s(16);

    for item in view.page_items {
        if let Some(parent_exp) = item.under {
            if !view.open_expanders.contains(parent_exp) {
                continue;
            }
        }
        y = render_page_item(
            surf,
            text,
            assets,
            &mut hits,
            &mut sliders,
            &pal,
            view,
            item,
            content_x,
            y,
            content_w,
            ph,
            scale,
        );
    }

    // Status message: a toast pinned to the bottom of the visible pane (drawn after the
    // scrollbar below), so it is seen on long pages too. Reserve room so the last row can
    // still scroll clear of it.
    // Lines are wrapped for the narrower width (with a scrollbar), so the reserved height holds.
    let toast_x = nav_w + s(12);
    let toast_w = |sb_w: i32| (content_w + s(24)).min(pw - toast_x - sb_w - s(12)).max(s(120));
    let toast = (!view.status_banner.is_empty())
        .then(|| status_toast_layout(text, view.status_banner, toast_w(s(12)), ph, scale));
    let toast_h = toast.as_ref().map_or(0, |t| t.h);
    if toast_h > 0 {
        y += toast_h + s(12);
    }

    let total_content_h = (y + view.scroll_y) + s(32);
    let max_scroll = (total_content_h - ph).max(0);

    // Thin vertical scrollbar when content overflows (draggable thumb + clickable track)
    let min_hit_w = s(14).max(14);
    let scrollbar = if max_scroll > 0 {
        let sb_w = s(12);
        let sb_x = pw - sb_w;
        if let Some(sb) = VScrollbar::compute(sb_x, 0, sb_w, ph, ph, total_content_h, view.scroll_y, s(28), min_hit_w) {
            surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, pal.scroll);
            let sb_hov = view.dragging_scrollbar
                || matches!(view.hover_id, Some("scrollbar:thumb" | "scrollbar:track"));
            let thumb_col = if sb_hov { pal.button_hover } else { pal.scroll_handle };
            surf.fill_rect(sb.track_x + 1, sb.thumb_y, sb.track_w - 2, sb.thumb_h, thumb_col);
            hits.push(HitRect {
                id: "scrollbar:track".into(),
                x: sb.hit_x,
                y: sb.track_y,
                w: sb.hit_w,
                h: sb.track_h,
                cursor: CursorKind::Pointer,
            });
            hits.push(HitRect {
                id: "scrollbar:thumb".into(),
                x: sb.hit_x,
                y: sb.thumb_y,
                w: sb.hit_w,
                h: sb.thumb_h,
                cursor: CursorKind::Pointer,
            });
            Some(sb)
        } else {
            None
        }
    } else {
        None
    };

    if let Some(t) = &toast {
        let tw = toast_w(if scrollbar.is_some() { s(12) } else { 0 });
        let ty = (ph - t.h - s(12)).max(0);
        draw_status_toast(surf, text, &mut hits, &pal, toast_x, ty, tw, t.h, view.status_banner, &t.lines, scale);
    }

    // ---- Left Navigation Pane (320px logical, scrollable sub-page list) ----
    surf.fill_rect(0, 0, nav_w, ph, pal.nav);

    let back_h = s(32);
    let home_y = back_h + s(10);
    let home_h = s(44);
    let sb_x = s(16);
    let sb_y = home_y + home_h + s(6);
    let sb_w = nav_w - s(32);
    let sb_h = s(36);
    let ct_y = sb_y + sb_h + s(22);
    let (ca, _, clh) = text.line_metrics(15.0, scale, FontRole::UiBold);

    // Scrollable sub-pages viewport below Category Title
    let list_top = ct_y + clh + s(12);
    let list_bot = (ph - s(4)).max(list_top);
    let list_h = (list_bot - list_top).max(1);
    let row_h = s(40);
    let ico_px = s(20);
    let (ra, _, rlh) = text.line_metrics(14.0, scale, FontRole::UiRegular);

    let cat_pages = catalog::pages_in_category(cat_def.id);
    let total_list_h = (cat_pages.len() as i32) * row_h;
    let sidebar_max_scroll = (total_list_h - list_h).max(0);
    let active_idx = cat_pages.iter().position(|p| p.id == page_def.id);
    let sb_scroll = if view.ensure_sidebar_active_visible {
        if let Some(ai) = active_idx {
            scroll_offset_to_show_row(view.sidebar_scroll_y, ai, row_h, list_h, sidebar_max_scroll)
        } else {
            view.sidebar_scroll_y.clamp(0, sidebar_max_scroll)
        }
    } else {
        view.sidebar_scroll_y.clamp(0, sidebar_max_scroll)
    };
    let sidebar_scrollbar = if sidebar_max_scroll > 0 && list_h > s(24) {
        let track_w = s(8).max(6);
        let track_x = nav_w - track_w;
        VScrollbar::compute(
            track_x,
            list_top,
            track_w,
            list_h,
            list_h,
            total_list_h,
            sb_scroll,
            s(24),
            min_hit_w,
        )
    } else {
        None
    };
    let row_hit_w = sidebar_scrollbar.map(|sb| sb.hit_x).unwrap_or(nav_w);
    let sb_pad_r = if sidebar_scrollbar.is_some() { s(16) } else { s(8) };

    // Draw scrollable sub-page rows first (clipped cleanly by redrawing fixed top/bottom chrome over them)
    let mut ny = list_top - sb_scroll;
    for p in &cat_pages {
        if ny + row_h > list_top && ny < list_bot {
            let hid = format!("page:{}", p.id);
            let selected = p.id == page_def.id;
            let hovered = view.hover_id == Some(hid.as_str());
            let vis_y0 = ny.max(list_top);
            let vis_y1 = (ny + row_h).min(list_bot);
            let vis_h = (vis_y1 - vis_y0).max(0);
            if hovered && vis_h > 0 {
                surf.fill_rect(0, vis_y0, nav_w, vis_h, pal.hover);
            }
            if selected {
                let bar_y0 = (ny + s(8)).max(list_top);
                let bar_y1 = (ny + row_h - s(8)).min(list_bot);
                if bar_y1 > bar_y0 {
                    surf.fill_rect(0, bar_y0, s(4).max(3), bar_y1 - bar_y0, pal.accent);
                }
            }
            let ico_y = ny + (row_h - ico_px) / 2;
            if ico_y >= list_top - s(4) && ico_y + ico_px <= list_bot + s(4) {
                assets.blit_settings_icon(
                    surf,
                    s(16),
                    ico_y,
                    view.icon_style,
                    p.icon,
                    ico_px as u32,
                    pal.accent,
                );
            }
            let el = text.elide_right(p.title, nav_w - s(56) - sb_pad_r, 14.0, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                s(52),
                ny + (row_h - rlh) / 2 + ra,
                nav_w - sb_pad_r,
                &el,
                14.0,
                scale,
                FontRole::UiRegular,
                pal.text,
            );
            if vis_h > 0 {
                hits.push(HitRect {
                    id: hid,
                    x: 0,
                    y: vis_y0,
                    w: row_hit_w,
                    h: vis_h,
                    cursor: CursorKind::Pointer,
                });
            }
        }
        ny += row_h;
    }

    // Sidebar scrollbar when items exceed sidebar height (draggable thumb + track click-jump)
    if let Some(ssb) = sidebar_scrollbar {
        let ssb_hov = view.dragging_sidebar_scrollbar
            || matches!(
                view.hover_id,
                Some("sidebar_scrollbar:thumb" | "sidebar_scrollbar:track")
            );
        let vis_w = if ssb_hov { s(7).max(6) } else { s(5).max(4) };
        let vis_x = nav_w - vis_w - s(2);
        let thumb_col = if ssb_hov { pal.button_hover } else { pal.scroll_handle };
        surf.fill_rect(vis_x, ssb.track_y, vis_w, ssb.track_h, pal.scroll);
        surf.fill_rect(vis_x, ssb.thumb_y, vis_w, ssb.thumb_h, thumb_col);
        hits.push(HitRect {
            id: "sidebar_scrollbar:track".into(),
            x: ssb.hit_x,
            y: ssb.track_y,
            w: ssb.hit_w,
            h: ssb.track_h,
            cursor: CursorKind::Pointer,
        });
        hits.push(HitRect {
            id: "sidebar_scrollbar:thumb".into(),
            x: ssb.hit_x,
            y: ssb.thumb_y,
            w: ssb.hit_w,
            h: ssb.thumb_h,
            cursor: CursorKind::Pointer,
        });
    }

    // Repaint fixed sidebar header & bottom lip cleanly so partially scrolled rows never bleed
    surf.fill_rect(0, 0, nav_w, list_top, pal.nav);
    if ph > list_bot {
        surf.fill_rect(0, list_bot, nav_w, ph - list_bot, pal.nav);
    }

    // Back row (32px)
    if view.hover_id == Some("nav:back") {
        surf.fill_rect(0, 0, nav_w, back_h, pal.hover);
    }
    if !assets.blit_settings_icon(surf, s(16), (back_h - s(16)) / 2, view.icon_style, "ui-back", s(16) as u32, pal.text) {
        draw_arrow_icon(surf, s(24), back_h / 2, s(14), 0, pal.text);
    }
    let (ba, _, blh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    surf.draw_text(text, s(52), (back_h - blh) / 2 + ba, nav_w - s(8), "Settings", 12.0, scale, FontRole::UiRegular, pal.text);
    hits.push(HitRect { id: "nav:back".into(), x: 0, y: 0, w: nav_w, h: back_h, cursor: CursorKind::Pointer });

    // Home row (44px, 10px below Back)
    if view.hover_id == Some("nav:home") {
        surf.fill_rect(0, home_y, nav_w, home_h, pal.hover);
    }
    assets.blit_settings_icon(surf, s(16), home_y + (home_h - s(20)) / 2, view.icon_style, "ui-home", s(20) as u32, pal.accent);
    let (ha, _, hlh) = text.line_metrics(14.0, scale, FontRole::UiRegular);
    surf.draw_text(text, s(52), home_y + (home_h - hlh) / 2 + ha, nav_w - s(8), "Home", 14.0, scale, FontRole::UiRegular, pal.text);
    hits.push(HitRect { id: "nav:home".into(), x: 0, y: home_y, w: nav_w, h: home_h, cursor: CursorKind::Pointer });

    // Nav search box (6px below Home, 16px L/R margin)
    draw_search_box(surf, text, &mut hits, &pal, sb_x, sb_y, sb_w, sb_h, view, scale, "Find a setting");

    // Category Title (22px below SearchBox, 15px Bold)
    surf.draw_text(text, s(16), ct_y + ca, nav_w - s(12), cat_def.title, 15.0, scale, FontRole::UiBold, pal.text);

    // Floating dropdown popup if open (rendered on top!)
    if let Some(dd) = view.open_dropdown {
        draw_dropdown_popup(surf, text, &mut hits, &pal, dd, view.hover_id, scale);
    }

    // Floating search results overlay if search query active (rendered on top!)
    if !view.search_text.trim().is_empty() {
        draw_search_results(surf, text, &mut hits, &pal, sb_x, sb_y + sb_h + s(2), s(420), view, scale);
    }

    FrameLayout {
        hits,
        sliders,
        max_scroll,
        scrollbar,
        sidebar_max_scroll,
        sidebar_scroll_applied: sb_scroll,
        sidebar_nav_w: nav_w,
        sidebar_scrollbar,
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_dropdown_popup(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    pal: &Palette,
    dd: &OpenDropdown,
    hover_id: Option<&str>,
    scale: f32,
) {
    let s = |v: i32| sc(v, scale);
    let ph = surf.height() as i32;
    let row_h = s(32);
    let h = (dd.options.len() as i32) * row_h + s(4);
    let y = if dd.y + h > ph - s(8) {
        (dd.y - h - s(34)).max(s(8))
    } else {
        dd.y
    };
    surf.fill_rect(dd.x, y, dd.w, h, pal.popup);
    surf.stroke_rect(dd.x, y, dd.w, h, s(1).max(1), pal.popup_border);
    let (a, _, lh) = text.line_metrics(14.0, scale, FontRole::UiRegular);
    for (i, (val, lbl)) in dd.options.iter().enumerate() {
        let ry = y + s(2) + (i as i32) * row_h;
        let hid = format!("dd_pick:{}:{val}", dd.key);
        let is_cur = *val == dd.current;
        let is_hov = hover_id == Some(hid.as_str());
        if is_cur {
            surf.fill_rect(dd.x + 1, ry, dd.w - 2, row_h, pal.accent);
        } else if is_hov {
            surf.fill_rect(dd.x + 1, ry, dd.w - 2, row_h, pal.popup_hover);
        }
        let ink = if is_cur { theme::contrast_ink(pal.accent) } else { pal.text };
        let el = text.elide_right(lbl, dd.w - s(20), 14.0, scale, FontRole::UiRegular);
        surf.draw_text(text, dd.x + s(10), ry + (row_h - lh) / 2 + a, dd.x + dd.w - s(8), &el, 14.0, scale, FontRole::UiRegular, ink);
        hits.push(HitRect {
            id: hid,
            x: dd.x,
            y: ry,
            w: dd.w,
            h: row_h,
            cursor: CursorKind::Pointer,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn render_page_item(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    assets: &mut SettingsAssets,
    hits: &mut Vec<HitRect>,
    sliders: &mut Vec<SliderTrack>,
    pal: &Palette,
    view: &RenderView<'_>,
    item: &PageItem,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
    scale: f32,
) -> i32 {
    let s = |v: i32| sc(v, scale);
    let vis = |yy: i32, hh: i32| yy + hh > 0 && yy < ph;

    match &item.kind {
        ItemKind::Header { desc } => {
            y += s(18);
            let (a, _, lh) = text.line_metrics(20.0, scale, FontRole::UiRegular);
            if vis(y, lh) {
                surf.draw_text(text, x, y + a, x + w, item.label, 20.0, scale, FontRole::UiRegular, pal.text);
            }
            y += lh + s(4);
            if !desc.is_empty() {
                y = draw_wrapped_dim(surf, text, x, y, w, ph, desc, 13.0, pal.dim, scale);
            }
            y + s(6)
        }
        ItemKind::Note { tone } => {
            let col = if *tone == NoteTone::Warn { pal.warn } else { pal.dim };
            y = draw_wrapped_dim(surf, text, x, y + s(4), w, ph, item.label, 13.0, col, scale);
            y + s(6)
        }
        ItemKind::Expander { desc } => {
            y += s(14);
            let open = view.open_expanders.contains(item.key);
            let prefix = if open { "▾  " } else { "▸  " };
            let txt = format!("{prefix}{}", item.label);
            let (a, _, lh) = text.line_metrics(18.0, scale, FontRole::UiRegular);
            let hid = format!("exp:{}", item.key);
            if vis(y, lh + s(8)) {
                surf.draw_text(text, x, y + a, x + w, &txt, 18.0, scale, FontRole::UiRegular, pal.text);
                hits.push(HitRect { id: hid, x, y, w: w.min(s(360)), h: lh + s(8), cursor: CursorKind::Pointer });
            }
            y += lh + s(6);
            if !desc.is_empty() {
                y = draw_wrapped_dim(surf, text, x, y, w, ph, desc, 13.0, pal.dim, scale);
            }
            y + s(4)
        }
        ItemKind::Toggle { binding } => {
            y += s(8);
            let (la, _, llh) = text.line_metrics(15.0, scale, FontRole::UiRegular);
            if vis(y, llh) {
                surf.draw_text(text, x, y + la, x + w, item.label, 15.0, scale, FontRole::UiRegular, pal.text);
            }
            y += llh + s(6);
            let on = binding.read_bool();
            let sw_w = s(44);
            let sw_h = s(20);
            let hid = format!("toggle:{}", item.key);
            if vis(y, sw_h + s(4)) {
                draw_toggle_switch(surf, x, y, scale, on, true, pal.accent, pal.text, pal.light);
                let (sa, _, slh) = text.line_metrics(14.5, scale, FontRole::UiRegular);
                surf.draw_text(text, x + sw_w + s(12), y + (sw_h - slh) / 2 + sa, x + w, if on { "On" } else { "Off" }, 14.5, scale, FontRole::UiRegular, pal.text);
                hits.push(HitRect { id: hid, x, y: y - s(2), w: sw_w + s(48), h: sw_h + s(4), cursor: CursorKind::Pointer });
            }
            y += sw_h + s(6);
            y = draw_item_footer(surf, text, x, y, w, ph, item, view.show_details, pal, scale);
            y + s(8)
        }
        ItemKind::Choice { options, binding } => {
            y += s(8);
            let (la, _, llh) = text.line_metrics(15.0, scale, FontRole::UiRegular);
            if vis(y, llh) {
                surf.draw_text(text, x, y + la, x + w, item.label, 15.0, scale, FontRole::UiRegular, pal.text);
            }
            y += llh + s(6);
            let cur = binding.read_choice_str(options);
            let cur_lbl = options
                .iter()
                .find(|(k, _)| *k == cur)
                .map(|(_, l)| l.as_str())
                .unwrap_or(&cur);
            // Grow past the standard width when an option would otherwise be cut off
            // (label + padding + chevron), but never past the content column.
            let longest = options
                .iter()
                .map(|(_, l)| text.measure_width(l, 14.0, scale, FontRole::UiRegular))
                .max()
                .unwrap_or(0);
            let cw = s(260).max(longest + s(52)).min(w);
            let ch = s(32);
            let hid = format!("choice:{}", item.key);
            if vis(y, ch) {
                draw_combo_box(surf, text, pal, x, y, cw, ch, cur_lbl, view.hover_id == Some(hid.as_str()), scale);
                hits.push(HitRect { id: hid, x, y, w: cw, h: ch, cursor: CursorKind::Pointer });
            }
            y += ch + s(6);
            y = draw_item_footer(surf, text, x, y, w, ph, item, view.show_details, pal, scale);
            y + s(8)
        }
        ItemKind::Slider { min, max, step, suffix, binding } => {
            y += s(8);
            let (la, _, llh) = text.line_metrics(15.0, scale, FontRole::UiRegular);
            if vis(y, llh) {
                surf.draw_text(text, x, y + la, x + w, item.label, 15.0, scale, FontRole::UiRegular, pal.text);
            }
            y += llh + s(8);
            let val = binding.read_i64().clamp(*min, *max);
            let tw = s(300).min(w - s(70));
            let th = s(24);
            let hid = format!("slider:{}", item.key);
            if vis(y, th) {
                let frac = if max > min {
                    ((val - min) as f32 / (*max - *min) as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let cy = y + th / 2;
                let fill_w = ((tw as f32) * frac).round() as i32;
                surf.fill_rect(x, cy - s(1).max(1), tw, s(2).max(2), pal.groove);
                surf.fill_rect(x, cy - s(1).max(1), fill_w, s(2).max(2), pal.accent);
                let kx = x + fill_w;
                fill_round_rect(surf, kx - s(4), cy - s(11), s(8), s(22), s(4) as f32, pal.accent, 255);
                let val_s = if suffix.is_empty() {
                    format!("{val}")
                } else {
                    format!("{val} {suffix}")
                };
                let (va, _, vlh) = text.line_metrics(13.5, scale, FontRole::UiRegular);
                surf.draw_text(text, x + tw + s(14), y + (th - vlh) / 2 + va, x + w, &val_s, 13.5, scale, FontRole::UiRegular, pal.dim);
                hits.push(HitRect { id: hid, x: x - s(6), y, w: tw + s(12), h: th, cursor: CursorKind::Pointer });
                sliders.push(SliderTrack {
                    key: item.key.to_string(),
                    x,
                    w: tw,
                    min: *min,
                    max: *max,
                    step: *step,
                });
            }
            y += th + s(6);
            y = draw_item_footer(surf, text, x, y, w, ph, item, view.show_details, pal, scale);
            y + s(8)
        }
        ItemKind::Number { suffix, binding, .. } => {
            y += s(8);
            let (la, _, llh) = text.line_metrics(15.0, scale, FontRole::UiRegular);
            if vis(y, llh) {
                surf.draw_text(text, x, y + la, x + w, item.label, 15.0, scale, FontRole::UiRegular, pal.text);
            }
            y += llh + s(6);
            let val = binding.read_i64();
            let bh = s(30);
            let btn_s = s(30);
            let box_w = s(90);
            if vis(y, bh) {
                draw_flat_btn(surf, text, hits, pal, &format!("num_dec:{}", item.key), "−", x, y, btn_s, bh, false, view.hover_id, scale);
                let vx = x + btn_s + s(4);
                surf.fill_rect(vx, y, box_w, bh, pal.field);
                surf.stroke_rect(vx, y, box_w, bh, s(2).max(2), pal.field_border);
                let vs = format!("{val}");
                let (va, _, vlh) = text.line_metrics(14.0, scale, FontRole::UiRegular);
                let vw = text.measure_width(&vs, 14.0, scale, FontRole::UiRegular);
                surf.draw_text(text, vx + (box_w - vw) / 2, y + (bh - vlh) / 2 + va, vx + box_w - s(4), &vs, 14.0, scale, FontRole::UiRegular, pal.text);
                draw_flat_btn(surf, text, hits, pal, &format!("num_inc:{}", item.key), "+", vx + box_w + s(4), y, btn_s, bh, false, view.hover_id, scale);
                if !suffix.is_empty() {
                    surf.draw_text(text, vx + box_w + btn_s + s(12), y + (bh - vlh) / 2 + va, x + w, suffix, 14.0, scale, FontRole::UiRegular, pal.dim);
                }
            }
            y += bh + s(6);
            y = draw_item_footer(surf, text, x, y, w, ph, item, view.show_details, pal, scale);
            y + s(8)
        }
        ItemKind::Text { placeholder, binding } => {
            y += s(8);
            let (la, _, llh) = text.line_metrics(15.0, scale, FontRole::UiRegular);
            if vis(y, llh) {
                surf.draw_text(text, x, y + la, x + w, item.label, 15.0, scale, FontRole::UiRegular, pal.text);
            }
            y += llh + s(6);
            let focused = view.focused_text_key == Some(item.key);
            let val = if focused {
                view.focused_text_buf.to_string()
            } else {
                binding.read_str()
            };
            let tw = s(360).min(w);
            let th = s(32);
            let hid = format!("text:{}", item.key);
            if vis(y, th) {
                surf.fill_rect(x, y, tw, th, pal.field);
                surf.stroke_rect(x, y, tw, th, s(2).max(2), if focused { pal.accent } else { pal.field_border });
                let shown = if val.is_empty() { *placeholder } else { &val };
                let mut ink = if val.is_empty() { pal.dim } else { pal.text };
                let (va, _, vlh) = text.line_metrics(14.0, scale, FontRole::UiRegular);
                let tx = x + s(8);
                let val_w = if val.is_empty() { 0 } else { text.measure_width(&val, 14.0, scale, FontRole::UiRegular) };
                if focused && view.focused_text_all && !val.is_empty() {
                    // Whole value selected (Ctrl+A): accent highlight, the next key replaces it.
                    surf.fill_rect(tx - s(1), y + s(6), (val_w + s(2)).min(tw - s(14)), th - s(12), pal.accent);
                    ink = (0xff, 0xff, 0xff);
                }
                surf.draw_text(text, tx, y + (th - vlh) / 2 + va, x + tw - s(8), shown, 14.0, scale, FontRole::UiRegular, ink);
                if focused && !view.focused_text_all {
                    let cx = (tx + val_w + s(1)).min(x + tw - s(8));
                    surf.fill_rect(cx, y + s(7), s(1).max(2), th - s(14), pal.text);
                }
                hits.push(HitRect { id: hid, x, y, w: tw, h: th, cursor: CursorKind::Text });
            }
            y += th + s(6);
            y = draw_item_footer(surf, text, x, y, w, ph, item, view.show_details, pal, scale);
            y + s(8)
        }
        ItemKind::Value { text: val_txt } => {
            y += s(6);
            let (la, _, llh) = text.line_metrics(15.0, scale, FontRole::UiRegular);
            if vis(y, llh) {
                surf.draw_text(text, x, y + la, x + w, item.label, 15.0, scale, FontRole::UiRegular, pal.text);
            }
            y += llh + s(3);
            y = draw_wrapped_dim(surf, text, x, y, w, ph, val_txt, 14.0, pal.dim, scale);
            y + s(6)
        }
        ItemKind::Button { button_text, .. } => {
            y += s(8);
            if !item.label.is_empty() {
                let (la, _, llh) = text.line_metrics(15.0, scale, FontRole::UiRegular);
                if vis(y, llh) {
                    surf.draw_text(text, x, y + la, x + w, item.label, 15.0, scale, FontRole::UiRegular, pal.text);
                }
                y += llh + s(6);
            }
            let bw = (text.measure_width(button_text, 14.5, scale, FontRole::UiRegular) + s(36)).max(s(120));
            let bh = s(32);
            if vis(y, bh) {
                draw_flat_btn(surf, text, hits, pal, &format!("action:{}", item.key), button_text, x, y, bw, bh, false, view.hover_id, scale);
            }
            y += bh + s(6);
            y = draw_item_footer(surf, text, x, y, w, ph, item, view.show_details, pal, scale);
            y + s(8)
        }
        ItemKind::Link { .. } => {
            y += s(6);
            let (la, _, llh) = text.line_metrics(14.5, scale, FontRole::UiRegular);
            let hid = format!("action:{}", item.key);
            let hov = view.hover_id == Some(hid.as_str());
            let lw = text.measure_width(item.label, 14.5, scale, FontRole::UiRegular).min(w);
            if vis(y, llh + s(4)) {
                surf.draw_text(text, x, y + la, x + w, item.label, 14.5, scale, FontRole::UiRegular, if hov { pal.dim } else { pal.link });
                hits.push(HitRect { id: hid, x, y, w: lw + s(8), h: llh + s(4), cursor: CursorKind::Pointer });
            }
            y += llh + s(4);
            if !item.desc.is_empty() {
                y = draw_wrapped_dim(surf, text, x, y, w, ph, item.desc, 13.0, pal.dim, scale);
            }
            y + s(6)
        }
        ItemKind::Custom { kind } => render_custom_widget(surf, text, assets, hits, sliders, pal, view, *kind, x, y, w, ph, scale),
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_item_footer(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
    item: &PageItem,
    show_details: bool,
    pal: &Palette,
    scale: f32,
) -> i32 {
    if !item.desc.is_empty() {
        y = draw_wrapped_dim(surf, text, x, y, w, ph, item.desc, 13.0, pal.dim, scale);
    }
    if show_details && !item.stored.is_empty() {
        let line = if item.reload.is_empty() {
            format!("Stored in: {}", item.stored)
        } else {
            format!("Stored in: {}   ·   Applied by: {}", item.stored, item.reload)
        };
        y = draw_wrapped_dim(surf, text, x, y, w, ph, &line, 12.0, pal.dim, scale);
    }
    y
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_wrapped_dim(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
    s_txt: &str,
    px: f32,
    col: (u8, u8, u8),
    scale: f32,
) -> i32 {
    let (a, _, lh) = text.line_metrics(px, scale, FontRole::UiRegular);
    for line in wrap_lines(text, s_txt, w, px, scale, FontRole::UiRegular, 6) {
        if y + lh > 0 && y < ph {
            surf.draw_text(text, x, y + a, x + w, &line, px, scale, FontRole::UiRegular, col);
        }
        y += lh + sc(2, scale);
    }
    y
}

#[allow(clippy::too_many_arguments)]
fn draw_combo_box(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    label: &str,
    hovered: bool,
    scale: f32,
) {
    let s = |v: i32| sc(v, scale);
    surf.fill_rect(x, y, w, h, pal.field);
    surf.stroke_rect(x, y, w, h, s(2).max(2), if hovered { pal.field_hover } else { pal.field_border });
    let (a, _, lh) = text.line_metrics(14.0, scale, FontRole::UiRegular);
    let el = text.elide_right(label, w - s(38), 14.0, scale, FontRole::UiRegular);
    surf.draw_text(text, x + s(10), y + (h - lh) / 2 + a, x + w - s(28), &el, 14.0, scale, FontRole::UiRegular, pal.text);
    draw_chevron_down(surf, x + w - s(16), y + h / 2, s(12), pal.text);
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_flat_btn(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    pal: &Palette,
    id: &str,
    label: &str,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    checked: bool,
    hover_id: Option<&str>,
    scale: f32,
) {
    let s = |v: i32| sc(v, scale);
    let hov = hover_id == Some(id);
    let bg = if checked { pal.accent } else { pal.control };
    let border = if checked {
        pal.accent
    } else if hov {
        pal.button_hover
    } else {
        pal.control
    };
    let ink = if checked { theme::contrast_ink(pal.accent) } else { pal.text };
    surf.fill_rect(x, y, w, h, bg);
    surf.stroke_rect(x, y, w, h, s(2).max(2), border);
    let (a, _, lh) = text.line_metrics(14.0, scale, FontRole::UiRegular);
    let tw = text.measure_width(label, 14.0, scale, FontRole::UiRegular);
    surf.draw_text(text, x + (w - tw) / 2, y + (h - lh) / 2 + a, x + w - s(4), label, 14.0, scale, FontRole::UiRegular, ink);
    hits.push(HitRect { id: id.into(), x, y, w, h, cursor: CursorKind::Pointer });
}

// ===========================================================================
// 3. CUSTOM WIDGETS (1:1 Colours Preview, 37 Swatches, Live Wallpapers, UpdateCard, etc.)
// ===========================================================================

#[allow(clippy::too_many_arguments)]
fn render_custom_widget(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    _assets: &mut SettingsAssets,
    hits: &mut Vec<HitRect>,
    sliders: &mut Vec<SliderTrack>,
    pal: &Palette,
    view: &RenderView<'_>,
    kind: CustomKind,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
    scale: f32,
) -> i32 {
    let s = |v: i32| sc(v, scale);
    let vis = |yy: i32, hh: i32| yy + hh > 0 && yy < ph;

    match kind {
        CustomKind::ColourModePreview => {
            // Exact 356x200 theme preview matching colourspage.py:Preview!
            let pw_box = s(356);
            let ph_box = s(200);
            if vis(y, ph_box) {
                let s_pane = if view.shell_light { (0xf2, 0xf2, 0xf2) } else { (0x1f, 0x1f, 0x1f) };
                let s_win = if view.shell_light { (0xff, 0xff, 0xff) } else { (0x2b, 0x2b, 0x2b) };
                let s_txt = if view.shell_light { (0x00, 0x00, 0x00) } else { (0xff, 0xff, 0xff) };
                let s_dim = if view.shell_light { (0x66, 0x66, 0x66) } else { (0xa0, 0xa0, 0xa0) };
                let a_win = if view.apps_light { (0xff, 0xff, 0xff) } else { (0x20, 0x20, 0x20) };
                let a_pane = if view.apps_light { (0xf2, 0xf2, 0xf2) } else { (0x2b, 0x2b, 0x2b) };
                let a_txt = if view.apps_light { (0x00, 0x00, 0x00) } else { (0xff, 0xff, 0xff) };
                let a_dim = if view.apps_light { (0x66, 0x66, 0x66) } else { (0xa0, 0xa0, 0xa0) };
                let a_bdr = if view.apps_light { (0xcc, 0xcc, 0xcc) } else { (0x45, 0x45, 0x45) };

                surf.fill_rect(x, y, pw_box, ph_box, (0x00, 0x63, 0xb1));
                let bar = s(22);
                surf.fill_rect(x, y + ph_box - bar, pw_box, bar, s_pane);
                surf.fill_rect(x, y + ph_box - bar - s(96), s(120), s(96), s_win);
                surf.fill_rect(x + s(7), y + ph_box - bar + s(7), s(8), s(8), s_txt);
                for i in 0..4 {
                    surf.fill_rect(x + s(10), y + ph_box - bar - s(84) + i * s(20), s(12), s(12), pal.accent);
                    surf.fill_rect(x + s(28), y + ph_box - bar - s(80) + i * s(20), s(70), s(3), if i == 0 { s_txt } else { s_dim });
                }
                for i in 0..3 {
                    surf.fill_rect(x + s(34) + i * s(22), y + ph_box - bar + s(6), s(10), s(10), s_dim);
                }
                surf.fill_rect(x + pw_box - s(44), y + ph_box - bar + s(9), s(34), s(3), s_txt);

                let (wx, wy, ww, wh) = (x + s(148), y + s(22), s(190), s(132));
                surf.fill_rect(wx - 1, wy - 1, ww + 2, wh + 2, a_bdr);
                surf.fill_rect(wx, wy, ww, wh, a_win);
                surf.fill_rect(wx, wy, s(52), wh, a_pane);
                let (sa, _, _) = text.line_metrics(13.0, scale, FontRole::UiRegular);
                surf.draw_text(text, wx + s(62), wy + s(10) + sa, wx + ww - s(4), "Sample Text", 13.0, scale, FontRole::UiRegular, a_txt);
                for i in 0..3 {
                    surf.fill_rect(wx + s(62), wy + s(40) + i * s(12), s(108) - i * s(22), s(3), a_dim);
                    surf.fill_rect(wx + s(8), wy + s(12) + i * s(14), s(34), s(3), a_dim);
                }
                surf.fill_rect(wx + s(62), wy + wh - s(30), s(54), s(18), pal.accent);
                surf.fill_rect(wx + s(122), wy + wh - s(30), s(54), s(18), a_dim);
            }
            y += ph_box + s(16);

            // "Choose your colour" dropdown
            let (la, _, llh) = text.line_metrics(15.0, scale, FontRole::UiRegular);
            if vis(y, llh) {
                surf.draw_text(text, x, y + la, x + w, "Choose your colour", 15.0, scale, FontRole::UiRegular, pal.text);
            }
            y += llh + s(6);
            let cur_mode = if view.custom_colour_mode || view.shell_light != view.apps_light {
                "Custom"
            } else if view.apps_light {
                "Light"
            } else {
                "Dark"
            };
            let cw = s(230);
            let ch = s(32);
            if vis(y, ch) {
                draw_combo_box(surf, text, pal, x, y, cw, ch, cur_mode, view.hover_id == Some("choice:colour_mode"), scale);
                hits.push(HitRect { id: "choice:colour_mode".into(), x, y, w: cw, h: ch, cursor: CursorKind::Pointer });
            }
            y += ch + s(10);

            if view.custom_colour_mode || view.shell_light != view.apps_light {
                for (which, title, desc, is_light) in [
                    ("shell", "Choose your default shell mode", "Taskbar, Start menu, Notification Center, Search", view.shell_light),
                    ("apps", "Choose your default app mode", "The windows of the shell's programs, their dialogs and menus", view.apps_light),
                ] {
                    if vis(y, llh) {
                        surf.draw_text(text, x, y + la, x + w, title, 15.0, scale, FontRole::UiRegular, pal.text);
                    }
                    y += llh + s(2);
                    y = draw_wrapped_dim(surf, text, x, y, w, ph, desc, 13.0, pal.dim, scale);
                    let r_h = s(26);
                    if vis(y, r_h) {
                        let (ra, _, rlh) = text.line_metrics(14.5, scale, FontRole::UiRegular);
                        draw_radio_circle(surf, x, y + s(4), scale, is_light, pal.accent, pal.field_border);
                        surf.draw_text(text, x + s(24), y + (r_h - rlh) / 2 + ra, x + s(100), "Light", 14.5, scale, FontRole::UiRegular, pal.text);
                        hits.push(HitRect { id: format!("mode:{which}:light"), x, y, w: s(90), h: r_h, cursor: CursorKind::Pointer });

                        let dx = x + s(110);
                        draw_radio_circle(surf, dx, y + s(4), scale, !is_light, pal.accent, pal.field_border);
                        surf.draw_text(text, dx + s(24), y + (r_h - rlh) / 2 + ra, dx + s(100), "Dark", 14.5, scale, FontRole::UiRegular, pal.text);
                        hits.push(HitRect { id: format!("mode:{which}:dark"), x: dx, y, w: s(90), h: r_h, cursor: CursorKind::Pointer });
                    }
                    y += r_h + s(10);
                }
            }
            y + s(6)
        }

        CustomKind::UiStyleSelector => {
            y += s(8);
            let (ha, _, hlh) = text.line_metrics(20.0, scale, FontRole::UiRegular);
            if vis(y, hlh) {
                surf.draw_text(
                    text,
                    x,
                    y + ha,
                    x + w,
                    "Shell & Menu Style",
                    20.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
            y += hlh + s(4);
            y = draw_wrapped_dim(
                surf,
                text,
                x,
                y,
                w,
                ph,
                "Switch between Classic sharp 90° menus and Modern (Soft Fluent) rounded floating surfaces. Applies live across the shell.",
                13.0,
                pal.dim,
                scale,
            );
            y += s(8);

            let card_gap = s(12);
            let card_w = ((w - card_gap) / 2).max(s(120));
            let card_h = s(124);
            if vis(y, card_h) {
                let cards = [
                    (
                        theme::UiStyle::Classic,
                        "ui_style:classic",
                        "Classic",
                        "Sharp classic flyouts, Search, Action Center & menus",
                    ),
                    (
                        theme::UiStyle::Modern,
                        "ui_style:modern",
                        "Modern (Soft Fluent)",
                        "Rounded floating cards, pill buttons & soft surfaces",
                    ),
                ];

                let (ta, _, tlh) = text.line_metrics(14.5, scale, FontRole::UiBold);
                let (ba, _, blh) = text.line_metrics(10.5, scale, FontRole::UiBold);
                let (da, _, dlh) = text.line_metrics(12.0, scale, FontRole::UiRegular);

                for (idx, (style_val, hid, title, subtitle)) in cards.iter().enumerate() {
                    let cx = x + (idx as i32) * (card_w + card_gap);
                    let active = view.ui_style == *style_val;
                    let hov = view.hover_id == Some(*hid);
                    let is_modern_card = *style_val == theme::UiStyle::Modern;

                    let card_bg = if active {
                        blend_rgb(pal.accent, pal.card, if pal.light { 0.08 } else { 0.16 })
                    } else if hov {
                        pal.hover
                    } else {
                        pal.card
                    };
                    let card_bdr = if active {
                        pal.accent
                    } else if hov {
                        pal.field_hover
                    } else {
                        pal.popup_border
                    };
                    let bw = if active { s(2).max(2) } else { s(1).max(1) };

                    if is_modern_card {
                        let r = s(10) as f32;
                        fill_round_rect(surf, cx, y, card_w, card_h, r, card_bg, 255);
                        stroke_round_rect(surf, cx, y, card_w, card_h, r, bw as f32, card_bdr);
                    } else {
                        surf.fill_rect(cx, y, card_w, card_h, card_bg);
                        surf.stroke_rect(cx, y, card_w, card_h, bw, card_bdr);
                    }

                    // Miniature visual preview banner inside the top of each card
                    let px = cx + s(12);
                    let py = y + s(10);
                    let pw_mini = (card_w - s(24)).max(s(48));
                    let ph_mini = s(38);
                    let mini_bg = if pal.light { (0xe2, 0xe7, 0xee) } else { (0x12, 0x15, 0x1c) };
                    let mini_surf = if pal.light { (0xff, 0xff, 0xff) } else { (0x26, 0x2a, 0x34) };
                    let mini_bdr = if pal.light { (0xbd, 0xc4, 0xcf) } else { (0x45, 0x4b, 0x59) };
                    let mini_line = if pal.light { (0x8c, 0x94, 0xa0) } else { (0x7a, 0x82, 0x92) };

                    if is_modern_card {
                        fill_round_rect(surf, px, py, pw_mini, ph_mini, s(6) as f32, mini_bg, 255);
                        // Floating rounded search/flyout card + pill buttons
                        let fw = (pw_mini - s(20)).min(s(128)).max(s(40));
                        let fh = s(24);
                        let fx = px + s(8);
                        let fy = py + s(7);
                        fill_round_rect(surf, fx, fy, fw, fh, s(6) as f32, mini_surf, 255);
                        stroke_round_rect(surf, fx, fy, fw, fh, s(6) as f32, 1.0, mini_bdr);
                        fill_round_rect(surf, fx + s(7), fy + s(6), s(34).min(fw - s(14)).max(s(8)), s(12), s(6) as f32, pal.accent, 255);
                        if fw > s(80) {
                            fill_round_rect(surf, fx + s(46), fy + s(6), s(30), s(12), s(6) as f32, mini_bdr, 255);
                        }
                        if fw > s(96) {
                            fill_round_rect(surf, fx + s(82), fy + s(9), (fw - s(90)).max(s(8)), s(6), s(3) as f32, mini_line, 255);
                        }
                        // Floating rounded mini toast on the right
                        let tx = fx + fw + s(8);
                        let tw = px + pw_mini - tx - s(6);
                        if tw >= s(32) {
                            fill_round_rect(surf, tx, fy, tw, fh, s(6) as f32, mini_surf, 255);
                            stroke_round_rect(surf, tx, fy, tw, fh, s(6) as f32, 1.0, mini_bdr);
                            fill_round_rect(surf, tx + s(6), fy + s(6), (tw - s(12)).min(s(36)), s(4), s(2) as f32, pal.accent, 255);
                            fill_round_rect(surf, tx + s(6), fy + s(14), (tw - s(12)).min(s(48)), s(3), 1.5 * scale, mini_line, 255);
                        }
                    } else {
                        surf.fill_rect(px, py, pw_mini, ph_mini, mini_bg);
                        // Sharp 90° docked taskbar strip + sharp 90° classic flyout
                        let bar_h = s(8);
                        surf.fill_rect(px, py + ph_mini - bar_h, pw_mini, bar_h, mini_surf);
                        surf.fill_rect(px, py + ph_mini - bar_h, pw_mini, 1, mini_bdr);
                        let fw = (pw_mini - s(24)).min(s(120)).max(s(40));
                        let fh = ph_mini - bar_h - s(4);
                        let fx = px + s(6);
                        let fy = py + s(4);
                        surf.fill_rect(fx, fy, fw, fh, mini_surf);
                        surf.stroke_rect(fx, fy, fw, fh, 1, mini_bdr);
                        surf.fill_rect(fx + s(6), fy + s(6), s(14), s(14), pal.accent);
                        if fw > s(42) {
                            surf.fill_rect(fx + s(26), fy + s(8), (fw - s(34)).max(s(8)), s(3), mini_line);
                        }
                        if fw > s(54) {
                            surf.fill_rect(fx + s(26), fy + s(15), (fw - s(48)).max(s(6)), s(3), mini_bdr);
                        }
                        // Sharp 90° right-docked Action Center slice
                        let ax = fx + fw + s(8);
                        let aw = px + pw_mini - ax - s(4);
                        if aw >= s(32) {
                            surf.fill_rect(ax, fy, aw, fh, mini_surf);
                            surf.stroke_rect(ax, fy, aw, fh, 1, mini_bdr);
                            surf.fill_rect(ax + s(5), fy + s(5), (aw - s(10)).min(s(26)), s(8), pal.accent);
                            surf.fill_rect(ax + s(5), fy + s(16), (aw - s(10)).min(s(42)), s(3), mini_line);
                        }
                    }

                    // Title row: radio indicator + bold title + "Active" badge
                    let title_y = py + ph_mini + s(10);
                    draw_radio_circle(
                        surf,
                        cx + s(12),
                        title_y + (tlh - s(18)) / 2,
                        scale,
                        active,
                        pal.accent,
                        pal.field_border,
                    );
                    let badge_w = if active {
                        text.measure_width("Active", 10.5, scale, FontRole::UiBold) + s(14)
                    } else {
                        0
                    };
                    let title_x = cx + s(36);
                    let title_max_w = (card_w - s(48) - if active { badge_w + s(6) } else { 0 }).max(s(40));
                    let title_el = text.elide_right(title, title_max_w, 14.5, scale, FontRole::UiBold);
                    surf.draw_text(
                        text,
                        title_x,
                        title_y + ta,
                        title_x + title_max_w,
                        &title_el,
                        14.5,
                        scale,
                        FontRole::UiBold,
                        pal.text,
                    );
                    if active {
                        let bdg_h = s(18);
                        let bdg_x = cx + card_w - badge_w - s(12);
                        let bdg_y = title_y + (tlh - bdg_h) / 2;
                        let bdg_ink = theme::contrast_ink(pal.accent);
                        if is_modern_card {
                            fill_round_rect(surf, bdg_x, bdg_y, badge_w, bdg_h, (bdg_h as f32) * 0.5, pal.accent, 255);
                        } else {
                            surf.fill_rect(bdg_x, bdg_y, badge_w, bdg_h, pal.accent);
                        }
                        let bw_t = text.measure_width("Active", 10.5, scale, FontRole::UiBold);
                        surf.draw_text(
                            text,
                            bdg_x + (badge_w - bw_t) / 2,
                            bdg_y + (bdg_h - blh) / 2 + ba,
                            bdg_x + badge_w - s(2),
                            "Active",
                            10.5,
                            scale,
                            FontRole::UiBold,
                            bdg_ink,
                        );
                    }

                    // Subtitle (up to 2 wrapped lines)
                    let sub_x = cx + s(12);
                    let sub_w = (card_w - s(24)).max(s(40));
                    let mut sub_y = title_y + tlh + s(5);
                    for dl in wrap_lines(text, subtitle, sub_w, 12.0, scale, FontRole::UiRegular, 2) {
                        surf.draw_text(
                            text,
                            sub_x,
                            sub_y + da,
                            sub_x + sub_w,
                            &dl,
                            12.0,
                            scale,
                            FontRole::UiRegular,
                            pal.dim,
                        );
                        sub_y += dlh + s(1);
                    }

                    hits.push(HitRect {
                        id: (*hid).to_string(),
                        x: cx,
                        y,
                        w: card_w,
                        h: card_h,
                        cursor: CursorKind::Pointer,
                    });
                }
            }
            y += card_h + s(6);
            if view.show_details {
                y = draw_wrapped_dim(
                    surf,
                    text,
                    x,
                    y,
                    w,
                    ph,
                    "Stored in: ~/.config/nfua/shell/theme.json → ui_style   ·   Applied by: all running shell daemons switch live",
                    12.0,
                    pal.dim,
                    scale,
                );
            }
            y + s(10)
        }

        CustomKind::ModernPalettePicker => {
            y += s(8);
            let (ha, _, hlh) = text.line_metrics(20.0, scale, FontRole::UiRegular);
            if vis(y, hlh) {
                surf.draw_text(
                    text,
                    x,
                    y + ha,
                    x + w,
                    "Modern Color Palette",
                    20.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
            y += hlh + s(4);
            y = draw_wrapped_dim(
                surf,
                text,
                x,
                y,
                w,
                ph,
                "Choose a dark surface palette for Modern UI apps & shell menus, or fine-tune individual color slots in NFUA Studio.",
                13.0,
                pal.dim,
                scale,
            );
            y += s(8);

            let cols: i32 = if w < s(420) { 2 } else { 3 };
            let card_gap = s(10);
            let card_w = ((w - card_gap * (cols - 1)) / cols).max(s(120));
            let card_h = s(98);
            let rows = ((ModernPaletteId::ALL.len() as i32) + cols - 1) / cols;

            let (ta, _, tlh) = text.line_metrics(13.0, scale, FontRole::UiBold);
            let (ba, _, blh) = text.line_metrics(9.5, scale, FontRole::UiBold);
            let (da, _, _) = text.line_metrics(11.0, scale, FontRole::UiRegular);

            for (idx, &pid) in ModernPaletteId::ALL.iter().enumerate() {
                let col = (idx as i32) % cols;
                let row = (idx as i32) / cols;
                let cx = x + col * (card_w + card_gap);
                let cy = y + row * (card_h + card_gap);
                if !vis(cy, card_h) {
                    continue;
                }

                let hid = format!("modern_palette:{}", pid.as_str());
                let active = view.modern_palette == pid;
                let hov = view.hover_id == Some(hid.as_str());
                let tok = ModernTokens::for_palette(pid, false, view.accent_hex);

                let card_bg = if active {
                    blend_rgb(pal.accent, pal.card, if pal.light { 0.09 } else { 0.16 })
                } else if hov {
                    pal.hover
                } else {
                    pal.card
                };
                let card_bdr = if active {
                    pal.accent
                } else if hov {
                    pal.field_hover
                } else {
                    pal.popup_border
                };
                let bw = if active { s(2).max(2) } else { s(1).max(1) };
                let card_r = s(10) as f32;

                fill_round_rect(surf, cx, cy, card_w, card_h, card_r, card_bg, 255);
                stroke_round_rect(surf, cx, cy, card_w, card_h, card_r, bw as f32, card_bdr);

                // Visual palette preview banner showing real canvas / card / border_strong / accent
                let px = cx + s(8);
                let py = cy + s(8);
                let pw_mini = (card_w - s(16)).max(s(48));
                let ph_mini = s(40);
                fill_round_rect(surf, px, py, pw_mini, ph_mini, s(6) as f32, tok.canvas, 255);
                stroke_round_rect(
                    surf,
                    px,
                    py,
                    pw_mini,
                    ph_mini,
                    s(6) as f32,
                    (1.0 * scale).max(1.0),
                    tok.border_strong,
                );

                // Miniature floating card inside canvas preview
                let chip = s(12);
                let cgap = s(4);
                let swatch_block_w = chip * 2 + cgap;
                let mc_x = px + s(6);
                let mc_y = py + s(6);
                let mc_w = (pw_mini - swatch_block_w - s(18)).max(s(32));
                let mc_h = ph_mini - s(12);
                fill_round_rect(surf, mc_x, mc_y, mc_w, mc_h, s(5) as f32, tok.card, 255);
                stroke_round_rect(surf, mc_x, mc_y, mc_w, mc_h, s(5) as f32, 1.0, tok.border_strong);

                let accent_pill_w = s(22).min((mc_w - s(14)).max(s(8)));
                let line1_w = (mc_w - accent_pill_w - s(18)).max(s(12));
                fill_round_rect(
                    surf,
                    mc_x + s(6),
                    mc_y + s(7),
                    line1_w,
                    s(4),
                    s(2) as f32,
                    tok.text,
                    255,
                );
                fill_round_rect(
                    surf,
                    mc_x + s(6),
                    mc_y + s(16),
                    (line1_w - s(8)).max(s(8)),
                    s(3),
                    (1.5 * scale).max(1.0),
                    tok.muted,
                    255,
                );
                fill_round_rect(
                    surf,
                    mc_x + mc_w - accent_pill_w - s(6),
                    mc_y + (mc_h - s(10)) / 2,
                    accent_pill_w,
                    s(10),
                    s(5) as f32,
                    tok.accent,
                    255,
                );

                // 2x2 swatch tiles: canvas, card, border_strong, accent
                let sx0 = px + pw_mini - swatch_block_w - s(6);
                let sy0 = py + (ph_mini - swatch_block_w) / 2;
                let swatches = [
                    (tok.canvas, true),
                    (tok.card, true),
                    (tok.border_strong, false),
                    (tok.accent, false),
                ];
                for (si, &(scol, need_bdr)) in swatches.iter().enumerate() {
                    let scx = sx0 + ((si % 2) as i32) * (chip + cgap);
                    let scy = sy0 + ((si / 2) as i32) * (chip + cgap);
                    fill_round_rect(surf, scx, scy, chip, chip, s(3) as f32, scol, 255);
                    if need_bdr {
                        stroke_round_rect(surf, scx, scy, chip, chip, s(3) as f32, 1.0, tok.border_strong);
                    }
                }

                // Title row: radio indicator + palette display name + Active badge
                let title_y = py + ph_mini + s(8);
                draw_radio_circle(
                    surf,
                    cx + s(10),
                    title_y + (tlh - s(18)) / 2,
                    scale,
                    active,
                    pal.accent,
                    pal.field_border,
                );
                let badge_w = if active {
                    text.measure_width("Active", 9.5, scale, FontRole::UiBold) + s(12)
                } else {
                    0
                };
                let title_x = cx + s(33);
                let title_max_w = (card_w - s(43) - if active { badge_w + s(4) } else { 0 }).max(s(40));
                let title_el = text.elide_right(pid.display_name(), title_max_w, 13.0, scale, FontRole::UiBold);
                surf.draw_text(
                    text,
                    title_x,
                    title_y + ta,
                    title_x + title_max_w,
                    &title_el,
                    13.0,
                    scale,
                    FontRole::UiBold,
                    pal.text,
                );
                if active {
                    let bdg_h = s(16);
                    let bdg_x = cx + card_w - badge_w - s(8);
                    let bdg_y = title_y + (tlh - bdg_h) / 2;
                    let bdg_ink = theme::contrast_ink(pal.accent);
                    fill_round_rect(
                        surf,
                        bdg_x,
                        bdg_y,
                        badge_w,
                        bdg_h,
                        (bdg_h as f32) * 0.5,
                        pal.accent,
                        255,
                    );
                    let bw_t = text.measure_width("Active", 9.5, scale, FontRole::UiBold);
                    surf.draw_text(
                        text,
                        bdg_x + (badge_w - bw_t) / 2,
                        bdg_y + (bdg_h - blh) / 2 + ba,
                        bdg_x + badge_w - s(2),
                        "Active",
                        9.5,
                        scale,
                        FontRole::UiBold,
                        bdg_ink,
                    );
                }

                // Tone caption under title
                let caption = match pid {
                    ModernPaletteId::TitaniumNeon => "Official default · crisp steel",
                    ModernPaletteId::OledObsidian => "Deep OLED dark · balanced",
                    ModernPaletteId::MidnightCobalt => "Cool navy slate · high focus",
                    ModernPaletteId::CarbonPitch => "True monochrome · zero tint",
                    ModernPaletteId::VelvetAbyss => "Subtle indigo · twilight dark",
                    ModernPaletteId::HighSepGraphite => "Elevated cards · max contrast",
                };
                let sub_y = title_y + tlh + s(4);
                let sub_el = text.elide_right(caption, (card_w - s(20)).max(s(40)), 11.0, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    cx + s(10),
                    sub_y + da,
                    cx + card_w - s(10),
                    &sub_el,
                    11.0,
                    scale,
                    FontRole::UiRegular,
                    pal.dim,
                );

                hits.push(HitRect {
                    id: hid,
                    x: cx,
                    y: cy,
                    w: card_w,
                    h: card_h,
                    cursor: CursorKind::Pointer,
                });
            }

            y += rows * card_h + (rows - 1).max(0) * card_gap + s(12);

            // Prominent pill button opening NFUA Studio to fine-tune individual color slots
            let btn_lbl = "Customize palette colors in NFUA Studio →";
            let (pa, _, plh) = text.line_metrics(13.5, scale, FontRole::UiBold);
            let pill_w = (text.measure_width(btn_lbl, 13.5, scale, FontRole::UiBold) + s(36)).min(w);
            let pill_h = s(36);
            if vis(y, pill_h) {
                let hov = view.hover_id == Some("modern_palette:studio");
                let pill_r = (pill_h as f32) * 0.5;
                let pill_bg = if hov {
                    pal.accent
                } else {
                    blend_rgb(pal.accent, pal.card, if pal.light { 0.12 } else { 0.24 })
                };
                let pill_ink = if hov {
                    theme::contrast_ink(pal.accent)
                } else {
                    pal.text
                };
                fill_round_rect(surf, x, y, pill_w, pill_h, pill_r, pill_bg, 255);
                stroke_round_rect(surf, x, y, pill_w, pill_h, pill_r, (1.5 * scale).max(1.5), pal.accent);
                let el_btn = text.elide_right(btn_lbl, (pill_w - s(24)).max(s(40)), 13.5, scale, FontRole::UiBold);
                let tw_btn = text.measure_width(&el_btn, 13.5, scale, FontRole::UiBold);
                surf.draw_text(
                    text,
                    x + (pill_w - tw_btn) / 2,
                    y + (pill_h - plh) / 2 + pa,
                    x + pill_w - s(10),
                    &el_btn,
                    13.5,
                    scale,
                    FontRole::UiBold,
                    pill_ink,
                );
                hits.push(HitRect {
                    id: "modern_palette:studio".into(),
                    x,
                    y,
                    w: pill_w,
                    h: pill_h,
                    cursor: CursorKind::Pointer,
                });
            }
            y += pill_h + s(6);

            if view.show_details {
                y = draw_wrapped_dim(
                    surf,
                    text,
                    x,
                    y,
                    w,
                    ph,
                    "Stored in: ~/.config/nfua/shell/theme.json → modern_palette   ·   Applied by: all running shell daemons switch live",
                    12.0,
                    pal.dim,
                    scale,
                );
            }
            y + s(10)
        }

        CustomKind::AccentPalette => {
            // Exact 1:1 accentpage.py:AccentWidget (3 target tabs + 9x4+1 swatches @ 40x40 + Reset)
            y += s(8);
            let (ha, _, hlh) = text.line_metrics(20.0, scale, FontRole::UiRegular);
            if vis(y, hlh) {
                surf.draw_text(text, x, y + ha, x + w, "Choose your colour palette", 20.0, scale, FontRole::UiRegular, pal.text);
            }
            y += hlh + s(4);
            y = draw_wrapped_dim(surf, text, x, y, w, ph, "Choose the shell accent colour, active window titlebar colour, or taskbar tint.", 13.0, pal.dim, scale);
            y += s(6);

            // 3 target selector buttons with 8px left color bar
            let bh = s(34);
            let mut bx = x;
            for (tid, lbl, bar_col) in [
                ("accent", "Accent colour", pal.accent),
                ("frames", "Window frames", (0x10, 0x10, 0x10)),
                ("taskbar", "Taskbar", (0x10, 0x10, 0x10)),
            ] {
                let bw = text.measure_width(lbl, 14.0, scale, FontRole::UiRegular) + s(32);
                let hid = format!("ptarget:{tid}");
                let active = view.palette_target == tid;
                if vis(y, bh) {
                    let bg = if active { pal.control } else { pal.card };
                    surf.fill_rect(bx, y, bw, bh, bg);
                    surf.fill_rect(bx, y, s(8), bh, bar_col);
                    surf.stroke_rect(bx, y, bw, bh, s(1).max(1), if active { pal.accent } else { pal.field_border });
                    let (a, _, lh) = text.line_metrics(14.0, scale, FontRole::UiRegular);
                    surf.draw_text(text, bx + s(16), y + (bh - lh) / 2 + a, bx + bw - s(6), lbl, 14.0, scale, FontRole::UiRegular, pal.text);
                    hits.push(HitRect { id: hid, x: bx, y, w: bw, h: bh, cursor: CursorKind::Pointer });
                }
                bx += bw + s(8);
            }
            y += bh + s(8);

            let info_s = format!("Shell accent ({}): controls highlights, links, switches, and Settings icons.", view.accent_hex);
            y = draw_wrapped_dim(surf, text, x, y, w, ph, &info_s, 13.0, pal.dim, scale);
            y += s(6);

            // Exact 37 swatches: 9 columns x 4 rows + Pure Black at col 10 row 3 (40x40 logical, 4px gap)
            let sw = s(40);
            let gap = s(4);
            let cols = 9;
            let frame = s(2).max(2);
            let inner_gap = s(2).max(2);
            for (i, hex) in ACCENT_SWATCHES.iter().enumerate() {
                let (row, col) = if i < cols * 4 {
                    ((i / cols) as i32, (i % cols) as i32)
                } else {
                    (3, (cols as i32) + (i - cols * 4) as i32)
                };
                let extra_x = if i >= cols * 4 { s(8) } else { 0 };
                let sx = x + col * (sw + gap) + extra_x;
                let sy = y + row * (sw + gap);
                if vis(sy, sw) {
                    let rgb = theme::hex_to_rgb(hex).unwrap_or((0, 0, 0));
                    let hid = format!("accent:{hex}");
                    let is_cur = view.accent_hex.eq_ignore_ascii_case(hex);
                    let is_hov = view.hover_id == Some(hid.as_str());
                    if is_cur {
                        surf.stroke_rect(sx, sy, sw, sw, frame, pal.text);
                        let ins = frame + inner_gap;
                        surf.fill_rect(sx + ins, sy + ins, sw - ins * 2, sw - ins * 2, rgb);
                    } else {
                        surf.fill_rect(sx, sy, sw, sw, rgb);
                        if is_hov {
                            surf.stroke_rect(sx, sy, sw, sw, frame, pal.text);
                        } else if *hex == "#000000" && !pal.light {
                            surf.stroke_rect(sx, sy, sw, sw, 1, (0x44, 0x44, 0x44));
                        }
                    }
                    hits.push(HitRect { id: hid, x: sx, y: sy, w: sw, h: sw, cursor: CursorKind::Pointer });
                }
            }
            y += 4 * (sw + gap) + s(8);

            // Reset to default button
            let rbw = s(156);
            let rbh = s(32);
            if vis(y, rbh) {
                draw_flat_btn(surf, text, hits, pal, "accent_reset", "Reset to default", x, y, rbw, rbh, false, view.hover_id, scale);
            }
            y + rbh + s(12)
        }

        CustomKind::LiveWallpapers => {
            // NFUA Live Wallpapers Phase 2 controls (wired to ~/.config/nfua/desktop/config.json)
            let d_path = sysdata::desktop_cfg_path();
            let cur_wp = backends::read_dotted(&d_path, "wallpaper.live")
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| "off".into());
            let cur_fps = backends::read_dotted(&d_path, "wallpaper.live_fps")
                .and_then(|v| v.as_i64())
                .unwrap_or(20);
            let pause_cov = backends::read_dotted(&d_path, "wallpaper.pause_on_covered")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let pause_bat = backends::read_dotted(&d_path, "wallpaper.pause_on_battery")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);

            let right_lim = x + w - s(10);
            let max_btn_w = (w - s(24)).max(s(90));

            // Pre-compute wrapping layout so card_h grows cleanly at 100% or 200% with zero overflow
            let mut row1_btns: Vec<(String, &str, i32, i32, i32, bool)> = Vec::new();
            let mut wx = x + s(12);
            let mut wy = y + s(12);
            for (id, lbl) in [
                ("off", "Static"),
                ("hue-shift", "Hue-Shift"),
                ("aurora-silk", "Aurora Silk"),
                ("starfield", "Starfield"),
                ("video:loop.mp4", "Video Loop (mpv)"),
            ] {
                let bw = (text.measure_width(lbl, 13.5, scale, FontRole::UiRegular) + s(26)).min(max_btn_w);
                if wx > x + s(12) && wx + bw > right_lim {
                    wx = x + s(12);
                    wy += s(38);
                }
                let act = cur_wp == id || (id.starts_with("video:") && cur_wp.starts_with("video:"));
                row1_btns.push((format!("livewp:{id}"), lbl, wx, wy, bw, act));
                wx += bw + s(6);
            }

            let fps_row_y = wy + s(46);
            let mut ry = fps_row_y;
            let fps_lbl_w = text.measure_width("Target FPS:", 13.0, scale, FontRole::UiRegular);
            let mut fx = (x + s(12) + fps_lbl_w + s(10)).max(x + s(96));
            let mut row2_btns: Vec<(String, String, i32, i32, i32, bool)> = Vec::new();
            for fps in [15, 20, 30, 60, 144] {
                let lbl = format!("{fps} FPS");
                let bw = (text.measure_width(&lbl, 13.0, scale, FontRole::UiRegular) + s(20))
                    .max(s(62))
                    .min(max_btn_w);
                if fx > x + s(12) && fx + bw > right_lim {
                    fx = x + s(12);
                    ry += s(38);
                }
                row2_btns.push((format!("livefps:{fps}"), lbl, fx, ry, bw, cur_fps == fps));
                fx += bw + s(6);
            }

            fx += s(6);
            let pause_cov_lbl = if pause_cov { "Pause Covered: On" } else { "Pause Covered: Off" };
            let pause_bat_lbl = if pause_bat { "Battery Pause: On" } else { "Battery Pause: Off" };
            for (hid, lbl, active) in [
                ("livewp_pause_cov", pause_cov_lbl, pause_cov),
                ("livewp_pause_bat", pause_bat_lbl, pause_bat),
            ] {
                let btn_w = (text.measure_width(lbl, 13.0, scale, FontRole::UiRegular) + s(24)).min(max_btn_w);
                if fx > x + s(12) && fx + btn_w > right_lim {
                    fx = x + s(12);
                    ry += s(38);
                }
                row2_btns.push((hid.to_string(), lbl.to_string(), fx, ry, btn_w, active));
                fx += btn_w + s(6);
            }

            let card_h = (ry - y) + s(30) + s(14);
            if vis(y, card_h) {
                surf.fill_rect(x, y, w, card_h, pal.card);
                surf.stroke_rect(x, y, w, card_h, 1, pal.popup_border);
                for (hid, lbl, bx, by, bw, act) in &row1_btns {
                    draw_flat_btn(surf, text, hits, pal, hid, lbl, *bx, *by, *bw, s(32), *act, view.hover_id, scale);
                }
                let (la, _, lh) = text.line_metrics(13.0, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    x + s(12),
                    fps_row_y + (s(30) - lh) / 2 + la,
                    x + s(12) + fps_lbl_w + s(8),
                    "Target FPS:",
                    13.0,
                    scale,
                    FontRole::UiRegular,
                    pal.dim,
                );
                for (hid, lbl, bx, by, bw, act) in &row2_btns {
                    draw_flat_btn(surf, text, hits, pal, hid, lbl, *bx, *by, *bw, s(30), *act, view.hover_id, scale);
                }
            }
            y + card_h + s(12)
        }

        CustomKind::StartLayout => {
            let cur = backends::read_dotted(&sysdata::startmenu_cfg_path(), "layout")
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| "classic".into());
            let (la, _, llh) = text.line_metrics(15.0, scale, FontRole::UiRegular);
            if vis(y, llh) {
                surf.draw_text(text, x, y + la, x + w, "Start menu layout", 15.0, scale, FontRole::UiRegular, pal.text);
            }
            y += llh + s(6);
            let bh = s(32);
            if vis(y, bh) {
                draw_flat_btn(surf, text, hits, pal, "start_layout:classic", "Classic 2-column", x, y, s(158), bh, cur == "classic", view.hover_id, scale);
                draw_flat_btn(surf, text, hits, pal, "start_layout:modern", "Modern grid", x + s(164), y, s(130), bh, cur == "modern", view.hover_id, scale);
            }
            y += bh + s(6);
            let summary = if cur == "modern" {
                "Modern pinned app grid with folders and an optional Recent row."
            } else {
                "Classic two-column layout: pinned & most-used programs on the left, folders & power on the right."
            };
            y = draw_wrapped_dim(surf, text, x, y, w, ph, summary, 13.0, pal.dim, scale);
            y + s(8)
        }

        CustomKind::StartSize => {
            let cur = backends::read_dotted(&sysdata::startmenu_cfg_path(), "size_preset")
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| "normal".into());
            let (la, _, llh) = text.line_metrics(15.0, scale, FontRole::UiRegular);
            if vis(y, llh) {
                surf.draw_text(text, x, y + la, x + w, "Start menu size", 15.0, scale, FontRole::UiRegular, pal.text);
            }
            y += llh + s(6);
            let bh = s(32);
            if vis(y, bh) {
                let mut bx = x;
                for (id, lbl) in [("compact", "Compact"), ("normal", "Normal"), ("large", "Large")] {
                    let bw = s(100);
                    draw_flat_btn(surf, text, hits, pal, &format!("start_size:{id}"), lbl, bx, y, bw, bh, cur == id, view.hover_id, scale);
                    bx += bw + s(6);
                }
            }
            y += bh + s(6);
            let dims = match cur.as_str() {
                "compact" => "407 × 443 px  ·  rows 28 px  ·  icons 22 px  ·  text 12 px",
                "large" => "470 × 560 px  ·  rows 38 px  ·  icons 30 px  ·  text 15 px",
                _ => "407 × 490 px  ·  rows 32 px  ·  icons 24 px  ·  text 13 px",
            };
            y = draw_wrapped_dim(surf, text, x, y, w, ph, dims, 13.0, pal.dim, scale);
            y + s(8)
        }

        CustomKind::UpdateCard => {
            // Exact 1:1 updatepage.py:UpdateCard + R11 Patch Notes link!
            let glyph_sz = s(44);
            let (up_to_date, headline, sub, ch_nfua, ch_ubuntu) = if let Some(up) = view.updates {
                if up.pending_updates == 0 {
                    (
                        true,
                        "You're up to date".to_string(),
                        format!(
                            "Last checked: {}   ·   {} packages scanned in {:.1} ms",
                            up.last_checked, up.installed_packages, up.parse_ms
                        ),
                        "NFUA OS (Native Rust Shell) — No updates waiting.".to_string(),
                        format!("{} — No updates waiting.", up.os_channel),
                    )
                } else {
                    (
                        false,
                        "Updates available".to_string(),
                        format!(
                            "{} update{} waiting.   Last checked: {}   ({:.1} ms)",
                            up.pending_updates,
                            if up.pending_updates == 1 { "" } else { "s" },
                            up.last_checked,
                            up.parse_ms
                        ),
                        "NFUA OS — Ready".to_string(),
                        format!("{} — {} package update(s) waiting", up.os_channel, up.pending_updates),
                    )
                }
            } else {
                (
                    false,
                    "Reading the update state…".into(),
                    "Scanning /var/lib/dpkg/status asynchronously…".into(),
                    String::new(),
                    String::new(),
                )
            };

            if vis(y, s(56)) {
                let gcol = if view.updates.is_none() {
                    pal.text
                } else if up_to_date {
                    pal.ok
                } else {
                    pal.accent
                };
                draw_update_status_glyph(surf, x, y + s(2), glyph_sz, up_to_date && view.updates.is_some(), gcol);
                let tx = x + glyph_sz + s(16);
                let (ha, _, hlh) = text.line_metrics(20.0, scale, FontRole::UiRegular);
                surf.draw_text(text, tx, y + ha, x + w, &headline, 20.0, scale, FontRole::UiRegular, pal.text);
                let (sa, _, _) = text.line_metrics(13.0, scale, FontRole::UiRegular);
                let sub_el = text.elide_right(&sub, w - glyph_sz - s(20), 13.0, scale, FontRole::UiRegular);
                surf.draw_text(text, tx, y + hlh + s(4) + sa, x + w, &sub_el, 13.0, scale, FontRole::UiRegular, pal.dim);
            }
            y += s(58);

            // Check for updates (+ Install now when pending > 0)
            let bh = s(32);
            if vis(y, bh) {
                draw_flat_btn(surf, text, hits, pal, "update:check", "Check for updates", x, y, s(168), bh, false, view.hover_id, scale);
                if view.updates.is_some_and(|u| u.pending_updates > 0) {
                    draw_flat_btn(surf, text, hits, pal, "update:install", "Install now", x + s(176), y, s(120), bh, true, view.hover_id, scale);
                }
            }
            y += bh + s(16);

            // Featured clickable Patch Notes card (sharp 90° 3x3 NFUA emblem + accent CTA)
            {
                let card_w = w.min(s(600));
                let card_h = s(72);
                let hov = view.hover_id == Some("update:patch_notes");
                if vis(y, card_h) {
                    let accent_vis = nfua_common_rs::theme::ensure_visible_on_bg(pal.accent, pal.card, 3.5);
                    let card_bg = if hov { pal.hover } else { pal.card };
                    let border_col = if hov { accent_vis } else { pal.tile_border };
                    let is_modern = view.ui_style == theme::UiStyle::Modern;
                    let r = if is_modern { s(8) as f32 } else { 0.0 };
                    if is_modern {
                        fill_round_rect(surf, x, y, card_w, card_h, r, card_bg, 255);
                        stroke_round_rect(surf, x, y, card_w, card_h, r, if hov { s(2).max(1) as f32 } else { 1.0 }, border_col);
                    } else {
                        surf.fill_rect(x, y, card_w, card_h, card_bg);
                        surf.stroke_rect(x, y, card_w, card_h, if hov { s(2).max(1) } else { 1 }, border_col);
                    }
                    // Left accent bar
                    surf.fill_rect(x + s(2), y + s(10), s(4), card_h - s(20), accent_vis);

                    // Sharp 90-degree 3x3 NFUA emblem (Rule #1)
                    let logo_sz = s(32);
                    let logo_x = x + s(18);
                    let logo_y = y + (card_h - logo_sz) / 2;
                    surf.draw_nfua_logo_3x3(logo_x, logo_y, logo_sz);

                    // Right CTA pill button
                    let cta_lbl = "Read notes  \u{2192}";
                    let cta_tw = text.measure_width(cta_lbl, 13.5, scale, FontRole::UiBold);
                    let cta_w = cta_tw + s(24);
                    let cta_h = s(34);
                    let cta_x = x + card_w - cta_w - s(16);
                    let cta_y = y + (card_h - cta_h) / 2;
                    let cta_bg = if hov {
                        nfua_common_rs::theme::ensure_visible_on_bg(pal.accent, card_bg, 4.5)
                    } else {
                        accent_vis
                    };
                    let cta_ink = nfua_common_rs::theme::contrast_ink(cta_bg);
                    if is_modern {
                        fill_round_rect(surf, cta_x, cta_y, cta_w, cta_h, s(6) as f32, cta_bg, 255);
                    } else {
                        surf.fill_rect(cta_x, cta_y, cta_w, cta_h, cta_bg);
                    }
                    let (ca, cd, _) = text.line_metrics(13.5, scale, FontRole::UiBold);
                    surf.draw_text(
                        text,
                        cta_x + (cta_w - cta_tw) / 2,
                        cta_y + (cta_h + ca - cd) / 2,
                        cta_x + cta_w - s(4),
                        cta_lbl,
                        13.5,
                        scale,
                        FontRole::UiBold,
                        cta_ink,
                    );

                    // Center title + subtitle
                    let tx = logo_x + logo_sz + s(14);
                    let tmax = (cta_x - s(12)).max(tx + s(40));
                    let (ta, _, tlh) = text.line_metrics(15.0, scale, FontRole::UiBold);
                    let (sa, _, slh) = text.line_metrics(12.5, scale, FontRole::UiRegular);
                    let block_h = tlh + s(4) + slh;
                    let ty = y + (card_h - block_h) / 2;
                    surf.draw_text(text, tx, ty + ta, tmax, "What's New in NFUA OS \u{2014} Patch Notes", 15.0, scale, FontRole::UiBold, pal.text);
                    surf.draw_text(text, tx, ty + tlh + s(4) + sa, tmax, "Release highlights, speedups & changelog \u{00B7} nfuaos.org/patches", 12.5, scale, FontRole::UiRegular, pal.dim);

                    hits.push(HitRect {
                        id: "update:patch_notes".into(),
                        x,
                        y,
                        w: card_w,
                        h: card_h,
                        cursor: CursorKind::Pointer,
                    });
                }
                y += card_h + s(16);
            }

            // Channels (NFUA OS + Ubuntu)
            if !ch_nfua.is_empty() {
                let (cha, _, chlh) = text.line_metrics(16.0, scale, FontRole::UiBold);
                if vis(y, chlh) {
                    surf.draw_text(text, x, y + cha, x + w, "NFUA OS", 16.0, scale, FontRole::UiBold, pal.text);
                }
                y += chlh + s(2);
                y = draw_wrapped_dim(surf, text, x, y, w, ph, &ch_nfua, 13.5, pal.dim, scale);
                y += s(6);

                if vis(y, chlh) {
                    surf.draw_text(text, x, y + cha, x + w, "Ubuntu", 16.0, scale, FontRole::UiBold, pal.text);
                }
                y += chlh + s(2);
                y = draw_wrapped_dim(surf, text, x, y, w, ph, &ch_ubuntu, 13.5, pal.dim, scale);
                if let Some(up) = view.updates {
                    for sample in up.pending_sample.iter().take(4) {
                        y = draw_wrapped_dim(surf, text, x + s(16), y, w - s(16), ph, sample, 12.5, pal.dim, scale);
                    }
                }
                y += s(8);
            }

            // Secondary update action links
            let (la, _, llh) = text.line_metrics(14.5, scale, FontRole::UiRegular);
            for (hid, lbl) in [
                ("update:toggle_history", "View update history"),
                ("update:clean", "Remove old updates"),
                ("update:open_app", "Open App Installer"),
            ] {
                let hov = view.hover_id == Some(hid);
                let lw = text.measure_width(lbl, 14.5, scale, FontRole::UiRegular);
                if vis(y, llh + s(4)) {
                    surf.draw_text(text, x, y + la, x + w, lbl, 14.5, scale, FontRole::UiRegular, if hov { pal.dim } else { pal.link });
                    hits.push(HitRect { id: hid.into(), x, y, w: lw + s(8), h: llh + s(4), cursor: CursorKind::Pointer });
                }
                y += llh + s(6);
            }

            // Expandable update history from /var/log/apt/history.log
            if view.show_update_history {
                y += s(6);
                if let Some(up) = view.updates {
                    if up.history.is_empty() {
                        y = draw_wrapped_dim(surf, text, x + s(12), y, w - s(12), ph, "No recent apt history entries.", 13.0, pal.dim, scale);
                    } else {
                        for h in up.history.iter().take(6) {
                            let line = format!("{}  ·  {} ({})", h.date, h.action, h.summary);
                            y = draw_wrapped_dim(surf, text, x + s(12), y, w - s(12), ph, &line, 12.5, pal.dim, scale);
                        }
                    }
                }
            }
            y + s(8)
        }

        CustomKind::AboutCommunityCard => {
            // Exact 1:1 pages/system.py:_community_card (Website, Patch Notes, GitHub, Report a Bug, Discord)
            let row_h = s(28);
            let card_h = s(24) + (COMMUNITY_LINKS.len() as i32) * row_h;
            if vis(y, card_h) {
                fill_round_rect(surf, x, y, w, card_h, s(4) as f32, pal.card, 255);
                stroke_round_rect(surf, x, y, w, card_h, s(4) as f32, 1.0, pal.popup_border);
                let mut ry = y + s(12);
                let (la, _, llh) = text.line_metrics(14.0, scale, FontRole::UiRegular);
                let (da, _, _) = text.line_metrics(13.0, scale, FontRole::UiRegular);
                for (slug, title, _url, desc) in COMMUNITY_LINKS {
                    let hid = format!("community:{slug}");
                    let hov = view.hover_id == Some(hid.as_str());
                    let lw = text.measure_width(title, 14.0, scale, FontRole::UiRegular);
                    surf.draw_text(text, x + s(16), ry + (row_h - llh) / 2 + la, x + s(160), title, 14.0, scale, FontRole::UiRegular, if hov { pal.dim } else { pal.link });
                    let el = text.elide_right(desc, w - s(170), 13.0, scale, FontRole::UiRegular);
                    surf.draw_text(text, x + s(156), ry + (row_h - llh) / 2 + da, x + w - s(14), &el, 13.0, scale, FontRole::UiRegular, pal.dim);
                    hits.push(HitRect { id: hid, x: x + s(16), y: ry, w: lw + s(12), h: row_h, cursor: CursorKind::Pointer });
                    ry += row_h;
                }
            }
            y + card_h + s(12)
        }

        CustomKind::DisplayInfo => {
            let modern = view.ui_style == theme::UiStyle::Modern;
            let mtok = ModernTokens::for_palette(view.modern_palette, view.apps_light, view.accent_hex);
            let card_bg = if modern { mtok.card } else { pal.card };
            let card_bdr = if modern { mtok.border } else { pal.popup_border };
            let txt_col = theme::ensure_visible_on_bg(if modern { mtok.text } else { pal.text }, card_bg, 4.5);
            let dim_col = theme::ensure_visible_on_bg(if modern { mtok.muted } else { pal.dim }, card_bg, 3.5);

            let mut summary_lines: Vec<String> = Vec::new();
            if let Some(info) = view.adv_display {
                if let Some(o) = info.outputs.first() {
                    let mon = if !o.name.is_empty() {
                        format!("{} ({})", o.name, o.output)
                    } else {
                        o.output.clone()
                    };
                    if let Some(ref c) = o.current {
                        summary_lines.push(format!(
                            "{mon} — {} × {} @ {}",
                            c.w,
                            c.h,
                            adv_display::format_rate(c.rate)
                        ));
                    } else {
                        summary_lines.push(format!("{mon} — no active mode"));
                    }
                    if !info.link.badge.is_empty() {
                        summary_lines.push(format!("Link: {} · {}", info.link.badge, info.link.summary));
                    }
                }
            }
            if summary_lines.is_empty() {
                if view.randr_displays.is_empty() {
                    summary_lines.push("Reading connected displays…".into());
                } else {
                    summary_lines.extend(view.randr_displays.iter().cloned());
                }
            }
            let rows = summary_lines.len().max(1) as i32;
            let ch = s(20) + rows * s(26);
            if vis(y, ch) {
                if modern {
                    let r = s(mtok.r_card) as f32;
                    fill_round_rect(surf, x, y, w, ch, r, card_bg, 255);
                    stroke_round_rect(surf, x, y, w, ch, r, 1.0, card_bdr);
                } else {
                    surf.fill_rect(x, y, w, ch, card_bg);
                    surf.stroke_rect(x, y, w, ch, 1, card_bdr);
                }
                let (a, _, _) = text.line_metrics(13.5, scale, FontRole::UiRegular);
                let mut ry = y + s(12);
                for (i, d) in summary_lines.iter().enumerate() {
                    let el = text.elide_right(d, w - s(28), 13.5, scale, FontRole::UiRegular);
                    let col = if i == 0 { txt_col } else { dim_col };
                    surf.draw_text(text, x + s(14), ry + a, x + w - s(14), &el, 13.5, scale, FontRole::UiRegular, col);
                    ry += s(26);
                }
            }
            y + ch + s(12)
        }

        CustomKind::AdvancedDisplay => {
            render_adv_display_info(surf, text, hits, pal, view, x, y, w, ph, scale)
        }

        CustomKind::AdvancedDisplayMode => {
            render_adv_display_mode(surf, text, hits, pal, view, x, y, w, ph, scale)
        }

        CustomKind::AdvancedDisplayDriver => {
            render_adv_display_driver(surf, text, hits, pal, view, x, y, w, ph, scale)
        }

        CustomKind::ProtonFrameCap => {
            render_proton_frame_cap(surf, text, hits, pal, view, x, y, w, ph, scale)
        }

        CustomKind::StorageDrives => {
            let (a, _, _) = text.line_metrics(13.5, scale, FontRole::UiRegular);
            for drv in view.drives.iter().take(6) {
                let dh = s(54);
                if vis(y, dh) {
                    surf.fill_rect(x, y, w, dh, pal.card);
                    surf.stroke_rect(x, y, w, dh, 1, pal.popup_border);
                    let line = format!(
                        "{} ({}) — {:.1} GB free of {:.1} GB",
                        drv.label, drv.fstype, drv.free_gb, drv.total_gb
                    );
                    surf.draw_text(text, x + s(14), y + s(8) + a, x + w - s(14), &line, 13.5, scale, FontRole::UiRegular, pal.text);
                    let bw = w - s(28);
                    surf.fill_rect(x + s(14), y + s(34), bw, s(8), pal.bar_bg);
                    let fw = ((bw as f32) * drv.used_frac).round() as i32;
                    let fill = if drv.used_frac > 0.9 { pal.err } else { pal.accent };
                    surf.fill_rect(x + s(14), y + s(34), fw, s(8), fill);
                }
                y += dh + s(8);
            }
            y + s(6)
        }

        CustomKind::FontSmoothing => {
            let on = backends::read_font_smoothing();
            let (la, _, llh) = text.line_metrics(15.0, scale, FontRole::UiRegular);
            if vis(y, llh) {
                surf.draw_text(text, x, y + la, x + w, "Smooth edges of screen fonts", 15.0, scale, FontRole::UiRegular, pal.text);
            }
            y += llh + s(6);
            let sw_w = s(44);
            let sw_h = s(20);
            if vis(y, sw_h + s(4)) {
                draw_toggle_switch(surf, x, y, scale, on, true, pal.accent, pal.text, pal.light);
                let (sa, _, slh) = text.line_metrics(14.5, scale, FontRole::UiRegular);
                surf.draw_text(text, x + sw_w + s(12), y + (sw_h - slh) / 2 + sa, x + w, if on { "On" } else { "Off" }, 14.5, scale, FontRole::UiRegular, pal.text);
                hits.push(HitRect { id: "font_smoothing_toggle".into(), x, y: y - s(2), w: sw_w + s(48), h: sw_h + s(4), cursor: CursorKind::Pointer });
            }
            y += sw_h + s(8);
            y = draw_wrapped_dim(
                surf, text, x, y, w, ph,
                "Off: hard pixels, every letter in whole screen pixels (this desktop's look). On: grey-scale smoothing.",
                13.0, pal.dim, scale,
            );
            let prefix = if view.show_font_details { "▾  Details" } else { "▸  Details" };
            let (ea, _, elh) = text.line_metrics(14.5, scale, FontRole::UiRegular);
            if vis(y + s(6), elh + s(6)) {
                surf.draw_text(text, x, y + s(6) + ea, x + w, prefix, 14.5, scale, FontRole::UiRegular, pal.text);
                hits.push(HitRect { id: "font_details_toggle".into(), x, y: y + s(6), w: s(120), h: elh + s(6), cursor: CursorKind::Pointer });
            }
            y += elh + s(12);
            if view.show_font_details {
                let state_s = if on { "Smooth" } else { "Hard pixels" };
                for l in [
                    format!("Shell-wide setting (~/.config/nfua/shell/fonts.json): {state_s}"),
                    "fontconfig (~/.config/fontconfig/fonts.conf): synced via nfua-fonts".into(),
                    "Xfce xsettings: GTK live · Xft X resources: Qt next start".into(),
                ] {
                    y = draw_wrapped_dim(surf, text, x + s(18), y, w - s(18), ph, &l, 12.5, pal.dim, scale);
                }
            }
            y + s(8)
        }

        CustomKind::InstalledApps => {
            if let Some((total, list)) = view.apps_cache {
                let hdr = format!("{total} installed packages (dpkg)");
                y = draw_wrapped_dim(surf, text, x, y, w, ph, &hdr, 14.0, pal.dim, scale);
                y += s(4);
                let (a, _, _) = text.line_metrics(13.0, scale, FontRole::UiRegular);
                for (name, ver) in list.iter().take(20) {
                    let rh = s(28);
                    if vis(y, rh) {
                        surf.fill_rect(x, y, w, rh, pal.card);
                        surf.draw_text(text, x + s(10), y + s(6) + a, x + w / 2, name, 13.0, scale, FontRole::UiBold, pal.text);
                        let vel = text.elide_right(ver, w / 2 - s(24), 12.0, scale, FontRole::Mono);
                        surf.draw_text(text, x + w / 2 + s(8), y + s(6) + a, x + w - s(10), &vel, 12.0, scale, FontRole::Mono, pal.dim);
                    }
                    y += rh + s(3);
                }
            } else {
                y = draw_wrapped_dim(surf, text, x, y, w, ph, "Scanning /var/lib/dpkg/status asynchronously…", 13.5, pal.dim, scale);
            }
            y + s(8)
        }

        other => crate::render_live::render_live_custom(
            surf, text, hits, sliders, pal, view, other, x, y, w, ph, scale,
        ),
    }
}

// ===========================================================================
// 4. CLASSIC CONTROL PANEL > SYSTEM (1:1 classic.py + ELO Card + 90° Logo)
// ===========================================================================

fn render_classic_system(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    assets: &mut SettingsAssets,
    view: &RenderView<'_>,
    scale: f32,
) -> FrameLayout {
    let s = |v: i32| sc(v, scale);
    let pw = surf.width() as i32;
    let ph = surf.height() as i32;
    let light = view.apps_light;

    let c_page = if light { (0xff, 0xff, 0xff) } else { (0x20, 0x20, 0x20) };
    let pane = if light { (0xff, 0xff, 0xff) } else { (0x19, 0x19, 0x19) };
    let border = if light { (0xd9, 0xd9, 0xd9) } else { (0x53, 0x53, 0x53) };
    let rule = if light { (0xd9, 0xd9, 0xd9) } else { (0x3c, 0x3c, 0x3c) };
    let fg = if light { (0x00, 0x00, 0x00) } else { (0xf0, 0xf0, 0xf0) };
    let dim = if light { (0x5c, 0x5c, 0x5c) } else { (0xa0, 0xa0, 0xa0) };
    let disabled = if light { (0xa0, 0xa0, 0xa0) } else { (0x6d, 0x6d, 0x6d) };
    let hover_bg = if light { (0xe5, 0xf1, 0xfb) } else { (0x33, 0x33, 0x33) };
    let link = if light { (0x00, 0x66, 0xcc) } else { (0x4c, 0xa6, 0xe8) };
    let accent = theme::hex_to_rgb(view.accent_hex).unwrap_or((0x00, 0x78, 0xd7));

    surf.clear(c_page);
    let mut hits = Vec::new();

    // ---- 1. Top Explorer-like Bar (38px logical) ----
    let bar_h = s(38);
    surf.fill_rect(0, 0, pw, bar_h, c_page);
    surf.fill_rect(0, bar_h, pw, 1, rule);

    // Nav arrows: Back (←) and Up (↑) are active & clickable; Forward (→) & history chevron remain disabled
    let back_rect = (s(8), s(7), s(24), s(24));
    if view.hover_id == Some("nav:back") {
        surf.fill_rect(back_rect.0, back_rect.1, back_rect.2, back_rect.3, hover_bg);
    }
    draw_arrow_icon(surf, s(20), bar_h / 2, s(14), 0, fg);
    hits.push(HitRect {
        id: "nav:back".into(),
        x: back_rect.0,
        y: back_rect.1,
        w: back_rect.2,
        h: back_rect.3,
        cursor: CursorKind::Pointer,
    });

    draw_arrow_icon(surf, s(46), bar_h / 2, s(14), 1, disabled);
    draw_chevron_down(surf, s(66), bar_h / 2, s(9), disabled);

    let up_rect = (s(74), s(7), s(24), s(24));
    if view.hover_id == Some("classic:home") {
        surf.fill_rect(up_rect.0, up_rect.1, up_rect.2, up_rect.3, hover_bg);
    }
    draw_arrow_icon(surf, s(86), bar_h / 2, s(14), 2, fg);
    hits.push(HitRect {
        id: "classic:home".into(),
        x: up_rect.0,
        y: up_rect.1,
        w: up_rect.2,
        h: up_rect.3,
        cursor: CursorKind::Pointer,
    });

    // Search Control Panel box (236x24 on right)
    let srch_w = s(236);
    let srch_h = s(24);
    let srch_x = pw - srch_w - s(10);
    let srch_y = s(7);
    surf.fill_rect(srch_x, srch_y, srch_w, srch_h, pane);
    surf.stroke_rect(srch_x, srch_y, srch_w, srch_h, 1, if view.search_focused { accent } else { border });
    let (sa, _, slh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let s_shown = if view.search_text.is_empty() { "Search Control Panel" } else { view.search_text };
    surf.draw_text(
        text,
        srch_x + s(7),
        srch_y + (srch_h - slh) / 2 + sa,
        srch_x + srch_w - s(24),
        s_shown,
        12.0,
        scale,
        FontRole::UiRegular,
        if view.search_text.is_empty() { dim } else { fg },
    );
    draw_search_magnifier(surf, srch_x + srch_w - s(12), srch_y + srch_h / 2, s(11), dim);
    hits.push(HitRect { id: "search".into(), x: srch_x, y: srch_y, w: srch_w, h: srch_h, cursor: CursorKind::Text });

    // Address bar with monitor icon + clickable breadcrumbs
    let addr_x = s(104);
    let addr_w = (srch_x - addr_x - s(10)).max(s(200));
    surf.fill_rect(addr_x, srch_y, addr_w, srch_h, pane);
    surf.stroke_rect(addr_x, srch_y, addr_w, srch_h, 1, border);
    draw_monitor_icon(surf, addr_x + s(5), srch_y + s(4), s(16));
    let mut cx = addr_x + s(26);
    let addr_right_lim = addr_x + addr_w - s(44);
    let crumb_ty = srch_y + (srch_h - slh) / 2 + sa;
    for (crumb, hit_id) in [
        ("Control Panel", Some("classic:home")),
        ("System and Security", Some("cat:system")),
        ("System", None),
    ] {
        draw_chevron_right(surf, cx + s(5), srch_y + srch_h / 2, s(8), dim);
        cx += s(14);
        let cw = text.measure_width(crumb, 12.0, scale, FontRole::UiRegular);
        let vis_w = cw.min((addr_right_lim - cx).max(0));
        if let Some(hid) = hit_id {
            let hov = view.hover_id == Some(hid);
            let bx = cx - s(3);
            let bw = vis_w + s(6);
            if hov && vis_w > 0 {
                surf.fill_rect(bx, srch_y + 1, bw, (srch_h - 2).max(1), hover_bg);
            }
            surf.draw_text(
                text,
                cx,
                crumb_ty,
                addr_right_lim,
                crumb,
                12.0,
                scale,
                FontRole::UiRegular,
                if hov { link } else { fg },
            );
            if hov && vis_w > 0 {
                surf.fill_rect(cx, crumb_ty + s(2), vis_w, 1, link);
            }
            if vis_w > 0 {
                hits.push(HitRect {
                    id: hid.into(),
                    x: bx,
                    y: srch_y + 1,
                    w: bw,
                    h: (srch_h - 2).max(1),
                    cursor: CursorKind::Pointer,
                });
            }
        } else {
            surf.draw_text(text, cx, crumb_ty, addr_right_lim, crumb, 12.0, scale, FontRole::UiRegular, fg);
        }
        cx += cw + s(4);
    }
    draw_chevron_down(surf, addr_x + addr_w - s(34), srch_y + srch_h / 2, s(8), disabled);

    // ---- 2. Left Sidebar (208px logical, SAME background as page, NO divider line!) ----
    let sb_w = s(208);
    let mut sy = bar_h + s(16);
    let (la, _, llh) = text.line_metrics(12.0, scale, FontRole::UiRegular);

    let draw_cp_link = |surf: &mut ShmSurface,
                        text: &mut TextEngine,
                        assets: &mut SettingsAssets,
                        hits: &mut Vec<HitRect>,
                        id: &str,
                        lbl: &str,
                        lx: i32,
                        ly: i32,
                        max_x: i32,
                        shield: bool| {
        let mut tx = lx;
        if shield {
            assets.blit_shield(surf, lx, ly + (llh - s(16)) / 2, s(16) as u32, false);
            tx += s(21);
        }
        let hov = view.hover_id == Some(id);
        let el = text.elide_right(lbl, (max_x - tx).max(s(40)), 12.0, scale, FontRole::UiRegular);
        let lw = text.measure_width(&el, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(text, tx, ly + la, max_x, &el, 12.0, scale, FontRole::UiRegular, link);
        if hov {
            surf.fill_rect(tx, ly + la + s(2), lw, 1, link);
        }
        hits.push(HitRect {
            id: id.into(),
            x: lx,
            y: ly - s(2),
            w: (tx - lx + lw + s(4)).min(max_x - lx),
            h: llh + s(4),
            cursor: CursorKind::Pointer,
        });
    };

    draw_cp_link(surf, text, assets, &mut hits, "classic:home", "Control Panel Home", s(16), sy, sb_w - s(8), false);
    sy += llh + s(17);

    for (id, lbl) in [
        ("classic:device", "Device Manager"),
        ("classic:remote", "Remote settings"),
        ("classic:protection", "System protection"),
        ("classic:advanced", "Advanced system settings"),
    ] {
        draw_cp_link(surf, text, assets, &mut hits, id, lbl, s(16), sy, sb_w - s(8), true);
        sy += llh + s(10);
    }

    // Bottom "See also"
    let mut by = ph - s(104);
    surf.draw_text(text, s(16), by + la, sb_w - s(8), "See also", 12.0, scale, FontRole::UiRegular, dim);
    by += llh + s(8);
    for (id, lbl) in [
        ("classic:security", "Security and Maintenance"),
        ("classic:perfinfo", "Performance Information and Tools"),
        ("classic:syscheck", "System Check"),
    ] {
        draw_cp_link(surf, text, assets, &mut hits, id, lbl, s(16), by, sb_w - s(6), false);
        by += llh + s(8);
    }

    // ---- 3. Main Content Area (x = 208 + 22) ----
    let mx = sb_w + s(22);
    let mw = (pw - mx - s(22)).max(s(400));
    let mut y = bar_h + s(15);

    let (ta, _, tlh) = text.line_metrics(16.0, scale, FontRole::UiRegular);
    surf.draw_text(text, mx, y + ta, mx + mw, "View basic information about your computer", 16.0, scale, FontRole::UiRegular, fg);
    y += tlh + s(14);

    let draw_section = |surf: &mut ShmSurface, text: &mut TextEngine, title: &str, yy: i32| -> i32 {
        let tw = text.measure_width(title, 12.0, scale, FontRole::UiRegular);
        surf.draw_text(text, mx, yy + la, mx + mw, title, 12.0, scale, FontRole::UiRegular, fg);
        let rx = mx + tw + s(8);
        if rx < mx + mw {
            surf.fill_rect(rx, yy + llh / 2, mx + mw - rx, 1, rule);
        }
        yy + llh + s(8)
    };

    // Section 1: NFUA OS edition + STRICT 90° SHARP 3x3 NFUA LOGO (54px) + "NFUA OS" (38px)!
    y = draw_section(surf, text, "NFUA OS edition", y);
    let ed_y = y;
    surf.draw_text(text, mx + s(16), ed_y + la, mx + mw - s(270), &view.hw.edition, 12.0, scale, FontRole::UiRegular, fg);
    let based = format!("Based on {}", view.hw.real_system);
    surf.draw_text(text, mx + s(16), ed_y + llh + s(7) + la, mx + mw - s(270), &based, 12.0, scale, FontRole::UiRegular, dim);

    // Right brand lockup: 54px strict 90° sharp 3x3 NFUA cyan+gold emblem + "NFUA OS" wordmark
    let logo_box = s(54);
    let lockup_w = s(258);
    let lx = mx + mw - lockup_w;
    surf.draw_nfua_logo_3x3(lx, ed_y - s(2), logo_box);
    let (wa, _, wlh) = text.line_metrics(36.0, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        lx + logo_box + s(14),
        ed_y - s(2) + (logo_box - wlh) / 2 + wa,
        mx + mw,
        "NFUA OS",
        36.0,
        scale,
        FontRole::UiRegular,
        NFUA_CYAN,
    );
    y = ed_y + s(58) + s(12);

    // Section 2: System + Iconic NFUA Performance Index ELO Card!
    y = draw_section(surf, text, "System", y);
    let sys_top = y;
    let card_w = s(316).min((mw - s(360)).max(s(264)));
    let card_x = mx + mw - card_w;
    let lbl_x = mx + s(16);
    let val_x = lbl_x + s(176);
    let val_max = card_x - s(12);

    // Rating row: "Rating:" | "NFUA Performance Index" link + tinted rounded pill badge!
    surf.draw_text(text, lbl_x, y + la, val_x - s(8), "Rating:", 12.0, scale, FontRole::UiRegular, fg);
    draw_cp_link(surf, text, assets, &mut hits, "classic:perfinfo", "NFUA Performance Index", val_x, y, val_max, false);
    let rlink_w = text.measure_width("NFUA Performance Index", 12.0, scale, FontRole::UiRegular);
    let badge_x = val_x + rlink_w + s(8);
    if view.bench.rated {
        let score_val = if view.bench.is_v3 { view.bench.elo } else { view.bench.points };
        let badge_txt = format!("{} · {}", sysdata::format_thousands(score_val), view.bench.tier.name);
        let bw = (text.measure_width(&badge_txt, 12.0, scale, FontRole::UiBold) + s(18)).min((val_max - badge_x).max(s(60)));
        let bh = s(20);
        let tc = view.bench.tier.color;
        let fill = blend_rgb(tc, c_page, if light { 0.13 } else { 0.18 });
        let bdr = if light { darken_rgb(tc, 0.80) } else { tc };
        let ink = if light { darken_rgb(tc, 0.42) } else { (0xf8, 0xfa, 0xfc) };
        fill_round_rect(surf, badge_x, y - s(2), bw, bh, s(4) as f32, fill, 255);
        stroke_round_rect(surf, badge_x, y - s(2), bw, bh, s(4) as f32, 1.0, bdr);
        let (ba, _, blh) = text.line_metrics(11.5, scale, FontRole::UiBold);
        surf.draw_text(text, badge_x + s(8), y - s(2) + (bh - blh) / 2 + ba, badge_x + bw - s(4), &badge_txt, 11.5, scale, FontRole::UiBold, ink);
    } else {
        surf.draw_text(text, badge_x, y + la, val_max, "System rating is not available", 12.0, scale, FontRole::UiRegular, dim);
    }
    y += llh + s(9);

    let sys_rows = [
        ("Processor:", view.hw.processor_line()),
        ("Installed memory (RAM):", view.hw.memory_line()),
        ("Graphics:", view.hw.gpu_name.clone()),
        ("System type:", view.hw.arch.clone()),
        ("Pen and Touch:", view.hw.pen_touch.clone()),
    ];
    for (k, v) in sys_rows {
        surf.draw_text(text, lbl_x, y + la, val_x - s(8), k, 12.0, scale, FontRole::UiRegular, fg);
        let vel = text.elide_right(&v, (val_max - val_x).max(s(80)), 12.0, scale, FontRole::UiRegular);
        surf.draw_text(text, val_x, y + la, val_max, &vel, 12.0, scale, FontRole::UiRegular, fg);
        y += llh + s(9);
    }

    // Iconic right-hand PerfIndexCard (exact 1:1 classic.py:PerfIndexCard!)
    let card_h = s(156);
    render_perf_index_card(
        surf,
        text,
        assets,
        &mut hits,
        view.bench,
        card_x,
        sys_top - s(2),
        card_w,
        card_h,
        light,
        accent,
        link,
        view.hover_id == Some("classic:perfcard"),
        scale,
    );

    y = y.max(sys_top + card_h + s(6)) + s(10);

    // Section 3: Computer name, domain, and workgroup settings
    y = draw_section(surf, text, "Computer name, domain, and workgroup settings", y);
    let cn_top = y;
    for (k, v) in [
        ("Computer name:", view.hw.hostname.as_str()),
        ("Full computer name:", view.hw.hostname.as_str()),
        ("Computer description:", view.hw.description.as_str()),
        ("Workgroup:", view.hw.workgroup.as_str()),
    ] {
        surf.draw_text(text, lbl_x, y + la, val_x - s(8), k, 12.0, scale, FontRole::UiRegular, fg);
        surf.draw_text(text, val_x, y + la, mx + mw - s(140), v, 12.0, scale, FontRole::UiRegular, fg);
        y += llh + s(8);
    }
    let chg_w = text.measure_width("Change settings", 12.0, scale, FontRole::UiRegular) + s(24);
    draw_cp_link(surf, text, assets, &mut hits, "classic:change", "Change settings", mx + mw - chg_w, cn_top, mx + mw, true);

    y += s(8);

    // Section 4: Licence
    y = draw_section(surf, text, "Licence", y);
    let lic = "Free to use, change and share: the code under the Unlicense, the art under CC0 1.0. No licence key, nothing to activate.";
    surf.draw_text(text, lbl_x, y + la, mx + mw, lic, 12.0, scale, FontRole::UiRegular, fg);
    y += llh + s(10);
    if !view.hw.machine_id_short.is_empty() {
        surf.draw_text(text, lbl_x, y + la, val_x - s(8), "Machine ID:", 12.0, scale, FontRole::UiRegular, fg);
        surf.draw_text(text, val_x, y + la, mx + mw, &view.hw.machine_id_short, 12.0, scale, FontRole::UiRegular, fg);
        y += llh + s(8);
    }
    if !view.hw.installed_on.is_empty() {
        surf.draw_text(text, lbl_x, y + la, val_x - s(8), "Installed on:", 12.0, scale, FontRole::UiRegular, fg);
        surf.draw_text(text, val_x, y + la, mx + mw, &view.hw.installed_on, 12.0, scale, FontRole::UiRegular, fg);
    }

    FrameLayout {
        hits,
        sliders: Vec::new(),
        max_scroll: 0,
        scrollbar: None,
        sidebar_max_scroll: 0,
        sidebar_scroll_applied: 0,
        sidebar_nav_w: 0,
        sidebar_scrollbar: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn render_perf_index_card(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    assets: &mut SettingsAssets,
    hits: &mut Vec<HitRect>,
    bench: &BenchElo,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    light: bool,
    accent: (u8, u8, u8),
    link: (u8, u8, u8),
    hovered: bool,
    scale: f32,
) {
    let s = |v: i32| sc(v, scale);
    let card_bg = if light { (0xf4, 0xf5, 0xf9) } else { (0x14, 0x17, 0x20) };
    let halo_bg = if light { (0xe5, 0xe8, 0xf2) } else { (0x1f, 0x23, 0x32) };

    let (tier_col, hi_col, border_col) = if bench.rated {
        let tc = bench.tier.color;
        let hi = bench.tier.highlight;
        let base_b = if light { darken_rgb(tc, 0.85) } else { tc };
        let b = if hovered {
            if light { darken_rgb(base_b, 0.82) } else { hi }
        } else {
            base_b
        };
        (tc, hi, b)
    } else {
        let b = if hovered {
            link
        } else if light {
            (0xc5, 0xcb, 0xd8)
        } else {
            (0x35, 0x3b, 0x4d)
        };
        (accent, link, b)
    };

    // Rounded card body + border (10px logical radius)
    fill_round_rect(surf, x, y, w, h, s(10) as f32, card_bg, 255);
    stroke_round_rect(surf, x, y, w, h, s(10) as f32, (1.5 * scale).max(1.5), border_col);

    // Centered top accent gradient stripe (80% width, 4px tall)
    let stripe_w = ((w as f32) * 0.80).round() as i32;
    let stripe_x = x + (w - stripe_w) / 2;
    let sc0 = if light { border_col } else { tier_col };
    let sc1 = if light { tier_col } else { hi_col };
    fill_round_rect_hgrad(surf, stripe_x, y, stripe_w, s(4).max(3), s(2) as f32, sc0, sc1);

    // Left circular halo (112px logical) + radial tier glow + real tier PNG emblem (104px logical)
    let halo_x = x + s(14);
    let halo_d = s(112);
    let cx = halo_x + halo_d / 2;
    let cy = y + h / 2;
    fill_circle(surf, cx, cy, (halo_d as f32) * 0.5, halo_bg, 255);
    if bench.rated {
        fill_radial_glow(surf, cx, cy, (halo_d as f32) * 0.5, tier_col, if light { 28 } else { 46 });
        let emb_px = s(104);
        let ex = halo_x + (halo_d - emb_px) / 2;
        let ey = y + (h - emb_px) / 2;
        if !assets.blit_tier_emblem(surf, ex, ey, bench.tier.id, emb_px as u32) {
            draw_gauge_icon(surf, cx, cy, scale, border_col);
        }
    } else {
        draw_gauge_icon(surf, cx, cy, scale, link);
    }

    // Right column
    let rx = halo_x + halo_d + s(14);
    let rw = (x + w - rx - s(14)).max(s(60));

    if bench.rated {
        let y0 = y + (h - s(102)) / 2 + s(2);
        let score_val = if bench.is_v3 { bench.elo } else { bench.points };
        let score_s = sysdata::format_thousands(score_val);
        let unit_s = if bench.is_v3 { "ELO" } else { "PTS" };

        let (sa, _, _) = text.line_metrics(28.0, scale, FontRole::UiBold);
        let sw = text.measure_width(&score_s, 28.0, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            rx,
            y0 + sa,
            rx + rw,
            &score_s,
            28.0,
            scale,
            FontRole::UiBold,
            if light { (0x11, 0x18, 0x27) } else { (0xff, 0xff, 0xff) },
        );
        let (ua, _, _) = text.line_metrics(11.0, scale, FontRole::UiBold);
        let ux = rx + sw + s(6);
        if ux < rx + rw - s(14) {
            surf.draw_text(
                text,
                ux,
                y0 + s(14) + ua,
                rx + rw,
                unit_s,
                11.0,
                scale,
                FontRole::UiBold,
                if light { (0x4b, 0x55, 0x63) } else { (0x9c, 0xa3, 0xaf) },
            );
        }

        // Uppercase rounded tier pill
        let y1 = y0 + s(38);
        let pill_txt = bench.tier.name.to_ascii_uppercase();
        let pill_w = (text.measure_width(&pill_txt, 10.0, scale, FontRole::UiBold) + s(18)).min(rw);
        let pill_h = s(22);
        let pill_fill = blend_rgb(tier_col, card_bg, if light { 0.14 } else { 0.22 });
        let pill_ink = if light { darken_rgb(tier_col, 0.45) } else { (0xff, 0xff, 0xff) };
        fill_round_rect(surf, rx, y1, pill_w, pill_h, s(6) as f32, pill_fill, 255);
        stroke_round_rect(surf, rx, y1, pill_w, pill_h, s(6) as f32, 1.0, border_col);
        let (pa, _, plh) = text.line_metrics(10.0, scale, FontRole::UiBold);
        let pw_t = text.measure_width(&pill_txt, 10.0, scale, FontRole::UiBold);
        surf.draw_text(
            text,
            rx + (pill_w - pw_t) / 2,
            y1 + (pill_h - plh) / 2 + pa,
            rx + pill_w - s(4),
            &pill_txt,
            10.0,
            scale,
            FontRole::UiBold,
            pill_ink,
        );

        // Gold "Top X%" + " in the world"
        let y2 = y1 + s(30);
        let gold_col = if light { (0x8a, 0x5a, 0x00) } else { (0xff, 0xe0, 0x66) };
        let rest_col = if light { (0x37, 0x41, 0x51) } else { (0xd1, 0xd5, 0xdb) };
        let (ga, _, _) = text.line_metrics(12.0, scale, FontRole::UiBold);
        let (ra, _, _) = text.line_metrics(11.0, scale, FontRole::UiRegular);
        if let Some(idx) = bench.top_pct_label.find('%') {
            let head = &bench.top_pct_label[..=idx];
            let tail = &bench.top_pct_label[idx + 1..];
            let hw = text.measure_width(head, 12.0, scale, FontRole::UiBold);
            surf.draw_text(text, rx, y2 + ga, rx + rw, head, 12.0, scale, FontRole::UiBold, gold_col);
            if !tail.is_empty() && rx + hw < rx + rw {
                let el = text.elide_right(tail, rw - hw, 11.0, scale, FontRole::UiRegular);
                surf.draw_text(text, rx + hw, y2 + s(1) + ra, rx + rw, &el, 11.0, scale, FontRole::UiRegular, rest_col);
            }
        } else {
            surf.draw_text(text, rx, y2 + ga, rx + rw, &bench.top_pct_label, 12.0, scale, FontRole::UiBold, gold_col);
        }

        // Percentile progress bar: (100 - world_percentile)% filled
        let y3 = y2 + s(25);
        let bar_h = s(6).max(4);
        let track_col = if light { (0xdc, 0xe0, 0xec) } else { (0x28, 0x2d, 0x3d) };
        fill_round_rect(surf, rx, y3, rw, bar_h, (bar_h as f32) * 0.5, track_col, 255);
        let frac = ((100.0 - bench.world_percentile).clamp(0.0, 100.0) / 100.0) as f32;
        if frac > 0.0 {
            let fw = ((rw as f32) * frac).round().max(bar_h as f32).min(rw as f32) as i32;
            fill_round_rect_hgrad(surf, rx, y3, fw, bar_h, (bar_h as f32) * 0.5, sc0, sc1);
        }
    } else {
        let y0 = y + (h - s(80)) / 2;
        let (a1, _, _) = text.line_metrics(14.0, scale, FontRole::UiBold);
        surf.draw_text(text, rx, y0 + a1, rx + rw, "Not yet assessed", 14.0, scale, FontRole::UiBold, if light { (0x11, 0x18, 0x27) } else { (0xf3, 0xf6, 0xfc) });
        let (a2, _, _) = text.line_metrics(11.0, scale, FontRole::UiRegular);
        surf.draw_text(text, rx, y0 + s(24) + a2, rx + rw, "Assess CPU, RAM, GPU & storage", 11.0, scale, FontRole::UiRegular, if light { (0x4b, 0x55, 0x63) } else { (0x9c, 0xa3, 0xaf) });
        surf.draw_text(text, rx, y0 + s(52) + a2, rx + rw, "Run NFUA Performance Index", 11.5, scale, FontRole::UiBold, link);
    }

    hits.push(HitRect {
        id: "classic:perfcard".into(),
        x,
        y,
        w,
        h,
        cursor: CursorKind::Pointer,
    });
}

#[allow(dead_code)]
pub fn patch_notes_url() -> &'static str {
    PATCH_NOTES_URL
}

// ===========================================================================
// 5. ADVANCED DISPLAY PAGE WIDGETS (18-row telemetry, Lag Banner, Mode Switcher, VRR/Driver, Proton Cap)
// ===========================================================================

pub(crate) struct AdvTheme {
    pub(crate) modern: bool,
    pub(crate) light: bool,
    pub(crate) card_bg: (u8, u8, u8),
    pub(crate) card_alt: (u8, u8, u8),
    pub(crate) border: (u8, u8, u8),
    pub(crate) divider: (u8, u8, u8),
    pub(crate) text: (u8, u8, u8),
    pub(crate) dim: (u8, u8, u8),
    pub(crate) accent: (u8, u8, u8),
    pub(crate) accent_ink: (u8, u8, u8),
    pub(crate) ok: (u8, u8, u8),
    pub(crate) warn: (u8, u8, u8),
    pub(crate) err: (u8, u8, u8),
    pub(crate) btn_bg: (u8, u8, u8),
    pub(crate) btn_hover: (u8, u8, u8),
    pub(crate) field_bg: (u8, u8, u8),
    pub(crate) field_border: (u8, u8, u8),
    pub(crate) r_card: f32,
    pub(crate) r_input: f32,
}

impl AdvTheme {
    pub(crate) fn from_view(pal: &Palette, view: &RenderView<'_>, scale: f32) -> Self {
        let s = |v: i32| sc(v, scale);
        let modern = view.ui_style == theme::UiStyle::Modern;
        let light = view.apps_light;
        if modern {
            let mtok = ModernTokens::for_palette(view.modern_palette, light, view.accent_hex);
            let card_bg = mtok.card;
            let card_alt = mtok.card2;
            let accent = theme::ensure_visible_on_bg(mtok.accent, card_bg, 3.5);
            Self {
                modern: true,
                light,
                card_bg,
                card_alt,
                border: mtok.border,
                divider: blend_rgb(mtok.border, card_bg, 0.72),
                text: theme::ensure_visible_on_bg(mtok.text, card_bg, 4.5),
                dim: theme::ensure_visible_on_bg(mtok.muted, card_bg, 3.5),
                accent,
                accent_ink: theme::contrast_ink(accent),
                ok: theme::ensure_visible_on_bg(mtok.success, card_bg, 4.5),
                warn: theme::ensure_visible_on_bg(mtok.warning, card_bg, 4.5),
                err: theme::ensure_visible_on_bg(mtok.danger, card_bg, 4.5),
                btn_bg: mtok.card2,
                btn_hover: mtok.hover,
                field_bg: if light { (0xff, 0xff, 0xff) } else { mtok.canvas },
                field_border: mtok.border_strong,
                r_card: s(mtok.r_card) as f32,
                r_input: s(mtok.r_input) as f32,
            }
        } else {
            let card_bg = pal.card;
            let card_alt = if light {
                (0xea, 0xea, 0xea)
            } else {
                (0x16, 0x16, 0x16)
            };
            let accent = theme::ensure_visible_on_bg(pal.accent, card_bg, 3.5);
            Self {
                modern: false,
                light,
                card_bg,
                card_alt,
                border: pal.popup_border,
                divider: blend_rgb(pal.popup_border, card_bg, 0.55),
                text: theme::ensure_visible_on_bg(pal.text, card_bg, 4.5),
                dim: theme::ensure_visible_on_bg(pal.dim, card_bg, 3.5),
                accent,
                accent_ink: theme::contrast_ink(accent),
                ok: theme::ensure_visible_on_bg(pal.ok, card_bg, 4.5),
                warn: theme::ensure_visible_on_bg(pal.warn, card_bg, 4.5),
                err: theme::ensure_visible_on_bg(pal.err, card_bg, 4.5),
                btn_bg: pal.control,
                btn_hover: pal.button_hover,
                field_bg: pal.field,
                field_border: pal.field_border,
                r_card: 0.0,
                r_input: 0.0,
            }
        }
    }

    fn tone_color(&self, tone: Tone, bg: (u8, u8, u8)) -> (u8, u8, u8) {
        let base = match tone {
            Tone::Ok => self.ok,
            Tone::Warn => self.warn,
            Tone::Err => self.err,
            Tone::Dim => self.dim,
        };
        theme::ensure_visible_on_bg(base, bg, 4.5)
    }
}

pub(crate) fn draw_styled_card(surf: &mut ShmSurface, at: &AdvTheme, x: i32, y: i32, w: i32, h: i32, bg: (u8, u8, u8), bdr: (u8, u8, u8)) {
    if at.modern {
        fill_round_rect(surf, x, y, w, h, at.r_card, bg, 255);
        stroke_round_rect(surf, x, y, w, h, at.r_card, 1.0, bdr);
    } else {
        surf.fill_rect(x, y, w, h, bg);
        surf.stroke_rect(x, y, w, h, 1, bdr);
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_styled_btn(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    at: &AdvTheme,
    id: &str,
    label: &str,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    primary: bool,
    enabled: bool,
    hover_id: Option<&str>,
    scale: f32,
) {
    let s = |v: i32| sc(v, scale);
    let hov = enabled && hover_id == Some(id);
    let bg = if !enabled {
        blend_rgb(at.btn_bg, at.card_bg, 0.5)
    } else if primary {
        if hov {
            blend_rgb((255, 255, 255), at.accent, 0.12)
        } else {
            at.accent
        }
    } else if hov {
        at.btn_hover
    } else {
        at.btn_bg
    };
    let border = if !enabled {
        at.divider
    } else if primary {
        at.accent
    } else if hov {
        at.accent
    } else {
        at.border
    };
    let ink = if !enabled {
        theme::ensure_visible_on_bg(at.dim, bg, 2.5)
    } else if primary {
        at.accent_ink
    } else {
        theme::ensure_visible_on_bg(at.text, bg, 4.5)
    };
    if at.modern {
        fill_round_rect(surf, x, y, w, h, at.r_input, bg, 255);
        stroke_round_rect(surf, x, y, w, h, at.r_input, 1.0, border);
    } else {
        surf.fill_rect(x, y, w, h, bg);
        surf.stroke_rect(x, y, w, h, s(1).max(1), border);
    }
    let (a, _, lh) = text.line_metrics(13.5, scale, FontRole::UiRegular);
    let tw = text.measure_width(label, 13.5, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        x + (w - tw) / 2,
        y + (h - lh) / 2 + a,
        x + w - s(4),
        label,
        13.5,
        scale,
        FontRole::UiRegular,
        ink,
    );
    if enabled {
        hits.push(HitRect {
            id: id.into(),
            x,
            y,
            w,
            h,
            cursor: CursorKind::Pointer,
        });
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_styled_combo(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    at: &AdvTheme,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    label: &str,
    hovered: bool,
    scale: f32,
) {
    let s = |v: i32| sc(v, scale);
    let border = if hovered { at.accent } else { at.field_border };
    if at.modern {
        fill_round_rect(surf, x, y, w, h, at.r_input, at.field_bg, 255);
        stroke_round_rect(surf, x, y, w, h, at.r_input, if hovered { 1.5 } else { 1.0 }, border);
    } else {
        surf.fill_rect(x, y, w, h, at.field_bg);
        surf.stroke_rect(x, y, w, h, s(2).max(2), border);
    }
    let ink = theme::ensure_visible_on_bg(at.text, at.field_bg, 4.5);
    let (a, _, lh) = text.line_metrics(13.5, scale, FontRole::UiRegular);
    let el = text.elide_right(label, w - s(36), 13.5, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        x + s(10),
        y + (h - lh) / 2 + a,
        x + w - s(26),
        &el,
        13.5,
        scale,
        FontRole::UiRegular,
        ink,
    );
    draw_chevron_down(surf, x + w - s(16), y + h / 2, s(12), ink);
}

#[allow(clippy::too_many_arguments)]
fn render_adv_display_info(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    pal: &Palette,
    view: &RenderView<'_>,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
    scale: f32,
) -> i32 {
    let s = |v: i32| sc(v, scale);
    let vis = |yy: i32, hh: i32| yy + hh > 0 && yy < ph;
    let at = AdvTheme::from_view(pal, view, scale);

    let Some(info) = view.adv_display else {
        let ch = s(48);
        if vis(y, ch) {
            draw_styled_card(surf, &at, x, y, w, ch, at.card_bg, at.border);
            let (a, _, lh) = text.line_metrics(13.5, scale, FontRole::UiRegular);
            surf.draw_text(
                text,
                x + s(16),
                y + (ch - lh) / 2 + a,
                x + w - s(16),
                "Reading display, driver, EDID, and link health…",
                13.5,
                scale,
                FontRole::UiRegular,
                at.dim,
            );
        }
        return y + ch + s(12);
    };

    // 1. Input-Lag Summary Banner
    let tone_raw = match info.lag_tone {
        Tone::Ok => at.ok,
        Tone::Warn => at.warn,
        Tone::Err => at.err,
        Tone::Dim => at.dim,
    };
    let banner_bg = blend_rgb(tone_raw, at.card_bg, if at.light { 0.11 } else { 0.16 });
    let banner_bdr = blend_rgb(tone_raw, at.border, 0.55);
    let banner_ink = theme::ensure_visible_on_bg(tone_raw, banner_bg, 4.5);

    let mut banner_lines: Vec<String> = Vec::new();
    let max_bw = (w - s(38)).max(s(120));
    for para in info.lag_summary.lines() {
        let wrapped = wrap_lines(text, para, max_bw, 13.5, scale, FontRole::UiBold, 3);
        banner_lines.extend(wrapped);
    }
    if banner_lines.is_empty() {
        banner_lines.push(adv_display::NO_LAG_TEXT.to_string());
    }
    let (ba, _, blh) = text.line_metrics(13.5, scale, FontRole::UiBold);
    let line_step = blh + s(4);
    let banner_h = s(20) + (banner_lines.len() as i32) * line_step - s(4);

    if vis(y, banner_h) {
        draw_styled_card(surf, &at, x, y, w, banner_h, banner_bg, banner_bdr);
        let stripe_w = s(4).max(3);
        if at.modern {
            fill_round_rect(
                surf,
                x + s(4),
                y + s(6),
                stripe_w,
                (banner_h - s(12)).max(s(8)),
                (stripe_w as f32) * 0.5,
                tone_raw,
                255,
            );
        } else {
            surf.fill_rect(x, y, stripe_w, banner_h, tone_raw);
        }
        let mut by = y + s(10);
        for line in &banner_lines {
            let el = text.elide_right(line, max_bw, 13.5, scale, FontRole::UiBold);
            surf.draw_text(
                text,
                x + s(18),
                by + ba,
                x + w - s(14),
                &el,
                13.5,
                scale,
                FontRole::UiBold,
                banner_ink,
            );
            by += line_step;
        }
    }
    y += banner_h + s(12);

    // 2. 18-Row Display Information Table Card
    let label_w = s(212).min(w / 2);
    let val_x = x + s(16) + label_w;
    let val_w = (w - label_w - s(32)).max(s(120));
    let (ra, _, rlh) = text.line_metrics(13.0, scale, FontRole::UiRegular);
    let v_step = rlh + s(2);

    struct RowLayout<'a> {
        label: &'a str,
        lines: Vec<String>,
        tone: Option<Tone>,
        row_h: i32,
    }
    let mut row_layouts = Vec::with_capacity(info.rows.len());
    let mut card_h = s(8);
    for r in &info.rows {
        let mut wrapped = wrap_lines(text, &r.value, val_w, 13.0, scale, FontRole::UiRegular, 3);
        if wrapped.is_empty() {
            wrapped.push(adv_display::NA_TEXT.to_string());
        }
        let rh = ((wrapped.len() as i32) * v_step - s(2) + s(12)).max(s(28));
        card_h += rh;
        row_layouts.push(RowLayout {
            label: r.label,
            lines: wrapped,
            tone: r.tone,
            row_h: rh,
        });
    }
    card_h += s(6);

    if vis(y, card_h) {
        if at.modern {
            fill_round_rect(surf, x, y, w, card_h, at.r_card, at.card_bg, 255);
        } else {
            surf.fill_rect(x, y, w, card_h, at.card_bg);
        }
        let last_idx = row_layouts.len().saturating_sub(1);
        let mut ry = y + s(6);
        for (idx, rl) in row_layouts.iter().enumerate() {
            let row_bg = if idx % 2 == 1 { at.card_alt } else { at.card_bg };
            if ry + rl.row_h > 0 && ry < ph {
                if idx % 2 == 1 {
                    let is_last = idx == last_idx;
                    let fill_h = if at.modern && is_last {
                        (rl.row_h - s(4)).max(0)
                    } else {
                        rl.row_h
                    };
                    if fill_h > 0 {
                        surf.fill_rect(x + s(2), ry, w - s(4), fill_h, row_bg);
                    }
                }
                if idx > 0 {
                    surf.fill_rect(x + s(12), ry, w - s(24), 1, at.divider);
                }
                let lbl_col = theme::ensure_visible_on_bg(at.dim, row_bg, 3.5);
                let val_col = match rl.tone {
                    Some(t) => at.tone_color(t, row_bg),
                    None => theme::ensure_visible_on_bg(at.text, row_bg, 4.5),
                };
                let lbl_el = text.elide_right(rl.label, label_w - s(10), 13.0, scale, FontRole::UiRegular);
                surf.draw_text(
                    text,
                    x + s(14),
                    ry + s(6) + ra,
                    val_x - s(8),
                    &lbl_el,
                    13.0,
                    scale,
                    FontRole::UiRegular,
                    lbl_col,
                );
                let mut vy = ry + s(6);
                for (li, vline) in rl.lines.iter().enumerate() {
                    let shown = if li + 1 == rl.lines.len() {
                        text.elide_right(vline, val_w, 13.0, scale, FontRole::UiRegular)
                    } else {
                        vline.clone()
                    };
                    surf.draw_text(
                        text,
                        val_x,
                        vy + ra,
                        x + w - s(14),
                        &shown,
                        13.0,
                        scale,
                        FontRole::UiRegular,
                        val_col,
                    );
                    vy += v_step;
                }
            }
            ry += rl.row_h;
        }
        // Draw card border last so rounded corners stay crisp over zebra rows
        if at.modern {
            stroke_round_rect(surf, x, y, w, card_h, at.r_card, 1.0, at.border);
        } else {
            surf.stroke_rect(x, y, w, card_h, 1, at.border);
        }
    }
    y += card_h + s(10);

    // 3. Refresh + Verify link buttons + telemetry badge
    let btn_w = s(104);
    let ver_w = s(112);
    let btn_h = s(30);
    if vis(y, btn_h) {
        let lbl = if view.adv_loading { "Refreshing…" } else { "Refresh" };
        draw_styled_btn(
            surf,
            text,
            hits,
            &at,
            "advdisp:refresh",
            lbl,
            x,
            y,
            btn_w,
            btn_h,
            false,
            !view.adv_loading,
            view.hover_id,
            scale,
        );
        draw_styled_btn(
            surf,
            text,
            hits,
            &at,
            "advdisp:verify_link",
            "Verify link",
            x + btn_w + s(8),
            y,
            ver_w,
            btn_h,
            false,
            !view.adv_loading,
            view.hover_id,
            scale,
        );
        let ms_txt = if info.collect_ms < 1.0 {
            "< 1 ms".to_string()
        } else {
            format!("{:.0} ms", info.collect_ms)
        };
        let meta_txt = format!("{} fields · probed in {ms_txt}", info.rows.len());
        let (ma, _, mlh) = text.line_metrics(12.5, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            x + btn_w + s(8) + ver_w + s(14),
            y + (btn_h - mlh) / 2 + ma,
            x + w,
            &meta_txt,
            12.5,
            scale,
            FontRole::UiRegular,
            pal.dim,
        );
    }
    y += btn_h + s(6);
    if info.link.permission_denied && !info.link.verify_detail.is_empty() {
        y = draw_wrapped_dim(surf, text, x, y, w, ph, &info.link.verify_detail, 12.5, pal.warn, scale);
    }
    y + s(6)
}

#[allow(clippy::too_many_arguments)]
fn render_adv_display_mode(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    pal: &Palette,
    view: &RenderView<'_>,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
    scale: f32,
) -> i32 {
    let s = |v: i32| sc(v, scale);
    let vis = |yy: i32, hh: i32| yy + hh > 0 && yy < ph;
    let at = AdvTheme::from_view(pal, view, scale);

    let Some(info) = view.adv_display else {
        return y;
    };
    let active_outs: Vec<&adv_display::DisplayOutput> = info
        .outputs
        .iter()
        .filter(|o| o.current.is_some())
        .collect();
    let target_out = view
        .adv_sel_output
        .and_then(|name| info.outputs.iter().find(|o| o.output == name))
        .or_else(|| active_outs.first().copied())
        .or_else(|| info.outputs.first());

    let Some(out) = target_out else {
        return draw_wrapped_dim(
            surf,
            text,
            x,
            y,
            w,
            ph,
            "No connected display output found for mode switching.",
            13.0,
            pal.dim,
            scale,
        ) + s(6);
    };

    let exact = info.exact_xrandr_rates();
    let res_list = out.offered_resolutions(exact);
    let cur_mode = out.current.as_ref();
    let sel_res = view
        .adv_sel_res
        .filter(|r| res_list.contains(r))
        .or_else(|| cur_mode.map(|c| (c.w, c.h)))
        .or_else(|| res_list.first().copied());
    let rate_list = sel_res
        .map(|(rw, rh)| out.offered_rates(rw, rh, exact))
        .unwrap_or_default();
    let sel_rate = view
        .adv_sel_rate
        .filter(|r| rate_list.iter().any(|cand| (cand - r).abs() < 0.06))
        .or_else(|| {
            cur_mode.and_then(|c| {
                if Some((c.w, c.h)) == sel_res {
                    rate_list
                        .iter()
                        .copied()
                        .find(|r| (r - c.rate).abs() < 0.06)
                } else {
                    None
                }
            })
        })
        .or_else(|| rate_list.first().copied());

    let new_scale = |m: &Monitor| view.adv_sel_scales.get(&m.output).copied().unwrap_or(m.scale);
    let is_changed = match (cur_mode, sel_res, sel_rate) {
        (Some(c), Some((sw, sh)), Some(sr)) => {
            c.w != sw || c.h != sh || (c.rate - sr).abs() > 0.06
        }
        (None, Some(_), Some(_)) => true,
        _ => false,
    } || view.monitors.iter().any(|m| new_scale(m) != m.scale);

    let (la, _, llh) = text.line_metrics(14.5, scale, FontRole::UiRegular);
    let combo_h = s(32);

    // Optional multi-monitor selector
    if active_outs.len() > 1 {
        if vis(y, llh) {
            surf.draw_text(text, x, y + la, x + w, "Select a display", 14.5, scale, FontRole::UiRegular, pal.text);
        }
        y += llh + s(6);
        let cw = s(320).min(w);
        let disp_lbl = if !out.name.is_empty() {
            format!("{} ({})", out.name, out.output)
        } else {
            out.output.clone()
        };
        if vis(y, combo_h) {
            let hid = "choice:advdisp_output";
            draw_styled_combo(surf, text, &at, x, y, cw, combo_h, &disp_lbl, view.hover_id == Some(hid), scale);
            hits.push(HitRect { id: hid.into(), x, y, w: cw, h: combo_h, cursor: CursorKind::Pointer });
        }
        y += combo_h + s(12);
    }

    // Scale of this one monitor
    if let Some(m) = view.monitors.iter().find(|m| m.output == out.output) {
        if vis(y, llh) {
            surf.draw_text(text, x, y + la, x + w, "Scale of this display", 14.5, scale, FontRole::UiRegular, pal.text);
        }
        y += llh + s(6);
        if vis(y, combo_h) {
            let hid = "choice:advdisp_scale";
            let lbl = format!("{:.0}%", new_scale(m) * 100.0);
            let cw = s(170).min(w);
            draw_styled_combo(surf, text, &at, x, y, cw, combo_h, &lbl, view.hover_id == Some(hid), scale);
            hits.push(HitRect { id: hid.into(), x, y, w: cw, h: combo_h, cursor: CursorKind::Pointer });
        }
        y += combo_h + s(6);
        let note = "The desktop is drawn at the largest scale; displays with a smaller one are scaled down by the graphics card.";
        y = draw_wrapped_dim(surf, text, x, y, w, ph, note, 12.5, pal.dim, scale) + s(10);
    }

    // Resolution & Refresh Rate side-by-side when wide enough
    let res_w = s(270).min(w);
    let rate_w = s(170).min(w);
    let side_by_side = w >= res_w + rate_w + s(130);

    let best_res = res_list.first().copied();
    let res_lbl = match sel_res {
        Some((rw, rh)) => {
            if Some((rw, rh)) == best_res {
                format!("{rw} × {rh} (Recommended)")
            } else {
                format!("{rw} × {rh}")
            }
        }
        None => adv_display::NA_TEXT.into(),
    };
    let rate_lbl = sel_rate
        .map(adv_display::format_rate)
        .unwrap_or_else(|| adv_display::NA_TEXT.into());

    if side_by_side {
        let rx2 = x + res_w + s(16);
        if vis(y, llh) {
            surf.draw_text(text, x, y + la, x + res_w, "Display resolution", 14.5, scale, FontRole::UiRegular, pal.text);
            surf.draw_text(text, rx2, y + la, x + w, "Refresh rate", 14.5, scale, FontRole::UiRegular, pal.text);
        }
        y += llh + s(6);
        if vis(y, combo_h) {
            let hid_res = "choice:advdisp_res";
            draw_styled_combo(surf, text, &at, x, y, res_w, combo_h, &res_lbl, view.hover_id == Some(hid_res), scale);
            hits.push(HitRect { id: hid_res.into(), x, y, w: res_w, h: combo_h, cursor: CursorKind::Pointer });

            let hid_rate = "choice:advdisp_rate";
            draw_styled_combo(surf, text, &at, rx2, y, rate_w, combo_h, &rate_lbl, view.hover_id == Some(hid_rate), scale);
            hits.push(HitRect { id: hid_rate.into(), x: rx2, y, w: rate_w, h: combo_h, cursor: CursorKind::Pointer });

            let mut next_x = rx2 + rate_w + s(12);
            if info.link.dsc_active {
                let dsc_w = s(52);
                let pill_bg = blend_rgb(at.warn, at.card_bg, 0.22);
                let pill_ink = theme::ensure_visible_on_bg(at.warn, pill_bg, 4.5);
                fill_round_rect(surf, next_x, y + s(5), dsc_w, s(22), s(6) as f32, pill_bg, 255);
                let (pa, _, plh) = text.line_metrics(11.5, scale, FontRole::UiBold);
                let pw_t = text.measure_width("DSC", 11.5, scale, FontRole::UiBold);
                surf.draw_text(text, next_x + (dsc_w - pw_t) / 2, y + s(5) + (s(22) - plh) / 2 + pa, next_x + dsc_w, "DSC", 11.5, scale, FontRole::UiBold, pill_ink);
                next_x += dsc_w + s(10);
            }
            let apply_w = s(92);
            draw_styled_btn(
                surf,
                text,
                hits,
                &at,
                "advdisp:apply_mode",
                "Apply",
                next_x,
                y,
                apply_w,
                combo_h,
                is_changed,
                is_changed,
                view.hover_id,
                scale,
            );
        }
        y += combo_h + s(10);
    } else {
        if vis(y, llh) {
            surf.draw_text(text, x, y + la, x + w, "Display resolution", 14.5, scale, FontRole::UiRegular, pal.text);
        }
        y += llh + s(6);
        if vis(y, combo_h) {
            let hid_res = "choice:advdisp_res";
            draw_styled_combo(surf, text, &at, x, y, res_w, combo_h, &res_lbl, view.hover_id == Some(hid_res), scale);
            hits.push(HitRect { id: hid_res.into(), x, y, w: res_w, h: combo_h, cursor: CursorKind::Pointer });
        }
        y += combo_h + s(10);
        if vis(y, llh) {
            surf.draw_text(text, x, y + la, x + w, "Refresh rate", 14.5, scale, FontRole::UiRegular, pal.text);
        }
        y += llh + s(6);
        if vis(y, combo_h) {
            let hid_rate = "choice:advdisp_rate";
            draw_styled_combo(surf, text, &at, x, y, rate_w, combo_h, &rate_lbl, view.hover_id == Some(hid_rate), scale);
            hits.push(HitRect { id: hid_rate.into(), x, y, w: rate_w, h: combo_h, cursor: CursorKind::Pointer });
            draw_styled_btn(
                surf,
                text,
                hits,
                &at,
                "advdisp:apply_mode",
                "Apply",
                x + rate_w + s(12),
                y,
                s(92),
                combo_h,
                is_changed,
                is_changed,
                view.hover_id,
                scale,
            );
        }
        y += combo_h + s(10);
    }

    let note_txt = if info.backend == "nvidia" {
        "Applied via CurrentMetaMode (preserving rotation and AllowGSYNCCompatible=Off while VRR is off)."
    } else {
        "Applied via xrandr for the selected display output."
    };
    y = draw_wrapped_dim(surf, text, x, y, w, ph, note_txt, 12.5, pal.dim, scale);

    if !view.adv_mode_msg.is_empty() {
        let msg_col = if view.adv_mode_msg.starts_with("Applied")
            || view.adv_mode_msg.starts_with("The previous display settings are")
            || view.adv_mode_msg.starts_with("Link verified")
        {
            pal.ok
        } else if view.adv_mode_msg.starts_with("Dry-run")
            || view.adv_mode_msg.starts_with("Link probe:")
            || view.adv_mode_msg.starts_with("Link status:")
            || view.adv_mode_msg.contains("EDID verified on /dev/i2c-")
        {
            pal.warn
        } else {
            pal.err
        };
        y = draw_wrapped_dim(surf, text, x, y + s(4), w, ph, view.adv_mode_msg, 13.0, msg_col, scale);
    }
    y + s(8)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_live_toggle_block(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    pal: &Palette,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
    hit_id: &str,
    label: &str,
    on: bool,
    desc: &str,
    details: Option<&str>,
    show_details: bool,
    scale: f32,
) -> i32 {
    let s = |v: i32| sc(v, scale);
    let vis = |yy: i32, hh: i32| yy + hh > 0 && yy < ph;
    y += s(8);
    let (la, _, llh) = text.line_metrics(15.0, scale, FontRole::UiRegular);
    if vis(y, llh) {
        surf.draw_text(text, x, y + la, x + w, label, 15.0, scale, FontRole::UiRegular, pal.text);
    }
    y += llh + s(6);
    let sw_w = s(44);
    let sw_h = s(20);
    if vis(y, sw_h + s(4)) {
        draw_toggle_switch(surf, x, y, scale, on, true, pal.accent, pal.text, pal.light);
        let (sa, _, slh) = text.line_metrics(14.5, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            x + sw_w + s(12),
            y + (sw_h - slh) / 2 + sa,
            x + w,
            if on { "On" } else { "Off" },
            14.5,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        hits.push(HitRect {
            id: hit_id.into(),
            x,
            y: y - s(2),
            w: sw_w + s(56),
            h: sw_h + s(4),
            cursor: CursorKind::Pointer,
        });
    }
    y += sw_h + s(6);
    if !desc.is_empty() {
        y = draw_wrapped_dim(surf, text, x, y, w, ph, desc, 13.0, pal.dim, scale);
    }
    if show_details {
        if let Some(det) = details {
            y = draw_wrapped_dim(surf, text, x, y, w, ph, det, 12.0, pal.dim, scale);
        }
    }
    y + s(8)
}

#[allow(clippy::too_many_arguments)]
fn render_adv_display_driver(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    pal: &Palette,
    view: &RenderView<'_>,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
    scale: f32,
) -> i32 {
    let s = |v: i32| sc(v, scale);
    let vis = |yy: i32, hh: i32| yy + hh > 0 && yy < ph;
    let Some(info) = view.adv_display else {
        return y;
    };

    if info.vrr_supported {
        y += s(14);
        let (ha, _, hlh) = text.line_metrics(20.0, scale, FontRole::UiRegular);
        if vis(y, hlh) {
            surf.draw_text(text, x, y + ha, x + w, "Variable refresh rate", 20.0, scale, FontRole::UiRegular, pal.text);
        }
        y += hlh + s(6);
        let vrr_det = if info.xorg_vrr_blocked {
            "Stored in: X server state (blocked at startup by xorg.conf.d) · Applied by: gsync on | off"
        } else {
            "Stored in: X server / display driver VRR state · Applied at once"
        };
        y = draw_live_toggle_block(
            surf,
            text,
            hits,
            pal,
            x,
            y,
            w,
            ph,
            "advdisp:toggle_vrr",
            "Variable refresh rate",
            info.vrr_on,
            "The monitor's own variable-refresh switch (in its menu) must match. Changing that switch while the desktop runs can black out the screen.",
            Some(vrr_det),
            view.show_details,
            scale,
        );
    }

    if info.nvidia_active && info.has_nvidia_settings {
        y += s(14);
        let (ha, _, hlh) = text.line_metrics(20.0, scale, FontRole::UiRegular);
        if vis(y, hlh) {
            surf.draw_text(text, x, y + ha, x + w, "Driver", 20.0, scale, FontRole::UiRegular, pal.text);
        }
        y += hlh + s(6);

        let vsync_det = format!(
            "Stored in: X server state (nvidia-settings -a SyncToVBlank) · {}",
            info.nv_persistence_note
        );
        y = draw_live_toggle_block(
            surf,
            text,
            hits,
            pal,
            x,
            y,
            w,
            ph,
            "advdisp:toggle_vsync",
            "Sync to VBlank",
            info.sync_to_vblank.unwrap_or(false),
            "The driver's V-Sync for OpenGL programs that leave the choice to the driver. A program's or game's own V-Sync setting wins.",
            Some(&vsync_det),
            view.show_details,
            scale,
        );

        let flip_det = format!(
            "Stored in: X server state (nvidia-settings -a AllowFlipping) · {}",
            info.nv_persistence_note
        );
        y = draw_live_toggle_block(
            surf,
            text,
            hits,
            pal,
            x,
            y,
            w,
            ph,
            "advdisp:toggle_flipping",
            "Allow Flipping",
            info.allow_flipping.unwrap_or(true),
            "Lets full-screen OpenGL programs hand their frames straight to the screen (page flipping) instead of copying them: less lag. Leave it on.",
            Some(&flip_det),
            view.show_details,
            scale,
        );
    }

    // Colour Space, Colour Range, and Bit Depth / Dithering controls
    {
        let at = AdvTheme::from_view(pal, view, scale);
        y += s(14);
        let (ha, _, hlh) = text.line_metrics(20.0, scale, FontRole::UiRegular);
        if vis(y, hlh) {
            surf.draw_text(text, x, y + ha, x + w, "Colour & Bit Depth", 20.0, scale, FontRole::UiRegular, pal.text);
        }
        y += hlh + s(6);
        let (la, _, llh) = text.line_metrics(14.5, scale, FontRole::UiRegular);
        let cw = s(240).min(w);
        let ch = s(32);

        let cs_lbl = match info.link.color_space_code.as_str() {
            "2" => "YCbCr 4:4:4",
            "1" => "YCbCr 4:2:2",
            _ => "RGB",
        };
        let cr_lbl = match info.link.color_range_code.as_str() {
            "1" => "Limited (16–235)",
            _ => "Full (0–255)",
        };
        let bd_lbl = if info.nvidia_active && info.has_nvidia_settings {
            match info.link.dither_depth_code.as_str() {
                "1" => "6-bit",
                "2" => "8-bit",
                "3" => "10-bit",
                _ => "Auto",
            }
            .to_string()
        } else {
            format!("{}-bit", info.link.max_bpc_prop.unwrap_or(8))
        };

        for (hid, title, cur_lbl) in [
            ("choice:advdisp_colorspace", "Colour space", cs_lbl),
            ("choice:advdisp_colorrange", "Colour range", cr_lbl),
            ("choice:advdisp_bitdepth", "Bit depth / Dithering depth", bd_lbl.as_str()),
        ] {
            if vis(y, llh) {
                surf.draw_text(text, x, y + la, x + w, title, 14.5, scale, FontRole::UiRegular, pal.text);
            }
            y += llh + s(6);
            if vis(y, ch) {
                draw_styled_combo(surf, text, &at, x, y, cw, ch, cur_lbl, view.hover_id == Some(hid), scale);
                hits.push(HitRect { id: hid.into(), x, y, w: cw, h: ch, cursor: CursorKind::Pointer });
            }
            y += ch + s(10);
        }
    }

    y
}

#[allow(clippy::too_many_arguments)]
fn render_proton_frame_cap(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    pal: &Palette,
    view: &RenderView<'_>,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
    scale: f32,
) -> i32 {
    let s = |v: i32| sc(v, scale);
    let vis = |yy: i32, hh: i32| yy + hh > 0 && yy < ph;
    let at = AdvTheme::from_view(pal, view, scale);

    y += s(8);
    let (la, _, llh) = text.line_metrics(15.0, scale, FontRole::UiRegular);
    if vis(y, llh) {
        surf.draw_text(
            text,
            x,
            y + la,
            x + w,
            "Frame cap for games (Proton)",
            15.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
    }
    y += llh + s(6);

    let cap_val = view.adv_display.map(|d| d.proton_cap).unwrap_or(0);
    let bh = s(30);
    let btn10_w = s(40);
    let btn1_w = s(30);
    let box_w = s(96);

    if vis(y, bh) {
        let mut cx = x;
        draw_styled_btn(surf, text, hits, &at, "advdisp:cap_dec10", "−10", cx, y, btn10_w, bh, false, cap_val > 0, view.hover_id, scale);
        cx += btn10_w + s(4);
        draw_styled_btn(surf, text, hits, &at, "advdisp:cap_dec", "−", cx, y, btn1_w, bh, false, cap_val > 0, view.hover_id, scale);
        cx += btn1_w + s(4);

        if at.modern {
            fill_round_rect(surf, cx, y, box_w, bh, at.r_input, at.field_bg, 255);
            stroke_round_rect(surf, cx, y, box_w, bh, at.r_input, 1.0, at.field_border);
        } else {
            surf.fill_rect(cx, y, box_w, bh, at.field_bg);
            surf.stroke_rect(cx, y, box_w, bh, s(2).max(2), at.field_border);
        }
        let val_s = if cap_val == 0 {
            "0 (Off)".to_string()
        } else {
            format!("{cap_val}")
        };
        let ink = theme::ensure_visible_on_bg(at.text, at.field_bg, 4.5);
        let (va, _, vlh) = text.line_metrics(13.5, scale, FontRole::UiRegular);
        let vw = text.measure_width(&val_s, 13.5, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            cx + (box_w - vw) / 2,
            y + (bh - vlh) / 2 + va,
            cx + box_w - s(4),
            &val_s,
            13.5,
            scale,
            FontRole::UiRegular,
            ink,
        );
        cx += box_w + s(4);

        draw_styled_btn(surf, text, hits, &at, "advdisp:cap_inc", "+", cx, y, btn1_w, bh, false, cap_val < 1000, view.hover_id, scale);
        cx += btn1_w + s(4);
        draw_styled_btn(surf, text, hits, &at, "advdisp:cap_inc10", "+10", cx, y, btn10_w, bh, false, cap_val < 1000, view.hover_id, scale);
        cx += btn10_w + s(12);

        surf.draw_text(
            text,
            cx,
            y + (bh - vlh) / 2 + va,
            x + w,
            "fps",
            13.5,
            scale,
            FontRole::UiRegular,
            pal.dim,
        );
    }
    y += bh + s(6);
    y = draw_wrapped_dim(
        surf,
        text,
        x,
        y,
        w,
        ph,
        "For games run through Proton (DXVK and VKD3D); native Linux games are not affected. 0 = no cap; otherwise 30 to 1000.",
        13.0,
        pal.dim,
        scale,
    );
    if view.show_details {
        y = draw_wrapped_dim(
            surf,
            text,
            x,
            y,
            w,
            ph,
            "Stored in: ~/.config/environment.d/proton-fps-limit.conf → DXVK_FRAME_RATE, VKD3D_FRAME_RATE · Applied to games started after the next login",
            12.0,
            pal.dim,
            scale,
        );
    }
    y + s(8)
}

#[cfg(test)]
pub(crate) mod toast_tests {
    use super::*;

    pub(crate) const PROBE: &str = "Link probe: EDID verified on /dev/i2c-5; live HDMI SCDC register probe unavailable on this GPU I2C bridge (using EDID-declared TMDS character rate and FRL capability only)";

    /// Fixed 7 px per character: wrapping is checked without fonts.
    fn mono(t: &str) -> i32 {
        t.chars().count() as i32 * 7
    }

    fn words(lines: &[String]) -> Vec<String> {
        lines.iter().flat_map(|l| l.split_whitespace().map(str::to_string)).collect()
    }

    #[test]
    fn long_diagnostic_wraps_on_word_boundaries_without_truncation() {
        assert!(PROBE.chars().count() >= 160, "a 160+ character diagnostic");
        let max_w = 70 * 7;
        let lines = wrap_toast_text(&mut mono, PROBE, max_w, TOAST_MAX_LINES);
        assert!((2..=3).contains(&lines.len()), "{lines:?}");
        assert!(lines.iter().all(|l| mono(l) <= max_w), "{lines:?}");
        assert!(lines.iter().all(|l| !l.contains('…')), "nothing cut: {lines:?}");
        // Every word comes back whole and in order: no break in the middle of a word.
        let orig: Vec<String> = PROBE.split_whitespace().map(str::to_string).collect();
        assert_eq!(words(&lines), orig);
        assert!(lines.concat().contains("(using"), "the tail the old one-line toast lost");
    }

    #[test]
    fn short_message_stays_on_one_line() {
        let lines = wrap_toast_text(&mut mono, "Display settings saved", 400, TOAST_MAX_LINES);
        assert_eq!(lines, vec!["Display settings saved".to_string()]);
    }

    #[test]
    fn overflow_ends_with_an_ellipsis_after_a_whole_word() {
        let max_w = 30 * 7;
        let lines = wrap_toast_text(&mut mono, PROBE, max_w, 2);
        assert_eq!(lines.len(), 2);
        let last = lines.last().unwrap();
        assert!(last.ends_with('…') && mono(last) <= max_w, "{lines:?}");
        let stem = last.trim_end_matches('…');
        let orig: Vec<&str> = PROBE.split_whitespace().collect();
        let got: Vec<&str> = lines[0].split_whitespace().chain(stem.split_whitespace()).collect();
        assert_eq!(got, orig[..got.len()].to_vec(), "only whole words before the …");
    }

    #[test]
    fn overlong_single_words_are_split_to_fit() {
        let path = "/sys/devices/pci0000:00/0000:00:03.1/0000:0b:00.0/drm/card1/card1-HDMI-A-1/i2c-5";
        let lines = wrap_toast_text(&mut mono, path, 20 * 7, TOAST_MAX_LINES);
        assert!(lines.iter().all(|l| mono(l) <= 20 * 7), "{lines:?}");
        assert_eq!(lines.len(), 3);
        assert!(lines[2].ends_with('…'));
        assert!(wrap_toast_text(&mut mono, "", 100, 3).is_empty());
        assert_eq!(wrap_toast_text(&mut mono, "word", 0, 0).len(), 1, "never panics on zero sizes");
    }

    #[test]
    fn toast_height_grows_with_lines_and_stays_in_the_pane() {
        let Some(mut text) = TextEngine::new(None) else { return };
        for scale in [1.0_f32, 2.0] {
            let s = |v: i32| sc(v, scale);
            let one = status_toast_layout(&mut text, "Saved", s(700), s(800), scale);
            assert_eq!(one.lines.len(), 1);
            let long = status_toast_layout(&mut text, PROBE, s(560), s(800), scale);
            assert!((2..=3).contains(&long.lines.len()), "{:?}", long.lines);
            assert!(long.h > one.h);
            assert!(long.lines.iter().all(|l| !l.contains('…')), "{:?}", long.lines);
            // A very short pane keeps the toast to a strip and ends it with "…".
            let short = status_toast_layout(&mut text, PROBE, s(560), s(90), scale);
            assert_eq!(short.lines.len(), 1);
            assert!(short.h <= s(90));
        }
    }
}
