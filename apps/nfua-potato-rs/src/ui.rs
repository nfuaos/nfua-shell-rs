//! Native Pure-Rust UI renderer & hit-tester for `nfua-potato`.
//!
//! Flat dark utility palette, strict 90° corners, edge-snapped HiDPI geometry (100%–200%),
//! 1-bit hard-pixel Arial via `TextEngine`, and genuine interactive `VScrollbar`.
//! Every fixed label is measured: anything that would not fit is recorded in
//! [`UiState::clipped`] (checked by the EN/УКР width tests at the minimum window size).

use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

use crate::engine::{AppRow, MemSnap, PotatoConfig, PotatoState, RowDisposition};
use crate::l10n::{t, tf};

pub const LOGICAL_W: f32 = 660.0;
pub const LOGICAL_H: f32 = 640.0;
pub const MIN_W: f32 = 540.0;
pub const MIN_H: f32 = 480.0;

const BG: (u8, u8, u8) = (0x14, 0x16, 0x1a);
const PANEL: (u8, u8, u8) = (0x1b, 0x1f, 0x26);
const PANEL_ALT: (u8, u8, u8) = (0x17, 0x1a, 0x20);
const BORDER: (u8, u8, u8) = (0x2e, 0x34, 0x40);
const TEXT: (u8, u8, u8) = (0xe8, 0xed, 0xf5);
const MUTED: (u8, u8, u8) = (0x94, 0x9f, 0xb0);
const ACCENT: (u8, u8, u8) = (0x38, 0xbd, 0xf8);
const GOOD: (u8, u8, u8) = (0x22, 0xc5, 0x5e);
const GOOD_BG: (u8, u8, u8) = (0x14, 0x33, 0x22);
const WARN: (u8, u8, u8) = (0xf5, 0x9e, 0x0b);
const WARN_BG: (u8, u8, u8) = (0x36, 0x25, 0x10);
const BAD: (u8, u8, u8) = (0xef, 0x44, 0x44);
const BTN_BG: (u8, u8, u8) = (0x24, 0x2a, 0x34);
const BTN_HOVER: (u8, u8, u8) = (0x2e, 0x36, 0x44);
const TRACK_BG: (u8, u8, u8) = (0x16, 0x19, 0x1f);
const THUMB_BG: (u8, u8, u8) = (0x4a, 0x55, 0x68);
const THUMB_HOVER: (u8, u8, u8) = (0x64, 0x74, 0x8b);

type Rgb = (u8, u8, u8);

/// Label of the main button while Potato Mode is on (the footer names the same button).
pub const RESTORE_LABEL: &str = "UNFREEZE & RESTORE";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitAction {
    TogglePotato,
    ThawAll,
    Refresh,
    OptWallpaper,
    OptFreeze,
    OptCleanRam,
    OptGameMode,
    OptCloseWindows,
    ToggleExclude(usize),
}

#[derive(Debug, Clone, Copy)]
pub struct HitRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub action: HitAction,
}

impl HitRect {
    pub fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

pub struct UiState {
    pub cfg: PotatoConfig,
    pub state: PotatoState,
    pub mem: MemSnap,
    pub rows: Vec<AppRow>,
    pub scroll: i32,
    pub max_scroll: i32,
    pub vbar: Option<VScrollbar>,
    pub bar_drag_grab: Option<i32>,
    pub list_rect: (i32, i32, i32, i32),
    pub hits: Vec<HitRect>,
    pub hover: Option<HitAction>,
    pub hover_bar: bool,
    pub banner: String,
    pub banner_err: bool,
    /// Fixed labels that did not fit their space in the last render.
    pub clipped: Vec<String>,
}

impl UiState {
    pub fn new(cfg: PotatoConfig, state: PotatoState, mem: MemSnap, rows: Vec<AppRow>) -> Self {
        Self {
            cfg,
            state,
            mem,
            rows,
            scroll: 0,
            max_scroll: 0,
            vbar: None,
            bar_drag_grab: None,
            list_rect: (0, 0, 0, 0),
            hits: Vec::new(),
            hover: None,
            hover_bar: false,
            banner: String::new(),
            banner_err: false,
            clipped: Vec::new(),
        }
    }

    pub fn hit_at(&self, x: i32, y: i32) -> Option<HitAction> {
        self.hits.iter().rev().find(|h| h.contains(x, y)).map(|h| h.action)
    }

    pub fn in_list(&self, x: i32, y: i32) -> bool {
        let (lx, ly, lw, lh) = self.list_rect;
        x >= lx && x < lx + lw && y >= ly && y < ly + lh
    }

    pub fn scroll_by(&mut self, delta: i32) -> bool {
        let next = (self.scroll + delta).clamp(0, self.max_scroll);
        if next != self.scroll {
            self.scroll = next;
            true
        } else {
            false
        }
    }
}

#[inline]
fn snap(v: f32, s: f32) -> i32 {
    (v * s).round() as i32
}

#[inline]
fn snap_rect(lx: f32, ly: f32, lw: f32, lh: f32, s: f32) -> (i32, i32, i32, i32) {
    let x0 = (lx * s).round() as i32;
    let y0 = (ly * s).round() as i32;
    let x1 = ((lx + lw) * s).round() as i32;
    let y1 = ((ly + lh) * s).round() as i32;
    (x0, y0, (x1 - x0).max(1), (y1 - y0).max(1))
}

fn fmt_gb(mb: u64) -> String {
    if mb >= 1024 {
        tf("{n} GB", &[("n", &format!("{:.2}", mb as f64 / 1024.0))])
    } else {
        tf("{n} MB", &[("n", &mb.to_string())])
    }
}

/// Draw a fixed label between `x` and `right`, recording it when it does not fit.
#[allow(clippy::too_many_arguments)]
fn label(
    surf: &mut ShmSurface,
    te: &mut TextEngine,
    clipped: &mut Vec<String>,
    x: i32,
    baseline: i32,
    right: i32,
    text: &str,
    px: f32,
    scale: f32,
    role: FontRole,
    col: (u8, u8, u8),
) -> i32 {
    if te.measure_width(text, px, scale, role) > right - x {
        clipped.push(text.to_string());
    }
    surf.draw_text(te, x, baseline, right, text, px, scale, role, col)
}

/// Greedy word wrap into lines no wider than `max_w` physical px.
pub fn wrap_words(te: &mut TextEngine, text: &str, max_w: i32, px: f32, scale: f32, role: FontRole) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        let cand = if cur.is_empty() { word.to_string() } else { format!("{cur} {word}") };
        if cur.is_empty() || te.measure_width(&cand, px, scale, role) <= max_w {
            cur = cand;
        } else {
            lines.push(std::mem::take(&mut cur));
            cur = word.to_string();
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

/// Footer hint: names the real main-button label.
pub fn footer_hint(active: bool) -> String {
    if active {
        tf("Potato Mode is on. Press {btn} or run nfua-potato --off.", &[("btn", t(RESTORE_LABEL))])
    } else {
        t("System, audio, Steam and games keep running. Apps started later run free. Click a row to keep an app.").into()
    }
}

const FOOTER_LINES: usize = 2;
const FOOTER_PX: f32 = 10.0;
const FOOTER_LINE_H: f32 = 13.0;

pub fn render(surf: &mut ShmSurface, te: &mut TextEngine, ui: &mut UiState, scale: f32) {
    ui.hits.clear();
    ui.clipped.clear();
    let mut clipped = std::mem::take(&mut ui.clipped);
    let w_px = surf.width() as i32;
    let h_px = surf.height() as i32;
    let lw = w_px as f32 / scale;
    let lh = h_px as f32 / scale;
    let b1 = (1.0 * scale).round().max(1.0) as i32;

    surf.clear(BG);

    let pad = 16.0;
    let content_w = (lw - pad * 2.0).max(200.0);

    // 1. Header bar: logo, title, status pill; Refresh + Thaw All on the right.
    let (logo_x, logo_y, logo_sz, _) = snap_rect(pad, 14.0, 22.0, 22.0, scale);
    surf.draw_nfua_logo_3x3(logo_x, logo_y, logo_sz);

    let btn_h_l = 24.0;
    let btn_px = 10.5;
    let btn_w_l = |te: &mut TextEngine, s: &str| -> f32 {
        (te.measure_width(s, btn_px, scale, FontRole::UiBold) as f32 / scale + 18.0).max(64.0).ceil()
    };
    let thaw_label = t("Thaw All");
    let ref_label = t("Refresh");
    let thaw_w_l = btn_w_l(te, thaw_label);
    let ref_w_l = btn_w_l(te, ref_label);
    let thaw_x_l = lw - pad - thaw_w_l;
    let ref_x_l = thaw_x_l - 8.0 - ref_w_l;

    let title = t("POTATO MODE");
    let (asc15, dsc15, _) = te.line_metrics(15.0, scale, FontRole::UiBold);
    let title_x = snap(pad + 30.0, scale);
    let title_w = label(
        surf,
        te,
        &mut clipped,
        title_x,
        logo_y + (logo_sz + asc15 - dsc15) / 2,
        snap(ref_x_l - 8.0, scale),
        title,
        15.0,
        scale,
        FontRole::UiBold,
        TEXT,
    );

    let pill_text = if ui.state.active { t("ON") } else { t("OFF") };
    let pill_tw = te.measure_width(pill_text, 10.5, scale, FontRole::UiBold);
    let pill_x = title_x + title_w + snap(10.0, scale);
    let pill_y = snap(15.0, scale);
    let pill_h = snap(20.0, scale);
    let pill_w = pill_tw + snap(14.0, scale);
    if pill_x + pill_w > snap(ref_x_l - 6.0, scale) {
        clipped.push(format!("header: {title} + {pill_text}"));
    }
    let (pbg, pfg, pbd) = if ui.state.active {
        (GOOD_BG, GOOD, GOOD)
    } else {
        (PANEL, MUTED, BORDER)
    };
    surf.fill_rect(pill_x, pill_y, pill_w, pill_h, pbg);
    surf.stroke_rect(pill_x, pill_y, pill_w, pill_h, b1, pbd);
    let (asc10, dsc10, _) = te.line_metrics(10.5, scale, FontRole::UiBold);
    surf.draw_text(
        te,
        pill_x + (pill_w - pill_tw) / 2,
        pill_y + (pill_h + asc10 - dsc10) / 2,
        pill_x + pill_w,
        pill_text,
        10.5,
        scale,
        FontRole::UiBold,
        pfg,
    );

    draw_button(
        surf,
        te,
        ui,
        &mut clipped,
        snap_rect(ref_x_l, 13.0, ref_w_l, btn_h_l, scale),
        ref_label,
        HitAction::Refresh,
        (BTN_BG, BORDER, TEXT),
        scale,
        b1,
    );
    draw_button(
        surf,
        te,
        ui,
        &mut clipped,
        snap_rect(thaw_x_l, 13.0, thaw_w_l, btn_h_l, scale),
        thaw_label,
        HitAction::ThawAll,
        (WARN_BG, WARN, WARN),
        scale,
        b1,
    );

    // 2. Primary toggle button: bold label + small second line.
    let mut cy = 48.0;
    let main_btn_h = 42.0;
    let main_rect = snap_rect(pad, cy, content_w, main_btn_h, scale);
    let (mbg, mbd, mfg, mlabel, msub) = if ui.state.active {
        (GOOD_BG, GOOD, GOOD, t(RESTORE_LABEL), t("Instant resume · nothing is lost"))
    } else {
        (
            (0x16, 0x2d, 0x3d),
            ACCENT,
            TEXT,
            t("FREEZE BACKGROUND APPS"),
            t("Benchmark silence · 0% background CPU/GPU"),
        )
    };
    let hover_main = ui.hover == Some(HitAction::TogglePotato);
    let fill_main = if hover_main {
        (
            mbg.0.saturating_add(12),
            mbg.1.saturating_add(12),
            mbg.2.saturating_add(12),
        )
    } else {
        mbg
    };
    surf.fill_rect(main_rect.0, main_rect.1, main_rect.2, main_rect.3, fill_main);
    surf.stroke_rect(main_rect.0, main_rect.1, main_rect.2, main_rect.3, b1, mbd);
    let inner_l = main_rect.0 + snap(8.0, scale);
    let inner_r = main_rect.0 + main_rect.2 - snap(8.0, scale);
    let mtw = te.measure_width(mlabel, 12.5, scale, FontRole::UiBold);
    let (masc, _, _) = te.line_metrics(12.5, scale, FontRole::UiBold);
    let stw = te.measure_width(msub, 9.5, scale, FontRole::UiRegular);
    let (sasc, sdsc, _) = te.line_metrics(9.5, scale, FontRole::UiRegular);
    let gap_px = snap(3.0, scale);
    let block_h = masc + gap_px + sasc + sdsc;
    let top = main_rect.1 + (main_rect.3 - block_h) / 2;
    label(
        surf,
        te,
        &mut clipped,
        (main_rect.0 + (main_rect.2 - mtw) / 2).max(inner_l),
        top + masc,
        inner_r,
        mlabel,
        12.5,
        scale,
        FontRole::UiBold,
        mfg,
    );
    label(
        surf,
        te,
        &mut clipped,
        (main_rect.0 + (main_rect.2 - stw) / 2).max(inner_l),
        top + masc + gap_px + sasc,
        inner_r,
        msub,
        9.5,
        scale,
        FontRole::UiRegular,
        MUTED,
    );
    ui.hits.push(HitRect {
        x: main_rect.0,
        y: main_rect.1,
        w: main_rect.2,
        h: main_rect.3,
        action: HitAction::TogglePotato,
    });
    cy += main_btn_h + 10.0;

    // 3. Telemetry strip (4 stat boxes)
    let gap = 8.0;
    let card_w = (content_w - gap * 3.0) / 4.0;
    let card_h = 54.0;
    let freeze_candidates: usize = ui
        .rows
        .iter()
        .filter(|r| r.disposition == RowDisposition::WillFreeze)
        .map(|r| r.pids.len())
        .sum();
    let cand_ram: u64 = ui
        .rows
        .iter()
        .filter(|r| r.disposition == RowDisposition::WillFreeze || r.disposition == RowDisposition::Frozen)
        .map(|r| r.rss_mb)
        .sum();

    let c1_val = fmt_gb(ui.mem.used_mb);
    let c1_sub = if ui.state.active && ui.state.before_mem.used_mb > 0 {
        tf("was {x}", &[("x", &fmt_gb(ui.state.before_mem.used_mb))])
    } else {
        tf("of {x}", &[("x", &fmt_gb(ui.mem.total_mb))])
    };

    let c2_val = fmt_gb(ui.mem.available_mb);
    let c2_sub = if ui.state.active && ui.state.cache_reclaimed_mb > 0 {
        tf("cache −{n} MB", &[("n", &ui.state.cache_reclaimed_mb.to_string())])
    } else {
        tf("cache {x}", &[("x", &fmt_gb(ui.mem.cached_mb))])
    };

    let freeze_gpu_candidates: usize = ui
        .rows
        .iter()
        .filter(|r| r.disposition == RowDisposition::WillFreeze && r.uses_gpu)
        .count();

    let c3_val = if ui.state.active {
        tf("{n} PIDs", &[("n", &ui.state.frozen.len().to_string())])
    } else {
        tf("{n} PIDs", &[("n", &freeze_candidates.to_string())])
    };
    let c3_sub = if ui.state.active {
        tf("{n} GPU apps", &[("n", &ui.state.frozen_gpu_apps.to_string())])
    } else if freeze_gpu_candidates > 0 {
        tf("{n} GPU · {x}", &[("n", &freeze_gpu_candidates.to_string()), ("x", &fmt_gb(cand_ram))])
    } else {
        tf("ready ({x})", &[("x", &fmt_gb(cand_ram))])
    };

    let c4_val = if ui.state.active && ui.state.desktop_snap.is_some() {
        t("Black")
    } else {
        t("Normal")
    };
    let c4_sub = if ui.state.active {
        if ui.state.engaged_gamemode {
            t("Game Mode on")
        } else {
            t("desktop stripped")
        }
    } else {
        t("standby")
    };

    let cards = [
        (t("USED RAM"), c1_val.as_str(), c1_sub.as_str(), TEXT),
        (t("AVAILABLE"), c2_val.as_str(), c2_sub.as_str(), GOOD),
        (
            if ui.state.active { t("FROZEN") } else { t("TO FREEZE") },
            c3_val.as_str(),
            c3_sub.as_str(),
            if ui.state.active { ACCENT } else { TEXT },
        ),
        (
            t("DESKTOP"),
            c4_val,
            c4_sub,
            if ui.state.active { GOOD } else { MUTED },
        ),
    ];
    for (i, (title, val, sub, vcol)) in cards.iter().enumerate() {
        let r = snap_rect(pad + (card_w + gap) * i as f32, cy, card_w, card_h, scale);
        surf.fill_rect(r.0, r.1, r.2, r.3, PANEL);
        surf.stroke_rect(r.0, r.1, r.2, r.3, b1, BORDER);
        let clip_x = r.0 + r.2 - snap(6.0, scale);
        let tx = r.0 + snap(8.0, scale);
        let (a9, _, _) = te.line_metrics(9.0, scale, FontRole::UiBold);
        let (a13, _, _) = te.line_metrics(13.0, scale, FontRole::UiBold);
        let (a95, _, _) = te.line_metrics(9.5, scale, FontRole::UiRegular);
        label(surf, te, &mut clipped, tx, r.1 + snap(7.0, scale) + a9, clip_x, title, 9.0, scale, FontRole::UiBold, MUTED);
        label(surf, te, &mut clipped, tx, r.1 + snap(20.0, scale) + a13, clip_x, val, 13.0, scale, FontRole::UiBold, *vcol);
        label(surf, te, &mut clipped, tx, r.1 + snap(38.0, scale) + a95, clip_x, sub, 9.5, scale, FontRole::UiRegular, MUTED);
    }
    cy += card_h + 10.0;

    // 4. Options box (5 checkboxes)
    let opt_row_h = 24.0;
    let opts: [(&str, bool, HitAction, bool); 5] = [
        (t("Freeze background apps (instant resume)"), ui.cfg.freeze_bg_apps, HitAction::OptFreeze, false),
        (t("Black wallpaper and hidden desktop icons"), ui.cfg.wallpaper_black, HitAction::OptWallpaper, false),
        (t("Turn on Game Mode (CPU core isolation)"), ui.cfg.game_mode, HitAction::OptGameMode, false),
        (t("Drop RAM caches (low-RAM PCs only, off for tests)"), ui.cfg.clean_ram, HitAction::OptCleanRam, true),
        (t("Close background windows (unsaved work may be lost)"), ui.cfg.close_bg_windows, HitAction::OptCloseWindows, true),
    ];
    let opt_box_h = 10.0 + opts.len() as f32 * opt_row_h;
    let opt_box = snap_rect(pad, cy, content_w, opt_box_h, scale);
    surf.fill_rect(opt_box.0, opt_box.1, opt_box.2, opt_box.3, PANEL);
    surf.stroke_rect(opt_box.0, opt_box.1, opt_box.2, opt_box.3, b1, BORDER);

    for (idx, (text, checked, act, is_warn)) in opts.iter().enumerate() {
        let ry_l = cy + 5.0 + idx as f32 * opt_row_h;
        let row_r = snap_rect(pad + 6.0, ry_l, content_w - 12.0, opt_row_h, scale);
        if ui.hover == Some(*act) {
            surf.fill_rect(row_r.0, row_r.1, row_r.2, row_r.3, BTN_BG);
        }
        let cb = snap_rect(pad + 10.0, ry_l + 5.0, 14.0, 14.0, scale);
        surf.fill_rect(cb.0, cb.1, cb.2, cb.3, if *checked { if *is_warn { WARN_BG } else { (0x14, 0x35, 0x48) } } else { BG });
        surf.stroke_rect(cb.0, cb.1, cb.2, cb.3, b1, if *checked { if *is_warn { WARN } else { ACCENT } } else { BORDER });
        if *checked {
            let inset = (3.0 * scale).round().max(2.0) as i32;
            surf.fill_rect(
                cb.0 + inset,
                cb.1 + inset,
                (cb.2 - inset * 2).max(2),
                (cb.3 - inset * 2).max(2),
                if *is_warn { WARN } else { ACCENT },
            );
        }
        let (asc, dsc, _) = te.line_metrics(11.0, scale, FontRole::UiRegular);
        let tcol = if *is_warn && *checked { WARN } else { TEXT };
        label(
            surf,
            te,
            &mut clipped,
            cb.0 + cb.2 + snap(8.0, scale),
            row_r.1 + (row_r.3 + asc - dsc) / 2,
            row_r.0 + row_r.2 - snap(4.0, scale),
            text,
            11.0,
            scale,
            FontRole::UiRegular,
            tcol,
        );
        ui.hits.push(HitRect {
            x: row_r.0,
            y: row_r.1,
            w: row_r.2,
            h: row_r.3,
            action: *act,
        });
    }
    cy += opt_box_h + 10.0;

    // 5. Scrollable Background Apps List (click any non-protected row to toggle Keep/Exclude!)
    let footer_h = 8.0 + FOOTER_LINE_H * FOOTER_LINES as f32 + 4.0;
    let list_h_l = (lh - cy - footer_h - 6.0).max(120.0);
    let list_box = snap_rect(pad, cy, content_w, list_h_l, scale);
    ui.list_rect = list_box;
    surf.fill_rect(list_box.0, list_box.1, list_box.2, list_box.3, PANEL);
    surf.stroke_rect(list_box.0, list_box.1, list_box.2, list_box.3, b1, BORDER);

    // Table header
    let hdr_h = snap(24.0, scale);
    surf.fill_rect(list_box.0 + b1, list_box.1 + b1, list_box.2 - b1 * 2, hdr_h, PANEL_ALT);
    surf.fill_rect(list_box.0 + b1, list_box.1 + hdr_h, list_box.2 - b1 * 2, b1, BORDER);

    let sb_w = snap(12.0, scale);
    let inner_w = list_box.2 - b1 * 2 - sb_w;
    let col_app = list_box.0 + snap(10.0, scale);
    let col_pids = list_box.0 + inner_w - snap(222.0, scale);
    let col_ram = list_box.0 + inner_w - snap(170.0, scale);
    let col_stat = list_box.0 + inner_w - snap(92.0, scale);

    let (ha, hd, _) = te.line_metrics(10.0, scale, FontRole::UiBold);
    let hy = list_box.1 + (hdr_h + ha - hd) / 2;
    let gap4 = snap(4.0, scale);
    label(surf, te, &mut clipped, col_app, hy, col_pids - gap4, t("APP (click to toggle)"), 10.0, scale, FontRole::UiBold, MUTED);
    label(surf, te, &mut clipped, col_pids, hy, col_ram - gap4, t("PIDS"), 10.0, scale, FontRole::UiBold, MUTED);
    label(surf, te, &mut clipped, col_ram, hy, col_stat - gap4, t("RAM"), 10.0, scale, FontRole::UiBold, MUTED);
    label(surf, te, &mut clipped, col_stat, hy, list_box.0 + inner_w - gap4, t("STATUS"), 10.0, scale, FontRole::UiBold, MUTED);

    // Status labels must fit their column whatever rows are shown.
    for s in [t("Frozen"), t("Freeze"), t("Kept"), t("System")] {
        if te.measure_width(s, 10.5, scale, FontRole::UiBold) > list_box.0 + inner_w - gap4 - col_stat {
            clipped.push(s.to_string());
        }
    }

    let vp_y = list_box.1 + hdr_h + b1;
    let vp_h = (list_box.3 - hdr_h - b1 * 2).max(1);
    let row_h = snap(26.0, scale).max(16);
    let content_h = ui.rows.len() as i32 * row_h;
    ui.max_scroll = (content_h - vp_h).max(0);
    ui.scroll = ui.scroll.clamp(0, ui.max_scroll);

    let track_x = list_box.0 + list_box.2 - b1 - sb_w;
    ui.vbar = VScrollbar::compute(
        track_x + snap(3.0, scale),
        vp_y + snap(2.0, scale),
        snap(6.0, scale).max(4),
        (vp_h - snap(4.0, scale)).max(1),
        vp_h,
        content_h,
        ui.scroll,
        snap(24.0, scale),
        snap(14.0, scale),
    );

    let gpu_label = t("GPU");
    let gtw = te.measure_width(gpu_label, 8.5, scale, FontRole::UiBold);
    let gw = gtw + snap(10.0, scale);
    let (ra, rd, _) = te.line_metrics(11.0, scale, FontRole::UiRegular);
    for (idx, row) in ui.rows.iter().enumerate() {
        let ry = vp_y + idx as i32 * row_h - ui.scroll;
        if ry + row_h <= vp_y || ry >= vp_y + vp_h {
            continue;
        }
        let draw_y = ry.max(vp_y);
        let draw_bot = (ry + row_h).min(vp_y + vp_h);
        let draw_h = draw_bot - draw_y;
        if draw_h < row_h / 2 {
            continue;
        }
        let act = HitAction::ToggleExclude(idx);
        let is_hov = ui.hover == Some(act) && row.disposition != RowDisposition::Protected;
        let rbg = if is_hov {
            BTN_BG
        } else if idx % 2 == 1 {
            PANEL_ALT
        } else {
            PANEL
        };
        surf.fill_rect(list_box.0 + b1, draw_y, inner_w, draw_h, rbg);

        let ty = ry + (row_h + ra - rd) / 2;
        let (st_lbl, st_col) = match row.disposition {
            RowDisposition::Frozen => (t("Frozen"), ACCENT),
            RowDisposition::WillFreeze => (t("Freeze"), GOOD),
            RowDisposition::Excluded => (t("Kept"), WARN),
            RowDisposition::Protected => (t("System"), MUTED),
        };
        let app_col = if row.disposition == RowDisposition::Protected { MUTED } else { TEXT };
        let gpu_tag_w = if row.uses_gpu { gw + snap(8.0, scale) } else { 0 };
        let app_elided = te.elide_right(
            &row.app_key,
            (col_pids - col_app - gpu_tag_w - snap(10.0, scale)).max(20),
            11.0,
            scale,
            FontRole::UiRegular,
        );
        let drawn_w = surf.draw_text(
            te,
            col_app,
            ty,
            col_pids - gpu_tag_w - gap4,
            &app_elided,
            11.0,
            scale,
            FontRole::UiRegular,
            app_col,
        );
        if row.uses_gpu {
            let gx = col_app + drawn_w + snap(6.0, scale);
            let gh = snap(15.0, scale);
            let gy = ry + (row_h - gh) / 2;
            if gx + gw < col_pids - gap4 {
                surf.fill_rect(gx, gy, gw, gh, WARN_BG);
                surf.stroke_rect(gx, gy, gw, gh, b1, WARN);
                let (ga, gd, _) = te.line_metrics(8.5, scale, FontRole::UiBold);
                surf.draw_text(
                    te,
                    gx + (gw - gtw) / 2,
                    gy + (gh + ga - gd) / 2,
                    gx + gw,
                    gpu_label,
                    8.5,
                    scale,
                    FontRole::UiBold,
                    WARN,
                );
            }
        }
        surf.draw_text(te, col_pids, ty, col_ram - gap4, &row.pids.len().to_string(), 11.0, scale, FontRole::UiRegular, MUTED);
        surf.draw_text(te, col_ram, ty, col_stat - gap4, &fmt_gb(row.rss_mb), 11.0, scale, FontRole::UiRegular, TEXT);
        surf.draw_text(te, col_stat, ty, list_box.0 + inner_w - gap4, st_lbl, 10.5, scale, FontRole::UiBold, st_col);

        if row.disposition != RowDisposition::Protected {
            ui.hits.push(HitRect {
                x: list_box.0 + b1,
                y: draw_y,
                w: inner_w,
                h: draw_h,
                action: act,
            });
        }
    }

    // Draw interactive scrollbar track + thumb
    if let Some(sb) = ui.vbar {
        surf.fill_rect(sb.track_x, sb.track_y, sb.track_w, sb.track_h, TRACK_BG);
        let tcol = if ui.bar_drag_grab.is_some() || ui.hover_bar {
            THUMB_HOVER
        } else {
            THUMB_BG
        };
        surf.fill_rect(sb.track_x, sb.thumb_y, sb.track_w, sb.thumb_h, tcol);
    }

    // 6. Bottom status bar: banner or hint, word-wrapped to at most two lines.
    let foot_y = list_box.1 + list_box.3 + snap(8.0, scale);
    let foot_msg = if ui.banner.is_empty() { footer_hint(ui.state.active) } else { ui.banner.clone() };
    let foot_l = snap(pad, scale);
    let foot_r = w_px - snap(pad, scale);
    let lines = wrap_words(te, &foot_msg, foot_r - foot_l, FOOTER_PX, scale, FontRole::UiRegular);
    if lines.len() > FOOTER_LINES {
        clipped.push(foot_msg.clone());
    }
    let (fa, _, _) = te.line_metrics(FOOTER_PX, scale, FontRole::UiRegular);
    for (i, line) in lines.iter().take(FOOTER_LINES).enumerate() {
        label(
            surf,
            te,
            &mut clipped,
            foot_l,
            foot_y + fa + snap(2.0 + FOOTER_LINE_H * i as f32, scale),
            foot_r,
            line,
            FOOTER_PX,
            scale,
            FontRole::UiRegular,
            if ui.banner_err { BAD } else { MUTED },
        );
    }
    ui.clipped = clipped;
}

#[allow(clippy::too_many_arguments)]
fn draw_button(
    surf: &mut ShmSurface,
    te: &mut TextEngine,
    ui: &mut UiState,
    clipped: &mut Vec<String>,
    rect: (i32, i32, i32, i32),
    text: &str,
    action: HitAction,
    (bg, border, fg): (Rgb, Rgb, Rgb),
    scale: f32,
    b1: i32,
) {
    let fill = if ui.hover == Some(action) { BTN_HOVER } else { bg };
    surf.fill_rect(rect.0, rect.1, rect.2, rect.3, fill);
    surf.stroke_rect(rect.0, rect.1, rect.2, rect.3, b1, border);
    let tw = te.measure_width(text, 10.5, scale, FontRole::UiBold);
    let (asc, dsc, _) = te.line_metrics(10.5, scale, FontRole::UiBold);
    let inset = snap(4.0, scale);
    label(
        surf,
        te,
        clipped,
        rect.0 + ((rect.2 - tw) / 2).max(inset),
        rect.1 + (rect.3 + asc - dsc) / 2,
        rect.0 + rect.2 - inset,
        text,
        10.5,
        scale,
        FontRole::UiBold,
        fg,
    );
    ui.hits.push(HitRect {
        x: rect.0,
        y: rect.1,
        w: rect.2,
        h: rect.3,
        action,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{DesktopSnap, FrozenPid};
    use std::sync::Mutex;

    static LOCALE_LOCK: Mutex<()> = Mutex::new(());

    fn sample_rows() -> Vec<AppRow> {
        let mk = |k: &str, d: RowDisposition, gpu: bool, mb: u64| AppRow {
            app_key: k.into(),
            pids: vec![(100, 1), (101, 1), (102, 1)],
            rss_mb: mb,
            uses_gpu: gpu,
            frozen_count: usize::from(d == RowDisposition::Frozen) * 3,
            disposition: d,
        };
        vec![
            mk("chrome", RowDisposition::Frozen, true, 3456),
            mk("telegram-desktop-with-a-long-name", RowDisposition::WillFreeze, false, 812),
            mk("discord", RowDisposition::Excluded, true, 640),
            mk("nfua-desktop", RowDisposition::Protected, false, 90),
        ]
    }

    fn states() -> Vec<PotatoState> {
        let off = PotatoState::default();
        let on = PotatoState {
            active: true,
            frozen: (0..123).map(|i| FrozenPid { pid: 1000 + i, start_ticks: 1, app: "x".into() }).collect(),
            frozen_gpu_apps: 12,
            desktop_snap: Some(DesktopSnap::default()),
            engaged_gamemode: true,
            before_mem: MemSnap { total_mb: 65536, used_mb: 23456, available_mb: 40000, cached_mb: 12000, swap_used_mb: 0 },
            cache_reclaimed_mb: 12345,
            ..Default::default()
        };
        let on_plain = PotatoState { engaged_gamemode: false, cache_reclaimed_mb: 0, ..on.clone() };
        vec![off, on, on_plain]
    }

    /// Every fixed label fits at the minimum window size in EN and УКР at 100/125/150/175/200%,
    /// for all states, with long banners wrapped into the footer.
    #[test]
    fn all_labels_fit_at_min_width_in_english_and_ukrainian() {
        let _g = LOCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut te = TextEngine::new(None).expect("text engine (fonts) available");
        te.set_mode(nfua_common_rs::text::TextMode::HardPixel);
        let mem = MemSnap { total_mb: 65536, used_mb: 23456, available_mb: 40000, cached_mb: 12000, swap_used_mb: 0 };
        let mut failures = Vec::new();
        for loc in ["en", "uk"] {
            nfua_common_rs::i18n::set_active_locale(loc).unwrap();
            for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
                let w = (MIN_W * scale).round() as u32;
                let h = (MIN_H * scale).round() as u32;
                for st in states() {
                    for banner in [
                        String::new(),
                        crate::l10n::tf(
                            "Potato Mode on: {n} processes frozen ({g} GPU apps) · {note}",
                            &[("n", "123"), ("g", "12"), ("note", crate::l10n::t("Warm page cache kept (best for benchmarks)"))],
                        ),
                        crate::l10n::tf("Normal desktop restored ({n} processes resumed)", &[("n", "123")]),
                        crate::l10n::t("Blocked inside an agent session (run it yourself)").to_string(),
                    ] {
                        let mut surf = ShmSurface::new_offscreen(w, h);
                        let mut ui = UiState::new(PotatoConfig::default(), st.clone(), mem, sample_rows());
                        ui.banner = banner;
                        render(&mut surf, &mut te, &mut ui, scale);
                        for c in &ui.clipped {
                            failures.push(format!("{loc} @{scale}: {c}"));
                        }
                    }
                }
            }
        }
        nfua_common_rs::i18n::set_active_locale("en").unwrap();
        // The check itself works: a window far below the minimum must report clipping.
        assert!(te.measure_width("ABC", 11.0, 1.0, FontRole::UiRegular) > 0);
        let mut narrow = ShmSurface::new_offscreen(300, 480);
        let mut ui = UiState::new(PotatoConfig::default(), PotatoState::default(), mem, sample_rows());
        render(&mut narrow, &mut te, &mut ui, 1.0);
        assert!(!ui.clipped.is_empty(), "width check must detect clipping");
        failures.sort();
        failures.dedup();
        assert!(failures.is_empty(), "clipped labels:\n{}", failures.join("\n"));
    }

    #[test]
    fn footer_names_the_real_restore_button() {
        let _g = LOCALE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for loc in ["en", "uk"] {
            nfua_common_rs::i18n::set_active_locale(loc).unwrap();
            let hint = footer_hint(true);
            assert!(hint.contains(t(RESTORE_LABEL)), "{loc}: {hint}");
            assert!(!hint.contains("RESTORE NORMAL DESKTOP"));
        }
        nfua_common_rs::i18n::set_active_locale("en").unwrap();
    }
}
