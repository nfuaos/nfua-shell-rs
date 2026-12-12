//! Main X11 window for Devices and Printers (`nfua-devices-rs`):
//! Modernized with the official NFUA OS **C6 — Titanium Neon** (Code C Plush Shapes)
//! design system via `nfua_common_rs::modern_ui` at 100–200% HiDPI.
//!
//! Uses `nfua-common-rs` toolkit modules:
//! - `modern_ui` (`ModernTokens`, rounded pills/cards, top specular highlights, toggle switches)
//! - `window_geom` (drift-free outer geometry persistence + zero-flicker placement)
//! - `xcursor::CursorManager` (themed HiDPI Xcursors)
//! - `wheel::WheelCoalescer::dir_from_button` (natural per-event list scrolling)
//! - `context_menu` (RAII grab right-click tile & space menus)
//! - `dialogs` (confirm, about with strict 90° sharp 3x3 NFUA logo, keyboard shortcuts)

use crate::actions::{self, PerformAction};
use crate::dbus_ops::{self, APP, TITLE};
use crate::dialogs_ui::{
    self, draw_button, draw_chevron, draw_pill_badge, draw_text_line, draw_tinted_card,
    draw_toggle_pill, wrap_lines, ButtonStyle, DialogOutcome, Palette, Rect,
};
use crate::hw::{Page, Tile, SECTIONS};
use crate::icons::Pictures;
use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use nfua_common_rs::config::{self, FileSig};
use nfua_common_rs::context_menu::{show_context_menu_with_expose, MenuItem};
use nfua_common_rs::dialogs::{self as common_dialogs, AboutInfo, ConfirmOpts};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::ipc::LineServer;
use nfua_common_rs::modern_ui::{
    draw_card, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::{
    detect_scale_strict, PhysicalKeys, ShmSurface, XK_DELETE, XK_DOWN, XK_ESCAPE, XK_LEFT,
    XK_RETURN, XK_RIGHT, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::{self, ThemeMode, ThemeTarget};
use nfua_common_rs::wheel::WheelCoalescer;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use nfua_common_rs::scrollbar::clamp_len;
use nfua_common_rs::xkb;
use nfua_common_rs::inotify::FileWatcher;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, EventMask, KeyButMask, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

const XK_BACKSPACE: u32 = 0xff08;

const XK_F1: u32 = 0xffbe;
const XK_F5: u32 = 0xffc2;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_E_LOW: u32 = b'e' as u32;
const XK_F_LOW: u32 = b'f' as u32;
const XK_W_LOW: u32 = b'w' as u32;
const XK_A_LOW: u32 = b'a' as u32;

const COMMANDS: &[(&str, &str)] = &[
    ("add_found", "Add this printer"),
    ("import_media", "Import photos and videos"),
    ("open_device", "Open"),
    ("eject", "Eject"),
    ("see_printing", "See what's printing"),
    ("prefs", "Printing preferences"),
    ("set_default", "Set as default printer"),
    ("connect", "Connect"),
    ("disconnect", "Disconnect"),
    ("remove", "Remove device"),
];

pub fn state_file() -> PathBuf {
    paths::app_dir(XdgKind::Config, APP)
        .unwrap_or_else(|_| PathBuf::from("/tmp"))
        .join("state.json")
}

#[derive(Debug, Clone, Default)]
pub struct HitMap {
    pub refresh_btn: Rect,
    pub search_box: Rect,
    pub search_clear: Option<Rect>,
    pub cmd_btns: Vec<(String, Rect, bool)>, // (key, rect, enabled)
    pub body_rect: Rect,
    pub sb_track: Option<Rect>,
    pub sb_thumb: Option<Rect>,
    pub group_headers: Vec<(String, Rect)>,
    pub turn_off_btn: Option<Rect>,
    pub turn_on_btn: Option<Rect>,
    pub print_toggle_on_btn: Option<Rect>,
    pub tiles: Vec<(String, Rect)>, // (tile_id, rect)
    /// Every laid-out tile (also the ones scrolled out of view): (tile_id, top, bottom) in
    /// window pixels at scroll 0, so keyboard selection can scroll a hidden tile into view.
    pub tile_spans: Vec<(String, i32, i32)>,
    pub content_h: i32,
}

/// Which hoverable element sits under the pointer. Pointer motion repaints the whole
/// (4K) window only when this changes, not on every motion event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HoverSig {
    in_body: bool,
    tile: Option<usize>,
    cmd: Option<usize>,
    group: Option<usize>,
    flags: u8,
}

impl HitMap {
    pub fn hover_sig(&self, x: i32, y: i32) -> HoverSig {
        let hit = |r: Option<Rect>| r.is_some_and(|r| r.contains(x, y));
        let flags = [
            self.refresh_btn.contains(x, y),
            self.search_box.contains(x, y),
            hit(self.search_clear),
            hit(self.turn_off_btn),
            hit(self.turn_on_btn),
            hit(self.print_toggle_on_btn),
            hit(self.sb_thumb),
        ]
        .iter()
        .enumerate()
        .fold(0u8, |acc, (i, &on)| acc | (u8::from(on) << i));
        HoverSig {
            in_body: self.body_rect.contains(x, y),
            tile: self.tiles.iter().position(|(_, r)| r.contains(x, y)),
            cmd: self.cmd_btns.iter().position(|(_, r, _)| r.contains(x, y)),
            group: self.group_headers.iter().position(|(_, r)| r.contains(x, y)),
            flags,
        }
    }
}

pub struct AppState {
    pub page: Option<Page>,
    pub selected_id: Option<String>,
    pub filter: String,
    pub search_focused: bool,
    pub folded: HashSet<String>,
    pub scroll_y: i32,
    pub status_msg: String,
    pub loading: bool,
    pub refresh_queued: bool,
    /// Background actions whose result has not come back yet (keeps the loop polling).
    pub actions_inflight: usize,
    pub light: bool,
    pub accent: (u8, u8, u8),
    pub scale: f32,
    pub hover_x: i32,
    pub hover_y: i32,
    pub last_click_tile: Option<(String, Instant)>,
    pub sb_drag_offset: Option<i32>,
    pub painted: bool,
    pub initial_where: String,
}

impl AppState {
    pub fn new(scale: f32, light: bool, accent: (u8, u8, u8), initial_where: String) -> Self {
        let mut folded = HashSet::new();
        let st = config::read(&state_file());
        if let Some(arr) = st.get("folded").and_then(Value::as_array) {
            for v in arr {
                if let Some(k) = v.as_str() {
                    folded.insert(k.to_string());
                }
            }
        }
        Self {
            page: None,
            selected_id: None,
            filter: String::new(),
            search_focused: false,
            folded,
            scroll_y: 0,
            status_msg: String::new(),
            loading: false,
            refresh_queued: false,
            actions_inflight: 0,
            light,
            accent,
            scale,
            hover_x: -1,
            hover_y: -1,
            last_click_tile: None,
            sb_drag_offset: None,
            painted: false,
            initial_where,
        }
    }

    pub fn palette(&self) -> Palette {
        Palette::for_mode(self.light, self.accent)
    }

    pub fn visible_tiles(&self) -> Vec<&Tile> {
        let Some(ref p) = self.page else {
            return Vec::new();
        };
        let f = self.filter.trim().to_lowercase();
        p.tiles
            .iter()
            .filter(|t| {
                f.is_empty()
                    || matches_filter(&t.name, &f)
                    || matches_filter(t.category(), &f)
                    || matches_filter(i18n::tr_dyn(t.category()).as_ref(), &f)
                    || matches_filter(&t.manufacturer, &f)
            })
            .collect()
    }

    /// Tile ids in the order the arrow keys walk them: section by section as drawn,
    /// skipping folded groups (their tiles are not on screen and cannot be revealed).
    pub fn nav_ids(&self) -> Vec<String> {
        let vis = self.visible_tiles();
        SECTIONS
            .iter()
            .filter(|(key, _)| !self.folded.contains(*key))
            .flat_map(|(key, _)| {
                vis.iter()
                    .filter(move |t| t.section == *key)
                    .map(|t| t.id.clone())
            })
            .collect()
    }

    pub fn current_tile(&self) -> Option<&Tile> {
        let sid = self.selected_id.as_deref()?;
        self.page.as_ref()?.by_id(sid)
    }

    pub fn status_json(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("visible".into(), Value::Bool(true));
        m.insert("painted".into(), Value::Bool(self.painted));
        m.insert(
            "tiles".into(),
            Value::from(self.page.as_ref().map(|p| p.tiles.len()).unwrap_or(0)),
        );
        m.insert(
            "counts".into(),
            json!(self.page.as_ref().map(Page::counts).unwrap_or_default()),
        );
        m.insert(
            "selected".into(),
            match &self.selected_id {
                Some(s) => Value::String(s.clone()),
                None => Value::Null,
            },
        );
        m.insert("loading".into(), Value::Bool(self.loading));
        m.insert("busy".into(), Value::from(if self.loading { 1 } else { 0 }));
        m.insert(
            "print_service".into(),
            self.page
                .as_ref()
                .map(|p| Value::String(p.printing.service.clone()))
                .unwrap_or(Value::Null),
        );
        m.insert(
            "bluetooth".into(),
            self.page
                .as_ref()
                .map(|p| Value::String(p.bt.state.clone()))
                .unwrap_or(Value::Null),
        );
        for (k, v) in theme::status_fields(ThemeTarget::Apps) {
            m.insert(k, v);
        }
        m
    }
}

fn draw_search_icon(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    sz: i32,
    stroke: i32,
    col: (u8, u8, u8),
) {
    let lens = ((sz as f32) * 0.72).round().max(6.0) as i32;
    stroke_rounded_rect(surf, x, y, lens, lens, lens / 2, stroke, col);
    let hx0 = x + lens - stroke - 1;
    let hy0 = y + lens - stroke - 1;
    let steps = (sz - lens + 2).max(3);
    for i in 0..steps {
        surf.fill_rect(hx0 + i, hy0 + i, stroke, stroke, col);
    }
}

/// Deterministic renderer for the Devices and Printers main window (used both live and in visual tests).
///
/// Renders scrollable body cards first, then paints top chrome (Header + Command bar) and
/// bottom chrome (Details card + Status bar) on top for guaranteed zero scroll bleed.
pub fn render_main_window(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pics: &mut Pictures,
    st: &mut AppState,
    w: u32,
    h: u32,
) -> HitMap {
    let sc = st.scale;
    let s = |v: i32| ((v as f32) * sc).round() as i32;
    let pal = st.palette();
    let wi = w as i32;
    let hi = h as i32;
    let bdr = s(1).max(1);
    let mut hits = HitMap::default();

    let addr_h = s(44);
    let bar_y = addr_h;
    let bar_h = s(42);
    let status_h = s(24);
    let pane_h = s(100);
    let pane_y = hi - status_h - pane_h;
    let body_y = bar_y + bar_h;
    let body_h = (pane_y - body_y).max(s(60));
    let sb_w = s(12);

    surf.clear(pal.content);
    hits.body_rect = Rect::new(0, body_y, wi, body_h);

    let vis_tiles: Vec<Tile> = st.visible_tiles().into_iter().cloned().collect();
    let cur_tile = st.current_tile().cloned();

    // -----------------------------------------------------------------
    // 1. Scrollable Groups Body (rendered first so chrome clips cleanly)
    // -----------------------------------------------------------------
    let pad_x = s(16);
    let pad_y = s(12);
    let cell_w = s(134);
    let cell_h = s(132);
    let view_w = (wi - sb_w - 2 * pad_x).max(cell_w);
    let cols = (view_w / cell_w).max(1);
    let printing_svc = st
        .page
        .as_ref()
        .map(|p| p.printing.service.clone())
        .unwrap_or_default();

    let hdr_h = s(32);
    let banner_msg = match printing_svc.as_str() {
        "off" => i18n::tr("Printing is off. Printers found on the network or on USB are listed; turning printing on sets them up, and your printers and their documents show again."),
        "missing" => i18n::tr("The print service (CUPS) is not installed on this PC."),
        _ => i18n::tr("The print service cannot be read."),
    };
    let turn_on_lbl = i18n::tr("Turn on printing");
    let turn_on_bw = text.measure_width(turn_on_lbl, 12.0, sc, FontRole::UiBold) + s(24);
    let max_banner_w = wi - 2 * pad_x - sb_w - s(4);
    let max_banner_text = if printing_svc == "off" {
        (max_banner_w - turn_on_bw - s(40)).max(s(120))
    } else {
        (max_banner_w - s(30)).max(s(120))
    };
    let (_, _, banner_lh) = text.line_metrics(11.5, sc, FontRole::UiRegular);
    let banner_lines_est = wrap_lines(text, banner_msg, max_banner_text, 11.5, sc, FontRole::UiRegular, 4);
    let banner_h = (banner_lines_est.len().max(1) as i32 * banner_lh + s(20)).max(s(52));
    let mut total_h = pad_y;
    for &(sec_key, _sec_title) in SECTIONS {
        let count = vis_tiles.iter().filter(|t| t.section == sec_key).count();
        let show = count > 0
            || sec_key == "printers"
            || (sec_key == "devices" && st.filter.trim().is_empty());
        if !show {
            continue;
        }
        total_h += hdr_h;
        let open = !st.folded.contains(sec_key);
        if open {
            if sec_key == "printers" && !printing_svc.is_empty() && printing_svc != "on" {
                total_h += banner_h + s(8);
            }
            if count > 0 {
                let rows = ((count as i32) + cols - 1) / cols;
                total_h += rows * cell_h + s(6);
            }
        }
        total_h += s(10);
    }
    if !st.filter.trim().is_empty() && vis_tiles.is_empty() {
        total_h += s(36);
    }
    total_h += pad_y;
    hits.content_h = total_h;

    let max_scroll = (total_h - body_h).max(0);
    st.scroll_y = st.scroll_y.clamp(0, max_scroll);
    let has_sb = max_scroll > 0;
    let content_right = wi - if has_sb { sb_w + s(4) } else { 0 } - pad_x;

    let mut cy = body_y + pad_y - st.scroll_y;
    let (_, _, hdr_lh) = text.line_metrics(13.0, sc, FontRole::UiBold);
    let (_, _, tile_lh) = text.line_metrics(11.5, sc, FontRole::UiRegular);
    let in_body_hover = st.hover_y >= body_y && st.hover_y < pane_y;

    for &(sec_key, sec_title) in SECTIONS {
        let sec_label = i18n::tr(sec_title);
        let sec_tiles: Vec<&Tile> = vis_tiles.iter().filter(|t| t.section == sec_key).collect();
        let count = sec_tiles.len();
        let show = count > 0
            || sec_key == "printers"
            || (sec_key == "devices" && st.filter.trim().is_empty());
        if !show {
            continue;
        }
        let open = !st.folded.contains(sec_key);

        if cy + hdr_h > body_y && cy < pane_y {
            let tw = text.measure_width(sec_label, 13.0, sc, FontRole::UiBold);
            let cnt_str = count.to_string();
            let cw_est = text.measure_width(&cnt_str, 10.5, sc, FontRole::UiBold) + s(18);
            let tri_w = s(20);
            let hdr_rect = Rect::new(pad_x, cy, tri_w + tw + s(12) + cw_est + s(8), hdr_h);
            let hovered = in_body_hover && hdr_rect.contains(st.hover_x, st.hover_y);
            if hovered {
                let hrad = ModernTokens::radius_px(pal.tok.r_pill, hdr_rect.w, hdr_rect.h, sc);
                fill_rounded_rect(surf, hdr_rect.x, hdr_rect.y, hdr_rect.w, hdr_rect.h, hrad, pal.hover);
            }
            let chev_col = if hovered { pal.link } else { pal.text_dim };
            let title_col = if hovered { pal.link } else { pal.text };
            draw_chevron(surf, pad_x + s(10), cy + hdr_h / 2, s(8), open, chev_col);
            draw_text_line(
                surf,
                text,
                pad_x + tri_w,
                cy + (hdr_h - hdr_lh) / 2,
                tw + s(4),
                sec_label,
                (13.0, sc, FontRole::UiBold, title_col),
            );
            let badge_x = pad_x + tri_w + tw + s(8);
            let badge_y = cy + (hdr_h - s(20)) / 2;
            let (bg, fg) = if count > 0 {
                (pal.pill_accent_bg, pal.pill_accent_fg)
            } else {
                (pal.pill_muted_bg, pal.pill_muted_fg)
            };
            let (actual_bw, _) = draw_pill_badge(surf, text, badge_x, badge_y, &cnt_str, bg, fg, None, sc, &pal);
            hits.group_headers.push((sec_key.to_string(), hdr_rect));

            let mut line_end = content_right;
            if sec_key == "printers" && (printing_svc == "on" || printing_svc == "off") {
                let is_on = printing_svc == "on";
                let tog_lbl = i18n::tr("Print service");
                let tog_w = text.measure_width(tog_lbl, 11.5, sc, FontRole::UiBold) + s(60);
                let tog_h = s(26);
                let tog_rect = Rect::new(content_right - tog_w, cy + (hdr_h - tog_h) / 2, tog_w, tog_h);
                let tog_hov = in_body_hover && tog_rect.contains(st.hover_x, st.hover_y);
                draw_toggle_pill(surf, text, tog_rect, tog_lbl, is_on, tog_hov, true, sc, &pal);
                if is_on {
                    hits.turn_off_btn = Some(tog_rect);
                } else {
                    hits.print_toggle_on_btn = Some(tog_rect);
                }
                line_end = tog_rect.x - s(10);
            }
            let line_x = badge_x + actual_bw + s(10);
            if line_end > line_x {
                surf.fill_rect(line_x, cy + hdr_h / 2, line_end - line_x, bdr, pal.bar_line);
            }
        }
        cy += hdr_h;

        if open {
            if sec_key == "printers" && !printing_svc.is_empty() && printing_svc != "on" {
                if cy + banner_h > body_y && cy < pane_y {
                    let br = Rect::new(pad_x, cy + s(4), content_right - pad_x, banner_h);
                    draw_tinted_card(surf, br, pal.banner, pal.banner_line, pal.tok.warning, sc, &pal.tok);
                    let mut text_max = br.w - s(30);
                    if printing_svc == "off" {
                        let bw = turn_on_bw;
                        let on_btn = Rect::new(br.x + br.w - s(12) - bw, br.y + (br.h - s(30)) / 2, bw, s(30));
                        draw_button(
                            surf,
                            text,
                            on_btn,
                            turn_on_lbl,
                            sc,
                            &pal,
                            in_body_hover && on_btn.contains(st.hover_x, st.hover_y),
                            true,
                            ButtonStyle::Primary,
                        );
                        hits.turn_on_btn = Some(on_btn);
                        text_max = on_btn.x - br.x - s(28);
                    }
                    let blines = wrap_lines(text, banner_msg, text_max, 11.5, sc, FontRole::UiRegular, 4);
                    let start_y = br.y + (br.h - blines.len() as i32 * banner_lh) / 2;
                    for (li, l) in blines.iter().enumerate() {
                        draw_text_line(
                            surf,
                            text,
                            br.x + s(18),
                            start_y + li as i32 * banner_lh,
                            text_max,
                            l,
                            (11.5, sc, FontRole::UiRegular, pal.text),
                        );
                    }
                }
                cy += banner_h + s(8);
            }

            for (idx, t) in sec_tiles.iter().enumerate() {
                let col = (idx as i32) % cols;
                let row = (idx as i32) / cols;
                let tx = pad_x + col * cell_w;
                let ty = cy + row * cell_h;
                hits.tile_spans.push((
                    t.id.clone(),
                    ty + s(5) + st.scroll_y,
                    ty + cell_h - s(5) + st.scroll_y,
                ));
                if ty + cell_h <= body_y || ty >= pane_y {
                    continue;
                }
                let r = Rect::new(tx + s(5), ty + s(5), cell_w - s(10), cell_h - s(10));
                let sel = st.selected_id.as_deref() == Some(t.id.as_str());
                let hov = in_body_hover && r.contains(st.hover_x, st.hover_y);
                let r_card = ModernTokens::radius_px(pal.tok.r_card, r.w, r.h, sc);

                if sel {
                    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, r_card, pal.tile_sel);
                    stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, r_card, s(2).max(2), pal.accent);
                    // Crisp bottom accent indicator pill
                    let bar_w = s(28);
                    let bar_h = ((pal.tok.accent_bar_w as f32) * sc).round().max(3.0) as i32;
                    fill_rounded_rect(
                        surf,
                        r.x + (r.w - bar_w) / 2,
                        r.y + r.h - bar_h - s(4),
                        bar_w,
                        bar_h,
                        bar_h / 2,
                        pal.accent,
                    );
                } else if hov {
                    fill_rounded_rect(surf, r.x, r.y, r.w, r.h, r_card, pal.tile_hover);
                    stroke_rounded_rect(surf, r.x, r.y, r.w, r.h, r_card, bdr, pal.button_border_hover);
                } else {
                    draw_card(surf, r.x, r.y, r.w, r.h, sc, &pal.tok);
                }

                // Soft Code C icon well
                let well_sz = s(60);
                let well_x = r.x + (r.w - well_sz) / 2;
                let well_y = r.y + s(11);
                let well_r = ModernTokens::radius_px(pal.tok.r_tile, well_sz, well_sz, sc);
                let well_bg = if sel {
                    mix_rgb(pal.tok.card, pal.accent, if pal.light { 0.16 } else { 0.28 })
                } else {
                    pal.tok.card2
                };
                fill_rounded_rect(surf, well_x, well_y, well_sz, well_sz, well_r, well_bg);

                let icon_sz = s(44) as u32;
                let pm = pics.get(t.slot(), icon_sz, t.default, !t.problem.is_empty(), pal.text);
                let ix = well_x + (well_sz - icon_sz as i32) / 2;
                let iy = well_y + (well_sz - icon_sz as i32) / 2;
                surf.blit_icon(ix, iy, &pm);

                // Subtle top-right semantic status dot
                let dot_col = if !t.problem.is_empty() {
                    Some(pal.tok.warning)
                } else if t.default {
                    Some(pal.tok.success)
                } else if t.tile_ref.bt.is_some() {
                    Some(if t.connected { pal.tok.success } else { pal.text_dim })
                } else {
                    None
                };
                if let Some(dc) = dot_col {
                    let dsz = s(7).max(5);
                    fill_rounded_rect(
                        surf,
                        r.x + r.w - dsz - s(8),
                        r.y + s(8),
                        dsz,
                        dsz,
                        dsz / 2,
                        dc,
                    );
                }

                let max_lbl_w = r.w - s(12);
                let lbl_role = if sel { FontRole::UiBold } else { FontRole::UiRegular };
                let lines = wrap_lines(text, &t.name, max_lbl_w, 11.5, sc, lbl_role, 2);
                let mut ly = well_y + well_sz + s(7);
                for line in &lines {
                    let lw = text.measure_width(line, 11.5, sc, lbl_role);
                    let lx = r.x + s(6) + ((max_lbl_w - lw) / 2).max(0);
                    draw_text_line(
                        surf,
                        text,
                        lx,
                        ly,
                        max_lbl_w,
                        line,
                        (11.5, sc, lbl_role, pal.tile_text),
                    );
                    ly += tile_lh;
                }
                hits.tiles.push((t.id.clone(), r));
            }
            if count > 0 {
                let rows = ((count as i32) + cols - 1) / cols;
                cy += rows * cell_h + s(6);
            }
        }
        cy += s(10);
    }

    if !st.filter.trim().is_empty() && vis_tiles.is_empty() && cy >= body_y && cy + s(28) < pane_y {
        draw_text_line(
            surf,
            text,
            pad_x,
            cy + s(6),
            content_right - pad_x,
            i18n::tr("No items match your search."),
            (12.5, sc, FontRole::UiRegular, pal.text_dim),
        );
    }

    // Rounded pill scrollbar
    if has_sb {
        let track = Rect::new(wi - sb_w - s(2), body_y + s(4), sb_w, (body_h - s(8)).max(s(24)));
        let tr_rad = ModernTokens::radius_px(pal.tok.r_pill, track.w, track.h, sc);
        fill_rounded_rect(surf, track.x, track.y, track.w, track.h, tr_rad, pal.sb_track);
        let thumb_h = clamp_len(
            ((track.h as f64 * body_h as f64) / total_h.max(1) as f64).round() as i32,
            s(32),
            track.h,
        );
        let travel = (track.h - thumb_h).max(1);
        let thumb_y = track.y + ((st.scroll_y as i64 * travel as i64) / max_scroll as i64) as i32;
        let thumb = Rect::new(track.x + s(3), thumb_y, (track.w - s(6)).max(4), thumb_h);
        let th_hov = st.sb_drag_offset.is_some() || thumb.contains(st.hover_x, st.hover_y);
        let th_col = if th_hov {
            mix_rgb(pal.sb_thumb, pal.text, 0.25)
        } else {
            pal.sb_thumb
        };
        let th_rad = ModernTokens::radius_px(pal.tok.r_pill, thumb.w, thumb.h, sc);
        fill_rounded_rect(surf, thumb.x, thumb.y, thumb.w, thumb.h, th_rad, th_col);
        hits.sb_track = Some(track);
        hits.sb_thumb = Some(thumb);
    }

    // -----------------------------------------------------------------
    // 2. Top Header Bar (44 logical px) — C6 Titanium Neon
    // -----------------------------------------------------------------
    surf.fill_rect(0, 0, wi, addr_h, pal.bar_bg);

    let search_w = s(236).min((wi / 3).max(s(130)));
    let search_h = s(28);
    let search_x = wi - s(12) - search_w;
    let search_y = (addr_h - search_h) / 2;
    hits.search_box = Rect::new(search_x, search_y, search_w, search_h);

    let ref_lbl = i18n::tr("Refresh");
    let ref_w = text.measure_width(ref_lbl, 12.0, sc, FontRole::UiRegular) + s(24);
    let ref_h = s(28);
    let ref_x = search_x - s(8) - ref_w;
    let ref_y = (addr_h - ref_h) / 2;
    hits.refresh_btn = Rect::new(ref_x, ref_y, ref_w, ref_h);

    // Strict 90-degree sharp 3x3 NFUA emblem (Rule #1: rx = 0)
    let logo_sz = s(18);
    surf.draw_nfua_logo_3x3(s(14), (addr_h - logo_sz) / 2, logo_sz);

    let title_txt = i18n::tr(TITLE);
    let title_x = s(14) + logo_sz + s(10);
    let (_, _, title_lh) = text.line_metrics(14.0, sc, FontRole::UiBold);
    let title_w = text.measure_width(title_txt, 14.0, sc, FontRole::UiBold);
    let avail_title_w = (ref_x - title_x - s(16)).max(s(40));
    draw_text_line(
        surf,
        text,
        title_x,
        (addr_h - title_lh) / 2,
        avail_title_w,
        title_txt,
        (14.0, sc, FontRole::UiBold, pal.text),
    );

    let badge_x = title_x + title_w.min(avail_title_w) + s(10);
    let (dyn_badge, hdr_bg, hdr_fg, hdr_dot) = if st.loading {
        (
            i18n::tr("Scanning...").to_string(),
            pal.pill_accent_bg,
            pal.pill_accent_fg,
            Some(pal.accent),
        )
    } else {
        let n = vis_tiles.len();
        let lbl = if n == 1 {
            i18n::tr("1 device").to_string()
        } else if i18n::current_locale() == "en" {
            format!("{n} devices")
        } else {
            format!("{} · {n}", i18n::tr("Devices"))
        };
        (lbl, pal.pill_muted_bg, pal.pill_muted_fg, None)
    };
    let bw_est = text.measure_width(&dyn_badge, 10.5, sc, FontRole::UiBold) + s(26);
    if badge_x + bw_est < ref_x - s(10) {
        draw_pill_badge(
            surf,
            text,
            badge_x,
            (addr_h - s(20)) / 2,
            &dyn_badge,
            hdr_bg,
            hdr_fg,
            hdr_dot,
            sc,
            &pal,
        );
    }

    draw_button(
        surf,
        text,
        hits.refresh_btn,
        ref_lbl,
        sc,
        &pal,
        hits.refresh_btn.contains(st.hover_x, st.hover_y),
        true,
        ButtonStyle::Secondary,
    );

    // Rounded Search Pill Box
    let sb_rad = ModernTokens::radius_px(pal.tok.r_pill, hits.search_box.w, hits.search_box.h, sc);
    fill_rounded_rect(
        surf,
        hits.search_box.x,
        hits.search_box.y,
        hits.search_box.w,
        hits.search_box.h,
        sb_rad,
        pal.field,
    );
    let (sb_bdr, sb_bw) = if st.search_focused {
        (pal.accent, s(2).max(2))
    } else if hits.search_box.contains(st.hover_x, st.hover_y) {
        (pal.button_border_hover, bdr)
    } else {
        (pal.bar_line, bdr)
    };
    stroke_rounded_rect(
        surf,
        hits.search_box.x,
        hits.search_box.y,
        hits.search_box.w,
        hits.search_box.h,
        sb_rad,
        sb_bw,
        sb_bdr,
    );
    let icon_pad = s(10);
    let lens_sz = s(12);
    draw_search_icon(
        surf,
        hits.search_box.x + icon_pad,
        hits.search_box.y + (hits.search_box.h - lens_sz) / 2,
        lens_sz,
        bdr,
        if st.search_focused { pal.accent } else { pal.text_dim },
    );

    let (_, _, input_lh) = text.line_metrics(12.0, sc, FontRole::UiRegular);
    let input_x = hits.search_box.x + icon_pad + lens_sz + s(7);
    let clear_pad = if !st.filter.is_empty() { s(26) } else { s(10) };
    let input_w = (hits.search_box.x + hits.search_box.w - clear_pad - input_x).max(s(24));
    let st_y = hits.search_box.y + (hits.search_box.h - input_lh) / 2;
    if st.filter.is_empty() {
        let placeholder = if i18n::current_locale() == "en" {
            format!("Search {TITLE}")
        } else {
            i18n::tr("Search devices").to_string()
        };
        draw_text_line(
            surf,
            text,
            input_x,
            st_y,
            input_w,
            &placeholder,
            (12.0, sc, FontRole::UiRegular, pal.text_dim),
        );
    } else {
        draw_text_line(
            surf,
            text,
            input_x,
            st_y,
            input_w,
            &st.filter,
            (12.0, sc, FontRole::UiRegular, pal.text),
        );
        let clr_sz = s(18);
        let clr = Rect::new(
            hits.search_box.x + hits.search_box.w - clr_sz - s(6),
            hits.search_box.y + (hits.search_box.h - clr_sz) / 2,
            clr_sz,
            clr_sz,
        );
        if clr.contains(st.hover_x, st.hover_y) {
            fill_rounded_rect(surf, clr.x, clr.y, clr.w, clr.h, clr.h / 2, pal.hover);
        }
        surf.draw_x_mark(clr.x, clr.y, clr.w, clr.h, s(5), bdr, pal.text_dim);
        hits.search_clear = Some(clr);
    }
    if st.search_focused {
        let tw = text.measure_width(&st.filter, 12.0, sc, FontRole::UiRegular);
        let caret_x = (input_x + tw).min(input_x + input_w);
        let caret_h = (hits.search_box.h - s(10)).max(input_lh);
        surf.fill_rect(
            caret_x,
            hits.search_box.y + (hits.search_box.h - caret_h) / 2,
            bdr.max(1),
            caret_h,
            pal.accent,
        );
    }

    // -----------------------------------------------------------------
    // 3. Command Action Bar (42 logical px)
    // -----------------------------------------------------------------
    surf.fill_rect(0, bar_y, wi, bar_h, pal.bar_bg);
    surf.fill_rect(0, bar_y + bar_h - bdr, wi, bdr, pal.bar_line);

    let devmgr_avail = actions::devmgr_command(None).is_some();
    let dm_lbl = i18n::tr("Device Manager");
    let dm_w = text.measure_width(dm_lbl, 12.0, sc, FontRole::UiRegular) + s(24);
    let dm_h = s(28);
    let dm_rect = Rect::new(wi - s(12) - dm_w, bar_y + (bar_h - dm_h) / 2, dm_w, dm_h);
    draw_button(
        surf,
        text,
        dm_rect,
        dm_lbl,
        sc,
        &pal,
        dm_rect.contains(st.hover_x, st.hover_y),
        devmgr_avail,
        ButtonStyle::Secondary,
    );
    hits.cmd_btns
        .push(("devmgr".to_string(), dm_rect, devmgr_avail));

    let offered: HashSet<&str> = cur_tile
        .as_ref()
        .map(|t| t.actions.iter().map(String::as_str).collect())
        .unwrap_or_default();

    let mut cx = s(12);
    let mut left_cmds: Vec<(&str, &str, bool, ButtonStyle)> = vec![
        ("add_device", i18n::tr("Add a device"), true, ButtonStyle::AccentSoft),
        ("add_printer", i18n::tr("Add a printer"), true, ButtonStyle::AccentSoft),
    ];
    for &(key, label) in COMMANDS {
        if offered.contains(key) {
            let enabled = if key == "import_media" || key == "open_device" {
                let act = if key == "import_media" {
                    "import"
                } else {
                    "open-device"
                };
                actions::plan(act, cur_tile.as_ref(), "", st.page.as_ref()).possible
            } else {
                true
            };
            let style = match key {
                "remove" => ButtonStyle::DangerSoft,
                "add_found" | "connect" => ButtonStyle::Primary,
                _ => ButtonStyle::Secondary,
            };
            left_cmds.push((key, i18n::tr(label), enabled, style));
        }
    }

    for (key, label, enabled, style) in left_cmds {
        let role = if style == ButtonStyle::Secondary {
            FontRole::UiRegular
        } else {
            FontRole::UiBold
        };
        let bw = text.measure_width(label, 12.0, sc, role) + s(24);
        if cx + bw > dm_rect.x - s(10) {
            break;
        }
        let br = Rect::new(cx, bar_y + (bar_h - dm_h) / 2, bw, dm_h);
        draw_button(
            surf,
            text,
            br,
            label,
            sc,
            &pal,
            br.contains(st.hover_x, st.hover_y),
            enabled,
            style,
        );
        hits.cmd_btns.push((key.to_string(), br, enabled));
        cx += bw + s(6);
    }

    // -----------------------------------------------------------------
    // 4. Bottom Details Pane (100 logical px — Elevated Code C Card)
    // -----------------------------------------------------------------
    surf.fill_rect(0, pane_y, wi, pane_h, pal.bar_bg);
    surf.fill_rect(0, pane_y, wi, bdr, pal.bar_line);

    let dcard = Rect::new(s(12), pane_y + s(8), (wi - s(24)).max(s(120)), pane_h - s(16));
    draw_card(surf, dcard.x, dcard.y, dcard.w, dcard.h, sc, &pal.tok);

    let well_sz = s(56);
    let well_x = dcard.x + s(14);
    let well_y = dcard.y + (dcard.h - well_sz) / 2;
    let well_r = ModernTokens::radius_px(pal.tok.r_tile, well_sz, well_sz, sc);
    fill_rounded_rect(surf, well_x, well_y, well_sz, well_sz, well_r, pal.tok.card2);
    stroke_rounded_rect(surf, well_x, well_y, well_sz, well_sz, well_r, bdr, pal.bar_line);

    let p_icon_sz = s(40) as u32;
    let p_icon_x = well_x + (well_sz - p_icon_sz as i32) / 2;
    let p_icon_y = well_y + (well_sz - p_icon_sz as i32) / 2;
    let col_x = well_x + well_sz + s(14);
    let col_w = (dcard.x + dcard.w - col_x - s(14)).max(s(80));

    if let Some(ref t) = cur_tile {
        let pm = pics.get(t.slot(), p_icon_sz, t.default, !t.problem.is_empty(), pal.text);
        surf.blit_icon(p_icon_x, p_icon_y, &pm);

        let name_y = dcard.y + s(10);
        let name_w = text.measure_width(&t.name, 14.0, sc, FontRole::UiBold).min((col_w * 55) / 100);
        draw_text_line(
            surf,
            text,
            col_x,
            name_y,
            name_w + s(4),
            &t.name,
            (14.0, sc, FontRole::UiBold, pal.text),
        );

        // Semantic Code C status pill badges alongside device title
        let mut bx = col_x + name_w + s(10);
        let by = name_y - s(1);
        let max_bx = dcard.x + dcard.w - s(14);
        let pill_est = |text: &mut TextEngine, lbl: &str, has_dot: bool| {
            text.measure_width(lbl, 10.5, sc, FontRole::UiBold) + s(if has_dot { 30 } else { 20 })
        };
        if t.default {
            let dlbl = i18n::tr("Default printer");
            if bx + pill_est(text, dlbl, true) <= max_bx {
                let (pw, _) = draw_pill_badge(
                    surf, text, bx, by, dlbl,
                    pal.pill_ok_bg, pal.pill_ok_fg, Some(pal.tok.success), sc, &pal,
                );
                bx += pw + s(6);
            }
        }
        if !t.problem.is_empty() {
            let albl = i18n::tr("Attention");
            if bx + pill_est(text, albl, true) <= max_bx {
                draw_pill_badge(
                    surf, text, bx, by, albl,
                    pal.pill_warn_bg, pal.pill_warn_fg, Some(pal.tok.warning), sc, &pal,
                );
            }
        } else if let Some(ref bt) = t.tile_ref.bt {
            let (blbl, bbg, bfg, bdot) = if bt.connected {
                (i18n::tr("Connected"), pal.pill_ok_bg, pal.pill_ok_fg, Some(pal.tok.success))
            } else {
                (i18n::tr("Paired"), pal.pill_muted_bg, pal.pill_muted_fg, None)
            };
            if bx + pill_est(text, blbl, bdot.is_some()) <= max_bx {
                let (pw, _) = draw_pill_badge(surf, text, bx, by, blbl, bbg, bfg, bdot, sc, &pal);
                bx += pw + s(6);
            }
            if let Some(pct) = bt.battery {
                let btxt = format!("{pct}%");
                let (pbg, pfg, pdot) = if pct <= 20 {
                    (pal.pill_warn_bg, pal.pill_warn_fg, Some(pal.tok.warning))
                } else {
                    (pal.pill_ok_bg, pal.pill_ok_fg, Some(pal.tok.success))
                };
                if bx + pill_est(text, &btxt, true) <= max_bx {
                    draw_pill_badge(surf, text, bx, by, &btxt, pbg, pfg, pdot, sc, &pal);
                }
            }
        } else if let Some(ref q) = t.tile_ref.queue {
            if !q.jobs.is_empty() {
                let jtxt = if q.jobs.len() == 1 {
                    i18n::tr("1 job").to_string()
                } else if i18n::current_locale() == "en" {
                    format!("{} jobs", q.jobs.len())
                } else {
                    format!("{}: {}", i18n::tr("Print Jobs"), q.jobs.len())
                };
                if bx + pill_est(text, &jtxt, true) <= max_bx {
                    draw_pill_badge(
                        surf, text, bx, by, &jtxt,
                        pal.pill_accent_bg, pal.pill_accent_fg, Some(pal.accent), sc, &pal,
                    );
                }
            }
        }

        let mut rows: Vec<(String, String)> = vec![
            (i18n::tr("Category").into(), i18n::tr_dyn(t.category()).into_owned()),
            (i18n::tr("Status").into(), dialogs_ui::localize_status(&t.status)),
        ];
        if !t.manufacturer.is_empty() {
            rows.insert(0, (i18n::tr("Manufacturer").into(), t.manufacturer.clone()));
        }
        if !t.model.is_empty() && t.model != t.name {
            let pos = if !rows.is_empty() { 1 } else { 0 };
            rows.insert(pos, (i18n::tr("Model").into(), t.model.clone()));
        }

        let mut gx = col_x;
        let row_y0 = dcard.y + s(36);
        let row_step = s(20);
        for chunk in rows.chunks(2).take(3) {
            let mut chunk_w = 0i32;
            for (ri, (k, v)) in chunk.iter().enumerate() {
                let ry = row_y0 + ri as i32 * row_step;
                let key_lbl = if k.is_empty() {
                    String::new()
                } else {
                    format!("{k}:")
                };
                let kw = if key_lbl.is_empty() {
                    0
                } else {
                    text.measure_width(&key_lbl, 11.5, sc, FontRole::UiRegular)
                };
                let vx = gx + kw + if kw > 0 { s(6) } else { s(14) };
                let avail_v = (dcard.x + dcard.w - vx - s(14)).max(s(40));
                if !key_lbl.is_empty() {
                    draw_text_line(
                        surf,
                        text,
                        gx,
                        ry,
                        kw + s(2),
                        &key_lbl,
                        (11.5, sc, FontRole::UiRegular, pal.label_dim),
                    );
                }
                let vw = text
                    .measure_width(v, 11.5, sc, FontRole::UiRegular)
                    .min(avail_v);
                draw_text_line(
                    surf,
                    text,
                    vx,
                    ry,
                    avail_v,
                    v,
                    (11.5, sc, FontRole::UiRegular, pal.text),
                );
                chunk_w = chunk_w.max((vx - gx) + vw);
            }
            gx += chunk_w + s(26);
            if gx >= dcard.x + dcard.w - s(40) {
                break;
            }
        }
    } else {
        let n = vis_tiles.len();
        let pm = pics.get("devices.app", p_icon_sz, false, false, pal.text);
        surf.blit_icon(p_icon_x, p_icon_y, &pm);
        let cnt_txt = if n == 1 {
            i18n::tr("1 item").to_string()
        } else if i18n::current_locale() == "en" {
            format!("{n} items")
        } else {
            format!("{} · {n}", i18n::tr("Devices"))
        };
        draw_text_line(
            surf,
            text,
            col_x,
            dcard.y + s(16),
            col_w,
            &cnt_txt,
            (14.5, sc, FontRole::UiBold, pal.text),
        );
        draw_text_line(
            surf,
            text,
            col_x,
            dcard.y + s(40),
            col_w,
            i18n::tr("Select a device to view details, or right-click for actions."),
            (11.5, sc, FontRole::UiRegular, pal.text_dim),
        );
    }

    // -----------------------------------------------------------------
    // 5. Status Bar (24 logical px)
    // -----------------------------------------------------------------
    let sb_y = hi - status_h;
    surf.fill_rect(0, sb_y, wi, status_h, pal.bar_bg);
    if !st.status_msg.is_empty() {
        let (_, _, slh) = text.line_metrics(11.0, sc, FontRole::UiRegular);
        let mut sx = s(14);
        if st.loading {
            let dsz = s(6).max(4);
            fill_rounded_rect(surf, sx, sb_y + (status_h - dsz) / 2, dsz, dsz, dsz / 2, pal.accent);
            sx += dsz + s(7);
        }
        draw_text_line(
            surf,
            text,
            sx,
            sb_y + (status_h - slh) / 2,
            wi - sx - s(14),
            &st.status_msg,
            (11.0, sc, FontRole::UiRegular, pal.text_dim),
        );
    }

    st.painted = true;
    hits
}

/// Scroll offset that brings the span `top..bottom` (window pixels at scroll 0) fully into
/// the body `view_top..view_bottom`, moving as little as possible; `scroll` if it already is.
fn scroll_to_reveal(scroll: i32, top: i32, bottom: i32, view_top: i32, view_bottom: i32) -> i32 {
    if top - scroll < view_top {
        (top - view_top).max(0)
    } else if bottom - scroll > view_bottom {
        let want = bottom - view_bottom;
        // A tile taller than the view keeps its top edge visible.
        want.min(top - view_top).max(0)
    } else {
        scroll
    }
}

/// Character typed by `keycode` under a core `KeyPress` state, decoded by the shared
/// layout-aware decoder (`nfua_common_rs::xkb`: active XKB group, Shift, Caps Lock, AltGr).
/// Reads the key's own mapping row each time, so a layout change is picked up at once.
pub(crate) fn keycode_to_char(conn: &RustConnection, keycode: u8, state: KeyButMask) -> Option<char> {
    if keycode < conn.setup().min_keycode {
        return None;
    }
    let reply = conn.get_keyboard_mapping(keycode, 1).ok()?.reply().ok()?;
    decode_key_char(&reply.keysyms, u16::from(state))
}

/// Character typed by a key whose core mapping row (group-1 lower/upper, group-2
/// lower/upper, group-1 level 3/4, ...) is `syms`, with modifier `state`.
pub(crate) fn decode_key_char(syms: &[u32], state: u16) -> Option<char> {
    if syms.is_empty() {
        return None;
    }
    // One-row keymap: keycode 8 (the lowest legal keycode) owns every column of `syms`.
    xkb::CoreKeymap::from_parts(8, syms.len(), syms.to_vec()).text_char(8, state)
}

// ---------------------------------------------------------------------------
// Clean exit on SIGTERM / SIGINT / SIGHUP with a fully blocking idle loop
// ---------------------------------------------------------------------------

static SIG_QUIT: AtomicBool = AtomicBool::new(false);
/// Read / write ends of the signal self-pipe (-1 until created).
static SIG_PIPE_R: AtomicI32 = AtomicI32::new(-1);
static SIG_PIPE_W: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_quit_signal(_sig: libc::c_int) {
    SIG_QUIT.store(true, Ordering::SeqCst);
    let fd = SIG_PIPE_W.load(Ordering::SeqCst);
    if fd >= 0 {
        // SAFETY: write(2) is async-signal-safe; the pipe is non-blocking.
        unsafe {
            libc::write(fd, b"q".as_ptr().cast(), 1);
        }
    }
}

/// Install the quit handlers once (self-pipe first, so a signal that lands while the loop
/// sleeps in `poll(2)` wakes it at once).
fn install_quit_signals() {
    if SIG_PIPE_R.load(Ordering::SeqCst) < 0 {
        let mut fds = [-1; 2];
        // SAFETY: `fds` is a valid two-element array for pipe2(2).
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } == 0 {
            SIG_PIPE_R.store(fds[0], Ordering::SeqCst);
            SIG_PIPE_W.store(fds[1], Ordering::SeqCst);
        }
    }
    // SAFETY: plain handler that only touches atomics and calls write(2).
    unsafe {
        let handler = on_quit_signal as *const () as libc::sighandler_t;
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGHUP, handler);
    }
}

/// `true` once SIGTERM / SIGINT / SIGHUP asked the app to close.
pub(crate) fn quit_requested() -> bool {
    SIG_QUIT.load(Ordering::SeqCst)
}

/// Read end of the signal pipe, or -1 (`poll(2)` ignores negative descriptors).
pub(crate) fn quit_fd() -> RawFd {
    SIG_PIPE_R.load(Ordering::SeqCst)
}

/// Wait up to `timeout_ms` (-1 = forever) for X input, a quit signal or one of `extra` fds.
/// Returns `false` when the X connection is gone (hang-up / error), so the caller must stop.
pub(crate) fn wait_for_input(conn: &RustConnection, extra: &[RawFd], timeout_ms: i32) -> bool {
    let mut fds: Vec<libc::pollfd> = Vec::with_capacity(2 + extra.len());
    for fd in [conn.stream().as_raw_fd(), quit_fd()].into_iter().chain(extra.iter().copied()) {
        fds.push(libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
    }
    // SAFETY: `fds` is a live, correctly sized pollfd array.
    let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
    !(rc > 0 && fds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0)
}

/// `poll(2)` timeout of the main loop: short only while background work is in flight or the
/// theme files have no inotify watch; otherwise sleep until X / IPC / a signal wakes it.
fn main_loop_timeout(busy: bool, theme_quiet: bool, since_theme_check: Duration) -> i32 {
    if busy {
        BUSY_POLL_MS
    } else if theme_quiet {
        -1
    } else {
        let left = THEME_POLL.saturating_sub(since_theme_check).as_millis();
        (left as i32).max(1)
    }
}

const BUSY_POLL_MS: i32 = 25;
const THEME_POLL: Duration = Duration::from_millis(400);

/// Case-insensitive match that also folds Cyrillic (and any other script), unlike the
/// ASCII-only folding the search box used before.
fn matches_filter(hay: &str, needle_lower: &str) -> bool {
    hay.to_lowercase().contains(needle_lower)
}

fn launch_detached(argv: &[String]) -> Result<(), String> {
    let Some((prog, args)) = argv.split_first() else {
        return Err("empty command".to_string());
    };
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (k, _) in std::env::vars() {
        if k.starts_with("NFUA_DEVICES_") {
            cmd.env_remove(&k);
        }
    }
    // Reaped by a helper thread: a launched Device Manager / settings page never lingers
    // as a zombie for the lifetime of this window.
    paths::spawn_reaped(&mut cmd).map(|_| ()).map_err(|e| e.to_string())
}

fn save_folded(folded: &HashSet<String>) {
    let path = state_file();
    let mut map = config::read(&path);
    let mut arr: Vec<String> = folded.iter().cloned().collect();
    arr.sort();
    map.insert(
        "folded".to_string(),
        Value::Array(arr.into_iter().map(Value::String).collect()),
    );
    let _ = config::atomic_write_json(&path, &map);
}

pub fn keys_schema() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "refresh",
        KeySpec::Action {
            help: "read every device again".to_string(),
        },
    );
    t
}

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub initial_where: String,
    pub standalone: bool,
    pub shot_path: Option<PathBuf>,
    pub select_id: Option<String>,
    pub light_override: Option<bool>,
}

/// Theme accent, corrected so it never blends into the window canvas.
fn visible_accent(light: bool, accent_hex: &str) -> (u8, u8, u8) {
    let raw = theme::hex_to_rgb(accent_hex).unwrap_or((0x00, 0x78, 0xd7));
    theme::ensure_visible_on_bg(raw, Palette::for_mode(light, raw).tok.canvas, 3.5)
}

pub fn run_window(opts: RunOptions) -> i32 {
    i18n::reload_active_locale();
    install_quit_signals();
    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP}: cannot connect to X11 display: {e}");
            return 1;
        }
    };

    let scale = detect_scale_strict(Some(&conn), screen_num);
    // XKB-aware client: the active layout group arrives in key-state bits 13-14.
    let _ = xkb::enable_xkb_text_input(&conn);
    let snap = theme::current_theme();
    let light = opts
        .light_override
        .unwrap_or(snap.mode(ThemeTarget::Apps) == ThemeMode::Light);
    let accent = visible_accent(light, &snap.accent);

    let mut text = match TextEngine::new(None) {
        Some(t) => t,
        None => {
            eprintln!("{APP}: failed to initialize FreeType text engine");
            return 1;
        }
    };
    text.set_mode(TextMode::from(snap.font_smoothing));
    let mut icons = IconLoader::new();
    let mut pics = Pictures::new();

    let s = |v: i32| ((v as f32) * scale).round() as i32;
    let default_w = s(900) as u32;
    let default_h = s(640) as u32;
    let min_w = s(540) as u32;
    let min_h = s(380) as u32;

    let geom_store = WindowGeomStore::for_app(APP).ok();
    let saved = if opts.shot_path.is_none() {
        geom_store.as_ref().and_then(|st| st.load("main", scale))
    } else {
        None
    };
    let (init_x, init_y, init_w, init_h) = match saved {
        Some(g) => window_geom::clamp_to_workarea(
            &conn, screen_num, g.x, g.y, g.w, g.h, min_w, min_h,
        ),
        None => window_geom::clamp_to_workarea(
            &conn,
            screen_num,
            s(80),
            s(60),
            default_w,
            default_h,
            min_w,
            min_h,
        ),
    };

    let ev_mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW;
    let win = match window_geom::create_zero_flicker_window(
        &conn, screen_num, init_x, init_y, init_w, init_h, min_w, min_h, None, ev_mask,
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{APP}: create window failed: {e}");
            return 1;
        }
    };
    window_geom::set_window_title(&conn, win.window, i18n::tr(TITLE));
    window_geom::set_wm_class(&conn, win.window, APP, APP);

    let mut surf = ShmSurface::new(&conn);
    let mut w = init_w;
    let mut h = init_h;
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let pkeys = PhysicalKeys::from_connection(&conn);

    let mut st = AppState::new(scale, light, accent, opts.initial_where.clone());
    if let Some(ref sel) = opts.select_id {
        st.selected_id = Some(sel.clone());
    }

    // IPC single-instance server (unless --standalone)
    let sock_path = nfua_common_rs::ipc::socket_path(APP, false);
    let mut ipc_server: Option<LineServer> = if !opts.standalone {
        LineServer::bind(&sock_path).ok().flatten()
    } else {
        None
    };

    // Background worker channels for async page reads & mutations
    let (read_tx, read_rx) = mpsc::channel::<Option<Page>>();
    let (act_tx, act_rx) = mpsc::channel::<Result<String, String>>();

    let trigger_refresh = |st: &mut AppState, tx: &mpsc::Sender<Option<Page>>| {
        if st.loading {
            st.refresh_queued = true;
            return;
        }
        st.loading = true;
        st.status_msg = i18n::tr("Reading the devices...").to_string();
        let tx_c = tx.clone();
        thread::spawn(move || {
            // A panicking reader must still answer, or the page would stay "Reading..."
            // forever and the main loop would keep its short busy timeout.
            let page = std::panic::catch_unwind(|| {
                let page = Page::read_live();
                dbus_ops::mark_first_time(&page.found.printers);
                page
            })
            .ok();
            let _ = tx_c.send(page);
        });
    };

    // If `--shot` is requested, read synchronously before mapping so first frame is complete
    if opts.shot_path.is_some() {
        let page = Page::read_live();
        st.page = Some(page);
        if opts.initial_where == "printers" && st.selected_id.is_none() {
            st.selected_id = st
                .page
                .as_ref()
                .and_then(|p| p.section("printers").first().map(|t| t.id.clone()));
        }
    } else {
        trigger_refresh(&mut st, &read_tx);
    }

    // Paint initial frame BEFORE map_window (Gate #9 zero-flash!)
    surf.ensure_size(&conn, w, h);
    let mut hits = render_main_window(&mut surf, &mut text, &mut pics, &mut st, w, h);
    let _ = conn.map_window(win.window);
    let _ = conn.flush();
    let _ = surf.present(&conn, win.window, win.gc, win.depth);

    if let Some(ref shot_out) = opts.shot_path {
        let _ = surf.save_png(shot_out);
        surf.release(&conn);
        cursors.release(&conn);
        let _ = conn.destroy_window(win.window);
        let _ = conn.flush();
        return 0;
    }

    let mut theme_sig: Option<FileSig> = config::signature(&theme::theme_file());
    let mut fonts_sig: Option<FileSig> = config::signature(&theme::fonts_file());
    let mut last_sig_check = Instant::now();
    // inotify on the theme / font files: no 400 ms polling while idle (polling stays the
    // fallback when inotify is unavailable).
    let mut theme_watch = if opts.light_override.is_none() {
        FileWatcher::new(&[theme::theme_file(), theme::fonts_file()]).ok()
    } else {
        None
    };
    let mut quit = false;
    let mut dirty = false;

    while !quit && !quit_requested() {
        // 1. Check background page read completion
        if let Ok(read) = read_rx.try_recv() {
            st.loading = false;
            st.status_msg.clear();
            let page = match read {
                Some(page) => page,
                None => {
                    st.status_msg = i18n::tr("Reading the devices failed. Press F5 to try again.").to_string();
                    // Keep showing the last good page (if any).
                    if st.refresh_queued {
                        st.refresh_queued = false;
                        trigger_refresh(&mut st, &read_tx);
                    }
                    dirty = true;
                    continue;
                }
            };
            let first_load = st.page.is_none();
            st.page = Some(page);
            if let Some(ref sid) = st.selected_id {
                if st.page.as_ref().and_then(|p| p.by_id(sid)).is_none() {
                    st.selected_id = None;
                }
            }
            if first_load && st.initial_where == "printers" && st.selected_id.is_none() {
                st.selected_id = st
                    .page
                    .as_ref()
                    .and_then(|p| p.section("printers").first().map(|t| t.id.clone()));
            }
            if st.refresh_queued {
                st.refresh_queued = false;
                trigger_refresh(&mut st, &read_tx);
            }
            dirty = true;
        }

        // 2. Check background action completion
        if let Ok(res) = act_rx.try_recv() {
            st.actions_inflight = st.actions_inflight.saturating_sub(1);
            match res {
                Ok(msg) => {
                    if !msg.is_empty() {
                        st.status_msg = dialogs_ui::localize_status(&msg);
                    }
                    trigger_refresh(&mut st, &read_tx);
                }
                Err(err) => {
                    let err_tr = dialogs_ui::localize_status(&err);
                    st.status_msg = err_tr.lines().next().unwrap_or(&err_tr).to_string();
                    let mut rep = || {
                        let _ = surf.present(&conn, win.window, win.gc, win.depth);
                    };
                    common_dialogs::show_confirm_dialog(
                        &conn,
                        screen_num,
                        win.window,
                        &mut text,
                        scale,
                        st.light,
                        &ConfirmOpts {
                            title: i18n::tr(TITLE),
                            heading: i18n::tr("Action refused or failed"),
                            body: &err_tr,
                            confirm_label: i18n::tr("OK"),
                            cancel_label: i18n::tr("Close"),
                            danger: false,
                        },
                        &mut rep,
                    );
                    trigger_refresh(&mut st, &read_tx);
                }
            }
            dirty = true;
        }

        // 3. Poll IPC commands
        if let Some(ref mut srv) = ipc_server {
            let mut need_refresh = false;
            let mut raise_printers = false;
            let mut do_quit = false;
            let status_map = st.status_json();
            let schema = keys_schema();
            srv.poll_once(|line, _pid| {
                if line == "PING" {
                    return Some("OK".to_string());
                }
                if line == "QUIT" {
                    do_quit = true;
                    return Some("OK".to_string());
                }
                if let Some(rest) = line.strip_prefix("SHOW") {
                    if rest.trim() == "printers" {
                        raise_printers = true;
                    }
                    window_geom::raise_and_activate(&conn, win.root, win.window);
                    return Some("OK".to_string());
                }
                if line == "DO refresh" || line == "DO\trefresh" {
                    need_refresh = true;
                    return Some("OK".to_string());
                }
                if let Some(reply) = cli::serve_hook(
                    line,
                    &schema,
                    Map::new,
                    |_k, _v| Err("no writable settings".to_string()),
                    || status_map.clone(),
                ) {
                    return Some(reply);
                }
                Some("ERR unknown command".to_string())
            });
            if need_refresh {
                trigger_refresh(&mut st, &read_tx);
                dirty = true;
            }
            if raise_printers {
                if let Some(pid) = st
                    .page
                    .as_ref()
                    .and_then(|p| p.section("printers").first().map(|t| t.id.clone()))
                {
                    st.selected_id = Some(pid);
                    dirty = true;
                }
            }
            if do_quit {
                quit = true;
            }
        }

        // 4. Live theme / font-smoothing reload
        let theme_changed = match theme_watch.as_mut() {
            Some(wt) => !wt.drain_changes().is_empty(),
            None => opts.light_override.is_none() && last_sig_check.elapsed() >= THEME_POLL,
        };
        if theme_changed {
            last_sig_check = Instant::now();
            let ts = config::signature(&theme::theme_file());
            let fs = config::signature(&theme::fonts_file());
            if ts != theme_sig || fs != fonts_sig {
                theme_sig = ts;
                fonts_sig = fs;
                let s2 = theme::current_theme();
                st.light = s2.mode(ThemeTarget::Apps) == ThemeMode::Light;
                st.accent = visible_accent(st.light, &s2.accent);
                text.set_mode(TextMode::from(s2.font_smoothing));
                pics.clear();
                dirty = true;
            }
        }

        // 5. Process X11 events
        let mut pending_cmd: Option<String> = None;
        let mut reveal_selected = false;
        let mut latest_motion: Option<(i32, i32)> = None;

        loop {
            let ev = match conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(e) => {
                    eprintln!("{APP}: X11 connection lost: {e}");
                    quit = true;
                    break;
                }
            };
            match ev {
                Event::Expose(e) if e.window == win.window => {
                    let _ = surf.present(&conn, win.window, win.gc, win.depth);
                }
                Event::DestroyNotify(e) if e.window == win.window => {
                    // Window destroyed from outside: nothing left to show, exit cleanly.
                    quit = true;
                    break;
                }
                Event::ConfigureNotify(e) if e.window == win.window => {
                    if e.width as u32 != w || e.height as u32 != h {
                        w = (e.width as u32).max(1);
                        h = (e.height as u32).max(1);
                        surf.ensure_size(&conn, w, h);
                        dirty = true;
                    }
                }
                Event::MotionNotify(e) if e.event == win.window => {
                    latest_motion = Some((e.event_x as i32, e.event_y as i32));
                }
                Event::LeaveNotify(e) if e.event == win.window => {
                    st.hover_x = -1;
                    st.hover_y = -1;
                    cursors.set(&conn, win.window, CursorKind::Arrow);
                    dirty = true;
                }
                Event::ButtonPress(e) if e.event == win.window => {
                    let px = e.event_x as i32;
                    let py = e.event_y as i32;
                    if WheelCoalescer::dir_from_button(e.detail).is_some() {
                        if hits.body_rect.contains(px, py) {
                            let step = s(20);
                            if e.detail == 4 {
                                st.scroll_y = (st.scroll_y - step).max(0);
                            } else if e.detail == 5 {
                                st.scroll_y += step;
                            }
                            dirty = true;
                        }
                        continue;
                    }

                    if e.detail == 1 {
                        if let Some(thumb) = hits.sb_thumb {
                            if thumb.contains(px, py) {
                                st.sb_drag_offset = Some(py - thumb.y);
                                continue;
                            }
                        }
                        if hits.search_clear.map(|r| r.contains(px, py)).unwrap_or(false) {
                            st.filter.clear();
                            st.search_focused = true;
                            dirty = true;
                            continue;
                        }
                        if hits.search_box.contains(px, py) {
                            st.search_focused = true;
                            dirty = true;
                            continue;
                        } else if st.search_focused {
                            st.search_focused = false;
                            dirty = true;
                        }
                    } else if e.detail == 3 && hits.body_rect.contains(px, py) {
                        let rx = e.root_x as i32;
                        let ry = e.root_y as i32;
                        // The menu's modal loop blocks the motion queue: take the hover
                        // spot from the click so no stale tile stays lit under the menu.
                        st.hover_x = px;
                        st.hover_y = py;
                        if let Some((tid, _)) = hits.tiles.iter().find(|(_, r)| r.contains(px, py))
                        {
                            let tid_c = tid.clone();
                            st.selected_id = Some(tid_c.clone());
                            hits = render_main_window(&mut surf, &mut text, &mut pics, &mut st, w, h);
                            let _ = surf.present(&conn, win.window, win.gc, win.depth);
                            if let Some(tile) = st.current_tile().cloned() {
                                let menu_items = build_tile_menu(&tile, st.page.as_ref());
                                let mut re = || {
                                    let _ = surf.present(&conn, win.window, win.gc, win.depth);
                                };
                                if let Some(picked) = show_context_menu_with_expose(
                                    &conn, screen_num, &mut text, &mut icons, &menu_items,
                                    rx, ry, scale, None, Some(st.light), Some(&mut re),
                                ) {
                                    pending_cmd = Some(picked);
                                }
                            }
                        } else {
                            let menu_items = build_space_menu(st.page.as_ref());
                            let mut re = || {
                                let _ = surf.present(&conn, win.window, win.gc, win.depth);
                            };
                            if let Some(picked) = show_context_menu_with_expose(
                                &conn, screen_num, &mut text, &mut icons, &menu_items,
                                rx, ry, scale, None, Some(st.light), Some(&mut re),
                            ) {
                                pending_cmd = Some(picked);
                            }
                        }
                    }
                }
                Event::ButtonRelease(e) if e.event == win.window && e.detail == 1 => {
                    if st.sb_drag_offset.is_some() {
                        st.sb_drag_offset = None;
                        continue;
                    }
                    let px = e.event_x as i32;
                    let py = e.event_y as i32;
                    if hits.refresh_btn.contains(px, py) {
                        pending_cmd = Some("refresh".to_string());
                    } else if let Some((k, _, en)) =
                        hits.cmd_btns.iter().find(|(_, r, _)| r.contains(px, py))
                    {
                        if *en {
                            pending_cmd = Some(k.clone());
                        }
                    } else if hits.body_rect.contains(px, py)
                        && hits.turn_off_btn.map(|r| r.contains(px, py)).unwrap_or(false)
                    {
                        pending_cmd = Some("printing_off".to_string());
                    } else if hits.body_rect.contains(px, py)
                        && (hits.turn_on_btn.map(|r| r.contains(px, py)).unwrap_or(false)
                            || hits
                                .print_toggle_on_btn
                                .map(|r| r.contains(px, py))
                                .unwrap_or(false))
                    {
                        pending_cmd = Some("printing_on".to_string());
                    } else if hits.body_rect.contains(px, py) {
                        if let Some((sec, _)) = hits
                            .group_headers
                            .iter()
                            .find(|(_, r)| r.contains(px, py))
                        {
                            if st.folded.contains(sec) {
                                st.folded.remove(sec);
                            } else {
                                st.folded.insert(sec.clone());
                            }
                            dirty = true;
                        } else if let Some((tid, _)) =
                            hits.tiles.iter().find(|(_, r)| r.contains(px, py))
                        {
                            let now = Instant::now();
                            let is_dbl = st
                                .last_click_tile
                                .as_ref()
                                .map(|(prev, t)| {
                                    prev == tid
                                        && now.duration_since(*t) < Duration::from_millis(450)
                                })
                                .unwrap_or(false);
                            st.selected_id = Some(tid.clone());
                            st.last_click_tile = Some((tid.clone(), now));
                            st.status_msg.clear();
                            dirty = true;
                            if is_dbl {
                                st.last_click_tile = None;
                                pending_cmd = Some("open_default".to_string());
                            }
                        } else {
                            st.selected_id = None;
                            st.status_msg.clear();
                            dirty = true;
                        }
                    }
                }
                Event::KeyPress(e) if e.event == win.window => {
                    let ctrl = e.state.contains(KeyButMask::CONTROL);
                    let alt = e.state.contains(KeyButMask::MOD1);
                    if pkeys.is_keycode(e.detail, XK_F5) {
                        pending_cmd = Some("refresh".to_string());
                    } else if pkeys.is_keycode(e.detail, XK_F1) {
                        let mut re = || {
                            let _ = surf.present(&conn, win.window, win.gc, win.depth);
                        };
                        common_dialogs::show_about_dialog(
                            &conn,
                            screen_num,
                            win.window,
                            &mut text,
                            scale,
                            st.light,
                            &AboutInfo {
                                app_name: i18n::tr(TITLE),
                                version: env!("CARGO_PKG_VERSION"),
                                summary: i18n::tr("Native NFUA OS Devices and Printers Control Panel."),
                                bullets: &[
                                    i18n::tr("Unified physical device tiles (USB, Bluetooth, Monitors, Printers, Phones & Cameras)"),
                                    i18n::tr("Native BlueZ, UDisks2, CUPS & Avahi DNS-SD integration"),
                                    i18n::tr("Zero-flicker 200% HiDPI rendering & fail-closed safety gates"),
                                ],
                                shortcuts: &[
                                    ("F5", i18n::tr("Refresh devices")),
                                    ("Ctrl+F / Ctrl+E", i18n::tr("Search devices")),
                                    ("Alt+Enter", i18n::tr("Device Properties")),
                                    ("Delete", i18n::tr("Remove device / printer")),
                                    ("Ctrl+W", i18n::tr("Close window")),
                                ],
                                footer: "NFUA OS",
                            },
                            &mut re,
                        );
                    } else if ctrl && (pkeys.is_keycode(e.detail, XK_F_LOW) || pkeys.is_keycode(e.detail, XK_E_LOW)) {
                        st.search_focused = true;
                        dirty = true;
                    } else if ctrl && pkeys.is_keycode(e.detail, XK_W_LOW) {
                        quit = true;
                    } else if alt && pkeys.is_keycode(e.detail, XK_RETURN) {
                        pending_cmd = Some("properties".to_string());
                    } else if pkeys.is_keycode(e.detail, XK_DELETE) && !st.search_focused {
                        pending_cmd = Some("remove".to_string());
                    } else if pkeys.is_keycode(e.detail, XK_ESCAPE) {
                        if !st.filter.is_empty() {
                            st.filter.clear();
                            dirty = true;
                        } else if st.search_focused {
                            st.search_focused = false;
                            dirty = true;
                        }
                    } else if st.search_focused {
                        if ctrl && pkeys.is_keycode(e.detail, XK_A_LOW) {
                            st.filter.clear();
                            dirty = true;
                        } else if pkeys.is_keycode(e.detail, XK_BACKSPACE) {
                            st.filter.pop();
                            dirty = true;
                        } else if !ctrl && !alt {
                            if let Some(ch) = keycode_to_char(&conn, e.detail, e.state) {
                                st.filter.push(ch);
                                dirty = true;
                            }
                        }
                    } else if pkeys.is_keycode(e.detail, XK_PAGE_DOWN) {
                        st.scroll_y += hits.body_rect.h / 2;
                        dirty = true;
                    } else if pkeys.is_keycode(e.detail, XK_PAGE_UP) {
                        st.scroll_y = (st.scroll_y - hits.body_rect.h / 2).max(0);
                        dirty = true;
                    } else if pkeys.is_keycode(e.detail, XK_RIGHT)
                        || pkeys.is_keycode(e.detail, XK_LEFT)
                        || pkeys.is_keycode(e.detail, XK_DOWN)
                        || pkeys.is_keycode(e.detail, XK_UP)
                    {
                        let ids: Vec<String> = st.nav_ids();
                        if !ids.is_empty() {
                            let cur_i = st
                                .selected_id
                                .as_deref()
                                .and_then(|sid| ids.iter().position(|id| id == sid));
                            let next_i = if pkeys.is_keycode(e.detail, XK_RIGHT) || pkeys.is_keycode(e.detail, XK_DOWN) {
                                cur_i.map(|i| (i + 1).min(ids.len() - 1)).unwrap_or(0)
                            } else {
                                cur_i.map(|i| i.saturating_sub(1)).unwrap_or(0)
                            };
                            st.selected_id = Some(ids[next_i].clone());
                            reveal_selected = true;
                            dirty = true;
                        }
                    } else if pkeys.is_keycode(e.detail, XK_RETURN) && st.selected_id.is_some() {
                        pending_cmd = Some("open_default".to_string());
                    }
                }
                Event::ClientMessage(e)
                    if e.window == win.window
                        && e.type_ == win.wm_protocols
                        && e.data.as_data32()[0] == win.wm_delete_window =>
                {
                    quit = true;
                }
                _ => {}
            }
        }

        // Apply coalesced pointer motion
        if let Some((mx, my)) = latest_motion {
            let before = hits.hover_sig(st.hover_x, st.hover_y);
            st.hover_x = mx;
            st.hover_y = my;
            let hover_changed = before != hits.hover_sig(mx, my);
            if let Some(drag_off) = st.sb_drag_offset {
                if let (Some(track), Some(thumb)) = (hits.sb_track, hits.sb_thumb) {
                    let travel = (track.h - thumb.h).max(1);
                    let max_scroll = (hits.content_h - hits.body_rect.h).max(0);
                    let pos = (my - drag_off - track.y).clamp(0, travel);
                    st.scroll_y = ((pos as i64 * max_scroll as i64) / travel as i64) as i32;
                }
            }
            let in_body = hits.body_rect.contains(mx, my);
            let cursor = if hits.search_box.contains(mx, my)
                && !hits.search_clear.map(|r| r.contains(mx, my)).unwrap_or(false)
            {
                CursorKind::Text
            } else if hits.refresh_btn.contains(mx, my)
                || hits.cmd_btns.iter().any(|(_, r, en)| *en && r.contains(mx, my))
                || hits.search_clear.map(|r| r.contains(mx, my)).unwrap_or(false)
                || (in_body
                    && (hits.group_headers.iter().any(|(_, r)| r.contains(mx, my))
                        || hits.turn_off_btn.map(|r| r.contains(mx, my)).unwrap_or(false)
                        || hits.turn_on_btn.map(|r| r.contains(mx, my)).unwrap_or(false)
                        || hits
                            .print_toggle_on_btn
                            .map(|r| r.contains(mx, my))
                            .unwrap_or(false)
                        || hits.tiles.iter().any(|(_, r)| r.contains(mx, my))))
            {
                CursorKind::Pointer
            } else {
                CursorKind::Arrow
            };
            cursors.set(&conn, win.window, cursor);
            if hover_changed || st.sb_drag_offset.is_some() {
                dirty = true;
            }
        }

        // Execute any triggered command
        if let Some(cmd) = pending_cmd {
            execute_command(
                &conn,
                screen_num,
                win.window,
                &mut surf,
                win.gc,
                win.depth,
                &mut text,
                &mut icons,
                &mut pics,
                &mut st,
                &cmd,
                &read_tx,
                &act_tx,
                &trigger_refresh,
            );
            dirty = true;
        }

        if dirty {
            hits = render_main_window(&mut surf, &mut text, &mut pics, &mut st, w, h);
            if reveal_selected {
                // Arrow keys may select a tile below / above the fold: scroll it into view.
                let span = st.selected_id.as_deref().and_then(|sid| {
                    hits.tile_spans.iter().find(|(id, _, _)| id == sid)
                });
                if let Some((_, top, bottom)) = span {
                    let body = hits.body_rect;
                    let want = scroll_to_reveal(st.scroll_y, *top, *bottom, body.y, body.y + body.h);
                    if want != st.scroll_y {
                        st.scroll_y = want;
                        hits = render_main_window(&mut surf, &mut text, &mut pics, &mut st, w, h);
                    }
                }
            }
            let _ = surf.present(&conn, win.window, win.gc, win.depth);
            dirty = false;
        }

        if !quit && !quit_requested() {
            let mut extra: Vec<RawFd> = Vec::new();
            if let Some(ref wt) = theme_watch {
                extra.push(wt.as_raw_fd());
            }
            if let Some(ref srv) = ipc_server {
                extra.push(srv.listener_fd());
                extra.extend(srv.client_fds());
            }
            let busy = st.loading || st.actions_inflight > 0;
            // A forced `--theme` never reloads, so it needs no theme polling either.
            let theme_quiet = theme_watch.is_some() || opts.light_override.is_some();
            let timeout = main_loop_timeout(busy, theme_quiet, last_sig_check.elapsed());
            if !wait_for_input(&conn, &extra, timeout) {
                eprintln!("{APP}: X11 connection closed");
                quit = true;
            }
        }
    }

    // Save outer window geometry & folded group state cleanly on close
    if let Some(ref store) = geom_store {
        if let Some((ox, oy, ow, oh)) = window_geom::query_outer_geometry(&conn, win.root, win.window) {
            let maxd = window_geom::is_maximized(&conn, win.window);
            let _ = store.save("main", SavedGeom::new(ox, oy, ow, oh, maxd, scale));
        }
    }
    save_folded(&st.folded);

    surf.release(&conn);
    cursors.release(&conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    0
}

fn build_tile_menu(t: &Tile, page: Option<&Page>) -> Vec<MenuItem> {
    let mut order: Vec<Option<(&str, String)>> = vec![
        Some(("add_found", i18n::tr("Add this printer").into())),
        Some(("import_media", i18n::tr("Import photos and videos").into())),
        Some(("open_device", i18n::tr("Open").into())),
        None,
        Some(("see_printing", i18n::tr("See what's printing").into())),
        Some(("set_default", i18n::tr("Set as default printer").into())),
        Some(("prefs", i18n::tr("Printing preferences").into())),
        Some(("test_page", i18n::tr("Print a test page").into())),
        None,
        Some(("eject", format!("{} {}", i18n::tr("Eject"), t.name))),
        Some(("connect", i18n::tr("Connect").into())),
        Some(("disconnect", i18n::tr("Disconnect").into())),
        None,
        Some(("devmgr", i18n::tr("Device Manager").into())),
        Some(("troubleshoot", i18n::tr("Troubleshoot").into())),
        None,
        Some(("remove", i18n::tr("Remove device").into())),
        None,
        Some(("properties", i18n::tr("Properties").into())),
    ];
    if t.actions.iter().any(|a| a == "add_printer") {
        order.insert(0, Some(("add_printer", i18n::tr("Add a printer").into())));
    }

    let mut out = Vec::new();
    let mut last_sep = true;
    for entry in order {
        match entry {
            None => {
                if !last_sep {
                    out.push(MenuItem::Separator);
                    last_sep = true;
                }
            }
            Some((key, label)) => {
                if t.actions.iter().any(|a| a == key) {
                    let enabled = if key == "import_media" || key == "open_device" {
                        let act = if key == "import_media" { "import" } else { "open-device" };
                        actions::plan(act, Some(t), "", page).possible
                    } else {
                        true
                    };
                    let mut item = MenuItem::action(key, label).with_enabled(enabled);
                    if key == "remove" {
                        item = item.with_danger();
                    }
                    out.push(item);
                    last_sep = false;
                }
            }
        }
    }
    while matches!(out.last(), Some(MenuItem::Separator)) {
        out.pop();
    }
    out
}

fn build_space_menu(page: Option<&Page>) -> Vec<MenuItem> {
    let mut out = vec![
        MenuItem::action("add_device", i18n::tr("Add devices and printers")),
        MenuItem::action("add_printer", i18n::tr("Add a printer")),
    ];
    if let Some(svc) = page.map(|p| p.printing.service.as_str()) {
        if svc == "on" {
            out.push(MenuItem::action("printing_off", i18n::tr("Turn off printing")));
        } else if svc == "off" {
            out.push(MenuItem::action("printing_on", i18n::tr("Turn on printing")));
        }
    }
    out.push(MenuItem::Separator);
    out.push(MenuItem::action("devmgr", i18n::tr("Device Manager")));
    out.push(MenuItem::Separator);
    out.push(MenuItem::action("refresh", i18n::tr("Refresh")).with_shortcut("F5"));
    out
}

#[allow(clippy::too_many_arguments)]
fn execute_command(
    conn: &RustConnection,
    screen_num: usize,
    win_id: Window,
    surf: &mut ShmSurface,
    gc: u32,
    depth: u8,
    text: &mut TextEngine,
    icons: &mut IconLoader,
    pics: &mut Pictures,
    st: &mut AppState,
    cmd: &str,
    read_tx: &mpsc::Sender<Option<Page>>,
    act_tx: &mpsc::Sender<Result<String, String>>,
    trigger_refresh: &dyn Fn(&mut AppState, &mpsc::Sender<Option<Page>>),
) {
    let pal = st.palette();
    let cur = st.current_tile().cloned();

    let effective_cmd = if cmd == "open_default" {
        if let Some(ref t) = cur {
            let mut first = ["add_found", "import_media", "see_printing"]
                .into_iter()
                .find(|k| t.actions.iter().any(|a| a == k))
                .unwrap_or("properties");
            if first == "import_media"
                && !actions::plan("import", Some(t), "", st.page.as_ref()).possible
            {
                first = if actions::plan("open-device", Some(t), "", st.page.as_ref()).possible {
                    "open_device"
                } else {
                    "properties"
                };
            }
            first
        } else {
            return;
        }
    } else {
        cmd
    };

    let spawn_action = |st: &mut AppState, label: &str, pa: PerformAction| {
        st.status_msg = format!("{}...", i18n::tr_dyn(label));
        st.actions_inflight += 1;
        let tx = act_tx.clone();
        thread::spawn(move || {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| actions::perform(pa)))
                .unwrap_or_else(|_| Err(i18n::tr("The action stopped unexpectedly.").to_string()));
            let _ = tx.send(res);
        });
    };

    match effective_cmd {
        "refresh" => trigger_refresh(st, read_tx),
        "add_device" => {
            let mut rep = || { let _ = surf.present(conn, win_id, gc, depth); };
            if let DialogOutcome::RefreshNeeded(msg) = dialogs_ui::show_add_device(
                conn, screen_num, win_id, st.page.as_ref(), text, pics, st.scale, &pal, &mut rep,
            ) {
                if let Some(m) = msg { st.status_msg = m; }
                trigger_refresh(st, read_tx);
            }
        }
        "add_printer" => {
            let usb_t = cur
                .as_ref()
                .filter(|t| t.actions.iter().any(|a| a == "add_printer"));
            let mut rep = || { let _ = surf.present(conn, win_id, gc, depth); };
            if let DialogOutcome::RefreshNeeded(msg) = dialogs_ui::show_add_printer(
                conn, screen_num, win_id, st.page.as_ref(), usb_t, text, pics, st.scale, &pal, &mut rep,
            ) {
                if let Some(m) = msg { st.status_msg = m; }
                trigger_refresh(st, read_tx);
            }
        }
        "devmgr" => {
            let dp = cur
                .as_ref()
                .filter(|t| t.kind != "computer")
                .and_then(|t| t.devpath.as_deref());
            if let Some(argv) = actions::devmgr_command(dp) {
                match launch_detached(&argv) {
                    Ok(()) => st.status_msg = i18n::tr("Opening Device Manager...").to_string(),
                    Err(e) => st.status_msg = format!("{}: {e}", i18n::tr("Device Manager")),
                }
            } else {
                st.status_msg = i18n::tr("Device Manager is not installed.").to_string();
            }
        }
        "printing_on" => {
            let p = actions::plan("printing-on", None, "", st.page.as_ref());
            if let Some(g) = p.gate {
                st.status_msg = dialogs_ui::localize_status(&g);
                return;
            }
            spawn_action(st, actions::action_label("printing-on"), PerformAction::PrintingOn);
        }
        "printing_off" => {
            let p = actions::plan("printing-off", None, "", st.page.as_ref());
            if let Some(g) = p.gate {
                st.status_msg = dialogs_ui::localize_status(&g);
                return;
            }
            if !p.possible {
                st.status_msg = dialogs_ui::localize_status(&p.why);
                return;
            }
            let body = if i18n::current_locale() == "en" {
                p.confirm.unwrap_or_else(|| "Turn off printing?".to_string())
            } else {
                let jobs_n: usize = st
                    .page
                    .as_ref()
                    .map(|pg| pg.printing.printers.iter().map(|q| q.jobs.len()).sum())
                    .unwrap_or(0);
                if jobs_n > 0 {
                    format!(
                        "{} ({}: {jobs_n})",
                        i18n::tr("Turn off printing?"),
                        i18n::tr("Documents")
                    )
                } else {
                    i18n::tr("Turn off printing?").to_string()
                }
            };
            let mut rep = || { let _ = surf.present(conn, win_id, gc, depth); };
            if common_dialogs::show_confirm_dialog(
                conn, screen_num, win_id, text, st.scale, st.light,
                &ConfirmOpts {
                    title: i18n::tr("Turn off printing"),
                    heading: i18n::tr("Turn off printing?"),
                    body: &body,
                    confirm_label: i18n::tr("Yes"),
                    cancel_label: i18n::tr("No"),
                    danger: false,
                },
                &mut rep,
            ) {
                spawn_action(st, actions::action_label("printing-off"), PerformAction::PrintingOff);
            }
        }
        "properties" => {
            if let Some(ref t) = cur {
                let mut rep = || { let _ = surf.present(conn, win_id, gc, depth); };
                match dialogs_ui::show_properties_modal(
                    conn, screen_num, win_id, t, text, pics, st.scale, &pal, &mut rep,
                ) {
                    DialogOutcome::OpenDevmgr(dp) => {
                        if let Some(argv) = actions::devmgr_command(dp.as_deref()) {
                            let _ = launch_detached(&argv);
                        }
                    }
                    DialogOutcome::OpenPrefs(pt) => {
                        let mut rep2 = || { let _ = surf.present(conn, win_id, gc, depth); };
                        if let DialogOutcome::RefreshNeeded(_) = dialogs_ui::show_prefs(
                            conn, screen_num, win_id, &pt, text, st.scale, &pal, &mut rep2,
                        ) {
                            trigger_refresh(st, read_tx);
                        }
                    }
                    _ => {}
                }
            }
        }
        "troubleshoot" => {
            if let Some(ref t) = cur {
                let mut rep = || { let _ = surf.present(conn, win_id, gc, depth); };
                dialogs_ui::show_troubleshoot(
                    conn, screen_num, win_id, t, st.page.as_ref(), text, st.scale, &pal, &mut rep,
                );
            }
        }
        "see_printing" => {
            if let Some(ref t) = cur {
                let mut rep = || { let _ = surf.present(conn, win_id, gc, depth); };
                if let DialogOutcome::RefreshNeeded(_) = dialogs_ui::show_queue(
                    conn, screen_num, win_id, t, text, icons, pics, st.scale, st.light, &pal, &mut rep,
                ) {
                    trigger_refresh(st, read_tx);
                }
            }
        }
        "prefs" => {
            if let Some(ref t) = cur {
                let mut rep = || { let _ = surf.present(conn, win_id, gc, depth); };
                if let DialogOutcome::RefreshNeeded(_) = dialogs_ui::show_prefs(
                    conn, screen_num, win_id, t, text, st.scale, &pal, &mut rep,
                ) {
                    trigger_refresh(st, read_tx);
                }
            }
        }
        "eject" => {
            if let Some(t) = cur.filter(|t| t.actions.iter().any(|a| a == "eject")) {
                let p = actions::plan("eject", Some(&t), "", st.page.as_ref());
                if let Some(g) = p.gate {
                    st.status_msg = dialogs_ui::localize_status(&g);
                    return;
                }
                spawn_action(st, "Eject", PerformAction::Eject(t));
            }
        }
        "set_default" => {
            if let Some(t) = cur.filter(|t| t.actions.iter().any(|a| a == "set_default")) {
                let p = actions::plan("set-default", Some(&t), "", st.page.as_ref());
                if let Some(g) = p.gate {
                    st.status_msg = dialogs_ui::localize_status(&g);
                    return;
                }
                spawn_action(st, "Set as default printer", PerformAction::SetDefault(t));
            }
        }
        "add_found" => {
            if let Some(t) = cur.filter(|t| t.actions.iter().any(|a| a == "add_found")) {
                let p = actions::plan("add-found", Some(&t), "", st.page.as_ref());
                if let Some(g) = p.gate {
                    st.status_msg = dialogs_ui::localize_status(&g);
                    return;
                }
                if !p.possible {
                    if !p.why.is_empty() {
                        st.status_msg = dialogs_ui::localize_status(&p.why);
                    }
                    return;
                }
                let heading = if i18n::current_locale() == "en" {
                    format!("Add {}?", t.name)
                } else {
                    format!("{}: {}?", i18n::tr("Add"), t.name)
                };
                let body = if let Some(ref f) = t.tile_ref.found {
                    if i18n::current_locale() == "en" {
                        p.confirm.unwrap_or_else(|| {
                            format!(
                                "Add discovered printer {} ({})?",
                                f.name, f.uri
                            )
                        })
                    } else {
                        format!("{} ({})", f.name, f.uri)
                    }
                } else {
                    heading.clone()
                };
                let mut rep = || { let _ = surf.present(conn, win_id, gc, depth); };
                if common_dialogs::show_confirm_dialog(
                    conn, screen_num, win_id, text, st.scale, st.light,
                    &ConfirmOpts {
                        title: i18n::tr("Add a printer"),
                        heading: &heading,
                        body: &body,
                        confirm_label: i18n::tr("Yes"),
                        cancel_label: i18n::tr("No"),
                        danger: false,
                    },
                    &mut rep,
                ) {
                    spawn_action(st, "Add", PerformAction::AddFound(t));
                }
            }
        }
        "test_page" => {
            if let Some(t) = cur.filter(|t| t.actions.iter().any(|a| a == "test_page")) {
                let p = actions::plan("test-page", Some(&t), "", st.page.as_ref());
                if let Some(g) = p.gate {
                    st.status_msg = dialogs_ui::localize_status(&g);
                    return;
                }
                spawn_action(st, "Print a test page", PerformAction::TestPage(t));
            }
        }
        "connect" | "disconnect" => {
            if let Some(t) = cur.filter(|t| t.actions.iter().any(|a| a == effective_cmd)) {
                let p = actions::plan(effective_cmd, Some(&t), "", st.page.as_ref());
                if let Some(g) = p.gate {
                    st.status_msg = dialogs_ui::localize_status(&g);
                    return;
                }
                let pa = if effective_cmd == "connect" {
                    PerformAction::Connect(t)
                } else {
                    PerformAction::Disconnect(t)
                };
                spawn_action(st, actions::action_label(effective_cmd), pa);
            }
        }
        "remove" => {
            if let Some(t) = cur.filter(|t| t.actions.iter().any(|a| a == "remove")) {
                let p = actions::plan("remove", Some(&t), "", st.page.as_ref());
                if let Some(g) = p.gate {
                    st.status_msg = dialogs_ui::localize_status(&g);
                    return;
                }
                let heading = if i18n::current_locale() == "en" {
                    format!("Remove {}?", t.name)
                } else {
                    format!("{}: {}?", i18n::tr("Remove device"), t.name)
                };
                let body = if i18n::current_locale() == "en" {
                    p.confirm
                        .unwrap_or_else(|| format!("Are you sure you want to remove {}?", t.name))
                } else if let Some(ref q) = t.tile_ref.queue {
                    if !q.jobs.is_empty() {
                        format!(
                            "{} ({}: {})",
                            heading,
                            i18n::tr("Documents"),
                            q.jobs.len()
                        )
                    } else {
                        heading.clone()
                    }
                } else {
                    heading.clone()
                };
                let mut rep = || { let _ = surf.present(conn, win_id, gc, depth); };
                if common_dialogs::show_confirm_dialog(
                    conn, screen_num, win_id, text, st.scale, st.light,
                    &ConfirmOpts {
                        title: i18n::tr("Remove Device"),
                        heading: &heading,
                        body: &body,
                        confirm_label: i18n::tr("Yes"),
                        cancel_label: i18n::tr("No"),
                        danger: true,
                    },
                    &mut rep,
                ) {
                    spawn_action(st, "Remove device", PerformAction::Remove(t));
                }
            }
        }
        "import_media" | "open_device" => {
            if let Some(t) = cur.filter(|t| t.actions.iter().any(|a| a == effective_cmd)) {
                let act = if effective_cmd == "import_media" {
                    "import"
                } else {
                    "open-device"
                };
                let p = actions::plan(act, Some(&t), "", st.page.as_ref());
                if !p.possible {
                    st.status_msg = dialogs_ui::localize_status(&p.why);
                    return;
                }
                if let Some(ref m) = t.tile_ref.media {
                    if let Some(argv) = actions::media_command(act, &m.uri) {
                        match launch_detached(&argv) {
                            Ok(()) => {
                                st.status_msg = if i18n::current_locale() == "en" {
                                    format!("Opening {}...", t.name)
                                } else {
                                    format!("{}: {}...", i18n::tr("Open"), t.name)
                                };
                            }
                            Err(e) => st.status_msg = format!("{} ({}): {e}", i18n::tr("Failure"), argv.first().map_or(i18n::tr("Open"), String::as_str)),
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod contrast_tests {
    use super::*;

    #[test]
    fn accent_stays_visible_on_canvas() {
        for light in [false, true] {
            for acc in ["#000000", "#ffffff", "#ffff00", "#0078d7"] {
                let a = visible_accent(light, acc);
                let canvas = Palette::for_mode(light, a).tok.canvas;
                assert!(theme::contrast_ratio_rgb(a, canvas) >= 3.5, "{acc} light={light}");
            }
        }
    }
}

#[cfg(test)]
mod manual_qa_regressions {
    use super::*;

    // Keysyms of the physical "d" key on a `us,ua` keymap: [g1 lower, g1 upper, g2 lower, g2 upper].
    const D_KEY: [u32; 4] = [0x64, 0x44, 0x06d7, 0x06f7];
    const GROUP2: u16 = 1 << 13;
    const SHIFT: u16 = 1;
    const LOCK: u16 = 2;

    #[test]
    fn ukrainian_group_types_cyrillic_not_latin() {
        assert_eq!(decode_key_char(&D_KEY, 0), Some('d'));
        assert_eq!(decode_key_char(&D_KEY, GROUP2), Some('в'));
        assert_eq!(decode_key_char(&D_KEY, GROUP2 | SHIFT), Some('В'));
        assert_eq!(decode_key_char(&D_KEY, GROUP2 | LOCK), Some('В'));
        assert_eq!(decode_key_char(&D_KEY, GROUP2 | LOCK | SHIFT), Some('в'));
        assert_eq!(decode_key_char(&D_KEY, SHIFT), Some('D'));
        // A key without a second-group column falls back to the first group.
        assert_eq!(decode_key_char(&[0x31, 0x21], GROUP2), Some('1'));
        // A layout-only (single group) Ukrainian keymap types Cyrillic too.
        assert_eq!(decode_key_char(&[0x06c9, 0x06e9], 0), Some('и'));
        // Non-printing keys type nothing.
        assert_eq!(decode_key_char(&[0xff0d], 0), None);
    }

    #[test]
    fn cyrillic_keysyms_cover_ukrainian_letters_only() {
        // Decoding goes through the shared `nfua_common_rs::xkb` table.
        for (sym, ch) in [
            (0x06a4, 'є'), (0x06a6, 'і'), (0x06a7, 'ї'), (0x06ad, 'ґ'),
            (0x06b4, 'Є'), (0x06b6, 'І'), (0x06b7, 'Ї'), (0x06bd, 'Ґ'),
            (0x06b0, '№'), (0x06c0, 'ю'), (0x06c1, 'а'), (0x06e0, 'Ю'),
            (0x06f6, 'Ж'), (0x0100_0491, 'ґ'),
        ] {
            assert_eq!(decode_key_char(&[sym], 0), Some(ch), "keysym {sym:#x}");
        }
        // Letters outside the Ukrainian alphabet are not typed.
        for sym in [0x06a3, 0x06d9, 0x06dc, 0x06df, 0x06f9, 0x06fc, 0x06ff, 0x06a0, 0x0700] {
            assert_eq!(decode_key_char(&[sym], 0), None, "keysym {sym:#x}");
        }
    }

    #[test]
    fn altgr_types_ukrainian_ghe_with_upturn() {
        // The "u" key on `us,ua`: g1 u/U, g2 г/Г, g1 level 3/4 empty, g2 level 3/4 ґ/Ґ.
        const U_KEY: [u32; 8] = [0x75, 0x55, 0x06c7, 0x06e7, 0, 0, 0x06ad, 0x06bd];
        const MOD5: u16 = 1 << 7;
        assert_eq!(decode_key_char(&U_KEY, GROUP2), Some('г'));
        assert_eq!(decode_key_char(&U_KEY, GROUP2 | MOD5), Some('ґ'));
        assert_eq!(decode_key_char(&U_KEY, GROUP2 | MOD5 | SHIFT), Some('Ґ'));
        assert_eq!(decode_key_char(&U_KEY, 0), Some('u'));
    }

    #[test]
    fn malformed_key_rows_never_panic() {
        assert_eq!(decode_key_char(&[], 0), None);
        assert_eq!(decode_key_char(&[], u16::MAX), None);
        assert_eq!(decode_key_char(&[0], GROUP2 | SHIFT | LOCK), None);
        // Group 4 on a one-group row falls back to group 1.
        assert_eq!(decode_key_char(&[0x61, 0x41], 3 << 13), Some('a'));
        // Control code points from Unicode keysyms are not typed.
        assert_eq!(decode_key_char(&[0x0100_0007], 0), None);
        assert_eq!(decode_key_char(&[0x0110_ffff + 1], 0), None);
    }

    #[test]
    fn hover_repaints_only_when_the_hovered_element_changes() {
        let h = HitMap {
            body_rect: Rect::new(0, 100, 800, 400),
            tiles: vec![("a".into(), Rect::new(10, 110, 100, 80)), ("b".into(), Rect::new(120, 110, 100, 80))],
            refresh_btn: Rect::new(700, 10, 40, 40),
            ..Default::default()
        };
        // Moving inside one tile: same signature, no repaint.
        assert_eq!(h.hover_sig(20, 120), h.hover_sig(90, 180));
        // Tile to tile, tile to empty body, body to toolbar button: repaint.
        assert_ne!(h.hover_sig(20, 120), h.hover_sig(130, 120));
        assert_ne!(h.hover_sig(20, 120), h.hover_sig(400, 300));
        assert_ne!(h.hover_sig(400, 300), h.hover_sig(710, 20));
        // Off-window (-1, -1) after LeaveNotify is a valid, empty signature.
        assert_eq!(h.hover_sig(-1, -1), HoverSig::default());
    }

    #[test]
    fn idle_loop_blocks_and_busy_loop_polls() {
        let z = Duration::ZERO;
        assert_eq!(main_loop_timeout(false, true, z), -1);
        assert_eq!(main_loop_timeout(true, true, z), BUSY_POLL_MS);
        assert_eq!(main_loop_timeout(true, false, z), BUSY_POLL_MS);
        // inotify missing: poll the theme files every 400 ms, never with a 0 / negative wait.
        assert_eq!(main_loop_timeout(false, false, z), 400);
        assert_eq!(main_loop_timeout(false, false, Duration::from_millis(150)), 250);
        assert_eq!(main_loop_timeout(false, false, Duration::from_secs(9)), 1);
    }

    #[test]
    fn search_folds_cyrillic_case() {
        assert!(matches_filter("Навушники Звук", &"навушники".to_lowercase()));
        assert!(matches_filter("ПРИНТЕР У ЗАЛІ", &"Залі".to_lowercase()));
        assert!(!matches_filter("Клавіатура", "миша"));
    }

    #[test]
    fn reveal_scrolls_only_as_far_as_needed() {
        // Body spans window y 100..500.
        assert_eq!(scroll_to_reveal(0, 150, 300, 100, 500), 0); // already visible
        assert_eq!(scroll_to_reveal(0, 450, 650, 100, 500), 150); // below: bottom edge lands at 500
        assert_eq!(scroll_to_reveal(300, 150, 300, 100, 500), 50); // above: top edge lands at 100
        assert_eq!(scroll_to_reveal(200, 50, 120, 100, 500), 0); // never negative
        // Taller than the view: keep the top edge visible.
        assert_eq!(scroll_to_reveal(0, 600, 1200, 100, 500), 500);
    }
}
