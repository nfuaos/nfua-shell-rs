//! Native X11 MIT-SHM 200% HiDPI "Voice Commands" 3-tab panel window mirroring `nfua-voice/panel.py`.
//!
//! Tabs:
//!   0. "What you can say" (`--tab commands`) — intro + 2-column cheat sheet from `parse::HELP`
//!   1. "Recent commands"  (`--tab history`)  — parsed `voice.log` entries with "Run again" buttons
//!   2. "Your names"       (`--tab names`)    — `aliases.conf` list + Remove + Add / "Say it" editor
//!
//! Window class `nfua-voice-panel`, title `Voice Commands`, default 640×560 logical,
//! Dark & Light theme following `~/.config/nfua/shell/theme.json`, zero-flicker MIT-SHM,
//! `WindowGeomStore` save/restore, HiDPI themed Xcursors, wheel burst coalescing, Esc to close.

use crate::history::HistoryEntry;
use crate::{history, hotkeys, parse, settings, wire};
use nfua_common_rs::config;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::paths;
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{self, PhysicalKeys, ShmSurface, XK_ESCAPE, XK_RETURN, XK_TAB};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::{self, ThemeCache, ThemeMode, ThemeTarget};
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use nfua_common_rs::xkb;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, EventMask};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

pub const CLASS: &str = "nfua-voice-panel";
pub const TITLE: &str = "Voice Commands";
/// Longest spoken name / target the panel fields accept.
const MAX_FIELD_CHARS: usize = 120;

#[derive(Debug, Clone, Copy)]
struct Palette {
    window: (u8, u8, u8),
    bar: (u8, u8, u8),
    pane: (u8, u8, u8),
    text: (u8, u8, u8),
    text_dim: (u8, u8, u8),
    line: (u8, u8, u8),
    border: (u8, u8, u8),
    accent: (u8, u8, u8),
    #[allow(dead_code)]
    accent_ink: (u8, u8, u8),
    button: (u8, u8, u8),
    button_hover: (u8, u8, u8),
    button_border: (u8, u8, u8),
    field: (u8, u8, u8),
    field_border: (u8, u8, u8),
    scroll_track: (u8, u8, u8),
    scroll_handle: (u8, u8, u8),
    ok: (u8, u8, u8),
    no: (u8, u8, u8),
}

impl Palette {
    fn from_theme(light: bool, accent_hex: &str) -> Self {
        let bg = if light {
            (0xff, 0xff, 0xff)
        } else {
            (0x20, 0x20, 0x20)
        };
        let raw_accent = theme::hex_to_rgb(accent_hex).unwrap_or((0x00, 0x78, 0xd7));
        let accent = theme::ensure_visible_on_bg(raw_accent, bg, 3.5);
        let accent_ink = theme::contrast_ink(accent);
        if light {
            Self {
                window: (0xf0, 0xf0, 0xf0),
                bar: (0xff, 0xff, 0xff),
                pane: (0xff, 0xff, 0xff),
                text: (0x00, 0x00, 0x00),
                text_dim: (0x57, 0x57, 0x57),
                line: (0xd7, 0xd7, 0xd7),
                border: (0xad, 0xad, 0xad),
                accent,
                accent_ink,
                button: (0xe1, 0xe1, 0xe1),
                button_hover: (0xe5, 0xf1, 0xfb),
                button_border: (0xad, 0xad, 0xad),
                field: (0xff, 0xff, 0xff),
                field_border: (0x7a, 0x7a, 0x7a),
                scroll_track: (0xf0, 0xf0, 0xf0),
                scroll_handle: (0xcd, 0xcd, 0xcd),
                ok: (0x10, 0x7c, 0x10),
                no: (0xb8, 0x6e, 0x00),
            }
        } else {
            Self {
                window: (0x20, 0x20, 0x20),
                bar: (0x2b, 0x2b, 0x2b),
                pane: (0x19, 0x19, 0x19),
                text: (0xff, 0xff, 0xff),
                text_dim: (0xa6, 0xa6, 0xa6),
                line: (0x3c, 0x3c, 0x3c),
                border: (0x53, 0x53, 0x53),
                accent,
                accent_ink,
                button: (0x33, 0x33, 0x33),
                button_hover: (0x3d, 0x3d, 0x3d),
                button_border: (0x9b, 0x9b, 0x9b),
                field: (0x19, 0x19, 0x19),
                field_border: (0x9b, 0x9b, 0x9b),
                scroll_track: (0x17, 0x17, 0x17),
                scroll_handle: (0x4d, 0x4d, 0x4d),
                ok: (0x6c, 0xcb, 0x5f),
                no: (0xff, 0xb9, 0x00),
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HitTarget {
    Tab(usize),
    RunAgain(usize),
    RemoveAlias(usize),
    NameField,
    TargetField,
    SayItBtn,
    AddAliasBtn,
    Scrollbar,
}

#[derive(Debug, Clone)]
struct HitBox {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    target: HitTarget,
}

impl HitBox {
    fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PanelStatus {
    None,
    Saved,
    SayItHint,
    ActionError(String),
}

impl PanelStatus {
    fn display_text(&self) -> String {
        match self {
            Self::None => String::new(),
            Self::Saved => crate::i18n::tr("Saved").to_string(),
            Self::SayItHint => crate::i18n::tr(
                "Use `nfua-voice --listen-once --for name` to dictate a spoken name",
            )
            .to_string(),
            Self::ActionError(err) => crate::i18n::translate_action_error(err),
        }
    }
}

struct PanelState {
    tab: usize,
    scroll_y: [i32; 3],
    max_scroll: [i32; 3],
    scrollbar: Option<VScrollbar>,
    dragging_scrollbar: Option<i32>,
    entries: Vec<HistoryEntry>,
    aliases: Vec<(String, String)>,
    name_input: String,
    target_input: String,
    focused_field: Option<usize>, // 0 = name, 1 = target
    status: PanelStatus,
    hovered: Option<HitTarget>,
    hits: Vec<HitBox>,
    intro_keys_line: String,
}

impl PanelState {
    fn build_intro_keys_line() -> String {
        let keys_raw = settings::value("keys")
            .as_str()
            .unwrap_or("<Super>c,Menu")
            .to_string();
        let press = match hotkeys::parse(&keys_raw) {
            Ok(parsed) => {
                let labs = hotkeys::labels(&parsed, 2);
                if labs.is_empty() {
                    crate::i18n::tr("the Voice Commands key").to_string()
                } else {
                    crate::i18n::or_join(&labs)
                }
            }
            Err(_) => crate::i18n::tr("the Voice Commands key").to_string(),
        };
        crate::i18n::intro_keys_line(&press)
    }

    fn new(tab_name: &str) -> Self {
        let tab = match tab_name {
            "history" => 1,
            "names" => 2,
            _ => 0,
        };
        Self {
            tab,
            scroll_y: [0; 3],
            max_scroll: [0; 3],
            scrollbar: None,
            dragging_scrollbar: None,
            entries: history::read(30),
            aliases: settings::aliases(),
            name_input: String::new(),
            target_input: String::new(),
            focused_field: None,
            status: PanelStatus::None,
            hovered: None,
            hits: Vec::new(),
            intro_keys_line: Self::build_intro_keys_line(),
        }
    }

    fn refresh_locale(&mut self) {
        self.intro_keys_line = Self::build_intro_keys_line();
    }

    fn reload_aliases(&mut self) {
        self.aliases = settings::aliases();
    }

    fn hit_at(&self, x: i32, y: i32) -> Option<HitTarget> {
        self.hits
            .iter()
            .rev()
            .find(|hb| hb.contains(x, y))
            .map(|hb| hb.target)
    }
}

fn spx(logical: f32, scale: f32) -> i32 {
    (logical * scale).round() as i32
}

fn wrap_lines(
    text_eng: &mut TextEngine,
    text: &str,
    max_w: i32,
    pt: f32,
    scale: f32,
    role: FontRole,
) -> Vec<String> {
    let text = text.trim();
    if text.is_empty() {
        return Vec::new();
    }
    if max_w <= spx(24.0, scale)
        || text_eng.layout_line(text, pt, scale, role).width_phys <= max_w
    {
        return vec![text.to_string()];
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        if cur.is_empty() {
            cur.push_str(word);
            continue;
        }
        let cand = format!("{cur} {word}");
        if text_eng.layout_line(&cand, pt, scale, role).width_phys <= max_w {
            cur = cand;
        } else {
            out.push(cur);
            cur = word.to_string();
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn draw_button(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    pal: Palette,
    rect: (i32, i32, i32, i32),
    label: &str,
    hovered: bool,
    scale: f32,
) {
    let (x, y, w, h) = rect;
    let bg = if hovered { pal.button_hover } else { pal.button };
    let border = if hovered { pal.accent } else { pal.button_border };
    let t = spx(1.0, scale).max(1);
    surf.fill_rect(x, y, w, h, bg);
    surf.stroke_rect(x, y, w, h, t, border);
    let lay = text_eng.layout_line(label, 12.5, scale, FontRole::UiRegular);
    let tx = x + (w - lay.width_phys) / 2;
    let ty = y + (h + lay.ascent_phys - lay.descent_phys) / 2;
    surf.draw_text(
        text_eng,
        tx,
        ty,
        x + w - spx(4.0, scale),
        label,
        12.5,
        scale,
        FontRole::UiRegular,
        pal.text,
    );
}

fn paint_panel(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    state: &mut PanelState,
    pal: Palette,
    scale: f32,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    let b1 = spx(1.0, scale).max(1);
    state.hits.clear();

    surf.clear(pal.window);

    // Top tab strip (exact 3 tabs matching panel.py)
    let tab_bar_h = spx(34.0, scale);
    surf.fill_rect(0, 0, w, tab_bar_h, pal.bar);
    surf.fill_rect(0, tab_bar_h - b1, w, b1, pal.line);

    let raw_tab_titles = ["What you can say", "Recent commands", "Your names"];
    let tab_titles: Vec<&str> = raw_tab_titles.iter().map(|&t| crate::i18n::tr(t)).collect();
    let bold_widths: Vec<i32> = tab_titles
        .iter()
        .map(|&t| text_eng.layout_line(t, 13.0, scale, FontRole::UiBold).width_phys)
        .collect();
    let tab_gap = spx(4.0, scale);
    let mut tx = spx(10.0, scale);
    let avail_tabs_w = (w - tx - spx(10.0, scale)).max(spx(120.0, scale));
    let raw_sum: i32 = bold_widths.iter().sum();
    let gaps_sum = tab_gap * (tab_titles.len().saturating_sub(1) as i32);
    let tab_pad = ((avail_tabs_w - raw_sum - gaps_sum) / tab_titles.len() as i32)
        .clamp(spx(10.0, scale), spx(28.0, scale));
    let total_needed = raw_sum + tab_pad * tab_titles.len() as i32 + gaps_sum;
    let th = tab_bar_h - spx(4.0, scale);
    let ty = spx(4.0, scale);
    for (idx, &raw_title) in tab_titles.iter().enumerate() {
        let active = state.tab == idx;
        let role = if active { FontRole::UiBold } else { FontRole::UiRegular };
        let bold_w = bold_widths[idx];
        let tw = if total_needed <= avail_tabs_w {
            bold_w + tab_pad
        } else {
            let max_row = (avail_tabs_w - gaps_sum).max(spx(60.0, scale));
            ((bold_w + tab_pad) as i64 * max_row as i64 / total_needed.max(1) as i64) as i32
        }
        .max(spx(40.0, scale));
        let disp_title = text_eng.elide_right(
            raw_title,
            (tw - spx(8.0, scale)).max(spx(20.0, scale)),
            13.0,
            scale,
            role,
        );
        let lay = text_eng.layout_line(&disp_title, 13.0, scale, role);
        let hov = state.hovered == Some(HitTarget::Tab(idx));
        if active {
            surf.fill_rect(tx, ty, tw, th + b1, pal.window);
            surf.stroke_rect(tx, ty, tw, th, b1, pal.line);
            surf.fill_rect(tx + b1, ty + th - b1, tw - 2 * b1, b1 * 2, pal.window);
            surf.fill_rect(tx, ty, tw, spx(2.0, scale).max(2), pal.accent);
        } else if hov {
            surf.fill_rect(tx, ty, tw, th, pal.button_hover);
        }
        let baseline = ty + (th + lay.ascent_phys - lay.descent_phys) / 2;
        let text_x = tx + (tw - lay.width_phys).max(0) / 2;
        surf.draw_text(
            text_eng,
            text_x,
            baseline,
            tx + tw - spx(4.0, scale),
            &disp_title,
            13.0,
            scale,
            role,
            if active { pal.text } else { pal.text_dim },
        );
        state.hits.push(HitBox {
            x: tx,
            y: ty,
            w: tw,
            h: th,
            target: HitTarget::Tab(idx),
        });
        tx += tw + tab_gap;
    }

    // Content viewport
    let body_top = tab_bar_h;
    let body_h = (h - body_top).max(1);
    let sb_w = spx(14.0, scale);
    let content_w = (w - sb_w).max(100);
    let pad_x = spx(16.0, scale);
    let pad_y = spx(12.0, scale);

    let scroll = state.scroll_y[state.tab];
    let mut y = body_top + pad_y - scroll;
    let content_start_y = y;

    match state.tab {
        0 => {
            // Tab 0: What you can say
            let intro_lines = wrap_lines(
                text_eng,
                &state.intro_keys_line,
                (content_w - pad_x * 2).max(80),
                12.5,
                scale,
                FontRole::UiRegular,
            );
            let intro_line_h = spx(18.0, scale);
            for line in &intro_lines {
                if y + intro_line_h > body_top && y < h {
                    let lay = text_eng.layout_line(line, 12.5, scale, FontRole::UiRegular);
                    surf.draw_text(
                        text_eng,
                        pad_x,
                        y + lay.ascent_phys,
                        content_w - pad_x,
                        line,
                        12.5,
                        scale,
                        FontRole::UiRegular,
                        pal.text_dim,
                    );
                }
                y += intro_line_h;
            }
            y += spx(6.0, scale);

            let col_gap = spx(24.0, scale);
            let col_w = ((content_w - pad_x * 2 - col_gap) / 2).max(80);
            let col_x = [pad_x, pad_x + col_w + col_gap];
            let row_h = spx(20.0, scale);

            for &(group, examples) in parse::HELP {
                let group_lbl = crate::i18n::help_group(group);
                y += spx(8.0, scale);
                if y + row_h > body_top && y < h {
                    let lay = text_eng.layout_line(group_lbl, 13.0, scale, FontRole::UiBold);
                    surf.draw_text(
                        text_eng,
                        pad_x,
                        y + lay.ascent_phys,
                        content_w - pad_x,
                        group_lbl,
                        13.0,
                        scale,
                        FontRole::UiBold,
                        pal.text,
                    );
                }
                y += spx(22.0, scale);

                let rows = examples.len().div_ceil(2);
                for r in 0..rows {
                    if y + row_h > body_top && y < h {
                        for (c, &cx) in col_x.iter().enumerate() {
                            let idx = r * 2 + c;
                            if let Some(&ex) = examples.get(idx) {
                                let quoted = format!("“{ex}”");
                                let elided = text_eng.elide_right(
                                    &quoted,
                                    col_w,
                                    12.5,
                                    scale,
                                    FontRole::UiRegular,
                                );
                                let lay =
                                    text_eng.layout_line(&elided, 12.5, scale, FontRole::UiRegular);
                                surf.draw_text(
                                    text_eng,
                                    cx,
                                    y + lay.ascent_phys,
                                    cx + col_w,
                                    &elided,
                                    12.5,
                                    scale,
                                    FontRole::UiRegular,
                                    pal.text,
                                );
                            }
                        }
                    }
                    y += row_h;
                }
            }
        }
        1 => {
            // Tab 1: Recent commands
            let row_h = spx(30.0, scale);
            if state.entries.is_empty() {
                let empty_lbl = crate::i18n::tr("No commands yet.");
                let lay = text_eng.layout_line(empty_lbl, 13.0, scale, FontRole::UiRegular);
                surf.draw_text(
                    text_eng,
                    pad_x,
                    y + lay.ascent_phys,
                    content_w - pad_x,
                    empty_lbl,
                    13.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                y += row_h;
            } else {
                let run_lbl = crate::i18n::tr("Run again");
                let btn_w = (text_eng
                    .layout_line(run_lbl, 12.5, scale, FontRole::UiRegular)
                    .width_phys
                    + spx(20.0, scale))
                .max(spx(82.0, scale))
                .min((content_w / 3).max(spx(82.0, scale)));
                let btn_h = spx(24.0, scale);
                let time_w = spx(86.0, scale);
                let mark_w = spx(22.0, scale);
                for (i, e) in state.entries.iter().enumerate() {
                    if y + row_h > body_top && y < h {
                        let when = if e.time.len() >= 16 {
                            &e.time[5..16]
                        } else {
                            &e.time
                        };
                        let lay_w = text_eng.layout_line(when, 12.0, scale, FontRole::UiRegular);
                        let mid_base = y + (row_h + lay_w.ascent_phys - lay_w.descent_phys) / 2;
                        surf.draw_text(
                            text_eng,
                            pad_x,
                            mid_base,
                            pad_x + time_w,
                            when,
                            12.0,
                            scale,
                            FontRole::UiRegular,
                            pal.text_dim,
                        );
                        let mark = if e.ok { "✓" } else { "✗" };
                        let mark_col = if e.ok { pal.ok } else { pal.no };
                        surf.draw_text(
                            text_eng,
                            pad_x + time_w,
                            mid_base,
                            pad_x + time_w + mark_w,
                            mark,
                            13.0,
                            scale,
                            FontRole::UiBold,
                            mark_col,
                        );
                        let what_x = pad_x + time_w + mark_w;
                        let what_max_w = (content_w - pad_x - btn_w - spx(10.0, scale) - what_x).max(60);
                        let say_disp = crate::i18n::translate_osd_label(&e.say);
                        let what_txt = format!("“{}”  →  {}", e.heard.trim_end_matches('.'), say_disp);
                        let elided = text_eng.elide_right(
                            &what_txt,
                            what_max_w,
                            12.5,
                            scale,
                            FontRole::UiRegular,
                        );
                        surf.draw_text(
                            text_eng,
                            what_x,
                            mid_base,
                            what_x + what_max_w,
                            &elided,
                            12.5,
                            scale,
                            FontRole::UiRegular,
                            pal.text,
                        );
                        if e.ok && y >= body_top {
                            let bx = content_w - pad_x - btn_w;
                            let by = y + (row_h - btn_h) / 2;
                            draw_button(
                                surf,
                                text_eng,
                                pal,
                                (bx, by, btn_w, btn_h),
                                run_lbl,
                                state.hovered == Some(HitTarget::RunAgain(i)),
                                scale,
                            );
                            state.hits.push(HitBox {
                                x: bx,
                                y: by,
                                w: btn_w,
                                h: btn_h,
                                target: HitTarget::RunAgain(i),
                            });
                        }
                        surf.fill_rect(pad_x, y + row_h - b1, content_w - pad_x * 2, b1, pal.line);
                    }
                    y += row_h + spx(2.0, scale);
                }
            }
        }
        _ => {
            // Tab 2: Your names
            let intro = crate::i18n::tr(
                "Say a name of your own for an app, a site (url:https://...) or a folder (folder:~/Path).",
            );
            let intro_lines = wrap_lines(
                text_eng,
                intro,
                (content_w - pad_x * 2).max(80),
                12.5,
                scale,
                FontRole::UiRegular,
            );
            let intro_line_h = spx(18.0, scale);
            for line in &intro_lines {
                if y + intro_line_h > body_top && y < h {
                    let lay_i = text_eng.layout_line(line, 12.5, scale, FontRole::UiRegular);
                    surf.draw_text(
                        text_eng,
                        pad_x,
                        y + lay_i.ascent_phys,
                        content_w - pad_x,
                        line,
                        12.5,
                        scale,
                        FontRole::UiRegular,
                        pal.text_dim,
                    );
                }
                y += intro_line_h;
            }
            y += spx(8.0, scale);

            let row_h = spx(30.0, scale);
            let rm_lbl = crate::i18n::tr("Remove");
            let rm_w = (text_eng
                .layout_line(rm_lbl, 12.5, scale, FontRole::UiRegular)
                .width_phys
                + spx(20.0, scale))
            .max(spx(74.0, scale));
            let btn_h = spx(24.0, scale);
            for (i, (name, target)) in state.aliases.iter().enumerate() {
                if y + row_h > body_top && y < h {
                    let row_txt = format!("“{name}”  →  {target}");
                    let max_w = (content_w - pad_x * 2 - rm_w - spx(8.0, scale)).max(60);
                    let elided = text_eng.elide_right(&row_txt, max_w, 12.5, scale, FontRole::UiRegular);
                    let lay = text_eng.layout_line(&elided, 12.5, scale, FontRole::UiRegular);
                    let mid = y + (row_h + lay.ascent_phys - lay.descent_phys) / 2;
                    surf.draw_text(
                        text_eng,
                        pad_x,
                        mid,
                        pad_x + max_w,
                        &elided,
                        12.5,
                        scale,
                        FontRole::UiRegular,
                        pal.text,
                    );
                    if y >= body_top {
                        let bx = content_w - pad_x - rm_w;
                        let by = y + (row_h - btn_h) / 2;
                        draw_button(
                            surf,
                            text_eng,
                            pal,
                            (bx, by, rm_w, btn_h),
                            rm_lbl,
                            state.hovered == Some(HitTarget::RemoveAlias(i)),
                            scale,
                        );
                        state.hits.push(HitBox {
                            x: bx,
                            y: by,
                            w: rm_w,
                            h: btn_h,
                            target: HitTarget::RemoveAlias(i),
                        });
                    }
                    surf.fill_rect(pad_x, y + row_h - b1, content_w - pad_x * 2, b1, pal.line);
                }
                y += row_h + spx(2.0, scale);
            }

            // Add row: [spoken name] [Say it] [target] [Add]
            y += spx(10.0, scale);
            let field_h = spx(28.0, scale);
            let gap = spx(8.0, scale);
            let say_lbl = crate::i18n::tr("Say it");
            let add_lbl = crate::i18n::tr("Add");
            let say_w = (text_eng
                .layout_line(say_lbl, 12.5, scale, FontRole::UiRegular)
                .width_phys
                + spx(20.0, scale))
            .max(spx(64.0, scale));
            let add_w = (text_eng
                .layout_line(add_lbl, 12.5, scale, FontRole::UiRegular)
                .width_phys
                + spx(20.0, scale))
            .max(spx(58.0, scale));
            let avail = (content_w - pad_x * 2 - say_w - add_w - gap * 3).max(spx(120.0, scale));
            let name_w = avail * 42 / 100;
            let target_w = avail - name_w;

            let nx = pad_x;
            let sx = nx + name_w + gap;
            let tx_f = sx + say_w + gap;
            let ax = tx_f + target_w + gap;

            if y + field_h > body_top && y < h {
                // Name input field
                let nb = if state.focused_field == Some(0) { pal.accent } else { pal.field_border };
                surf.fill_rect(nx, y, name_w, field_h, pal.field);
                surf.stroke_rect(nx, y, name_w, field_h, b1, nb);
                let n_raw = if state.name_input.is_empty() {
                    crate::i18n::tr("spoken name")
                } else {
                    &state.name_input
                };
                let n_txt = text_eng.elide_right(
                    n_raw,
                    (name_w - spx(14.0, scale)).max(spx(20.0, scale)),
                    12.5,
                    scale,
                    FontRole::UiRegular,
                );
                let n_col = if state.name_input.is_empty() { pal.text_dim } else { pal.text };
                let lay_n = text_eng.layout_line(&n_txt, 12.5, scale, FontRole::UiRegular);
                let f_base = y + (field_h + lay_n.ascent_phys - lay_n.descent_phys) / 2;
                surf.draw_text(
                    text_eng,
                    nx + spx(8.0, scale),
                    f_base,
                    nx + name_w - spx(6.0, scale),
                    &n_txt,
                    12.5,
                    scale,
                    FontRole::UiRegular,
                    n_col,
                );

                // Say it button
                draw_button(
                    surf,
                    text_eng,
                    pal,
                    (sx, y, say_w, field_h),
                    say_lbl,
                    state.hovered == Some(HitTarget::SayItBtn),
                    scale,
                );

                // Target input field
                let tb = if state.focused_field == Some(1) { pal.accent } else { pal.field_border };
                surf.fill_rect(tx_f, y, target_w, field_h, pal.field);
                surf.stroke_rect(tx_f, y, target_w, field_h, b1, tb);
                let t_raw = if state.target_input.is_empty() {
                    crate::i18n::tr("desktop-id | url:... | folder:...")
                } else {
                    &state.target_input
                };
                let t_txt = text_eng.elide_right(
                    t_raw,
                    (target_w - spx(14.0, scale)).max(spx(20.0, scale)),
                    12.5,
                    scale,
                    FontRole::UiRegular,
                );
                let t_col = if state.target_input.is_empty() { pal.text_dim } else { pal.text };
                surf.draw_text(
                    text_eng,
                    tx_f + spx(8.0, scale),
                    f_base,
                    tx_f + target_w - spx(6.0, scale),
                    &t_txt,
                    12.5,
                    scale,
                    FontRole::UiRegular,
                    t_col,
                );

                // Add button
                draw_button(
                    surf,
                    text_eng,
                    pal,
                    (ax, y, add_w, field_h),
                    add_lbl,
                    state.hovered == Some(HitTarget::AddAliasBtn),
                    scale,
                );

                if y >= body_top {
                    state.hits.push(HitBox {
                        x: nx,
                        y,
                        w: name_w,
                        h: field_h,
                        target: HitTarget::NameField,
                    });
                    state.hits.push(HitBox {
                        x: sx,
                        y,
                        w: say_w,
                        h: field_h,
                        target: HitTarget::SayItBtn,
                    });
                    state.hits.push(HitBox {
                        x: tx_f,
                        y,
                        w: target_w,
                        h: field_h,
                        target: HitTarget::TargetField,
                    });
                    state.hits.push(HitBox {
                        x: ax,
                        y,
                        w: add_w,
                        h: field_h,
                        target: HitTarget::AddAliasBtn,
                    });
                }
            }

            y += field_h + spx(10.0, scale);
            let status_txt = state.status.display_text();
            if !status_txt.is_empty() {
                let s_lines = wrap_lines(
                    text_eng,
                    &status_txt,
                    (content_w - pad_x * 2).max(80),
                    12.0,
                    scale,
                    FontRole::UiRegular,
                );
                let s_line_h = spx(18.0, scale);
                for line in &s_lines {
                    if y + s_line_h > body_top && y < h {
                        let lay_s = text_eng.layout_line(line, 12.0, scale, FontRole::UiRegular);
                        surf.draw_text(
                            text_eng,
                            pad_x,
                            y + lay_s.ascent_phys,
                            content_w - pad_x,
                            line,
                            12.0,
                            scale,
                            FontRole::UiRegular,
                            pal.text_dim,
                        );
                    }
                    y += s_line_h;
                }
            } else {
                y += spx(24.0, scale);
            }
        }
    }

    let total_content_h = (y - content_start_y + pad_y * 2).max(body_h);
    state.max_scroll[state.tab] = (total_content_h - body_h).max(0);
    if state.scroll_y[state.tab] > state.max_scroll[state.tab] {
        state.scroll_y[state.tab] = state.max_scroll[state.tab];
    }

    // Repaint top tab bar mask cleanly so scrolled content never bleeds over tabs
    // (already bounded by `y + row_h > body_top`, plus 1px crisp separator)
    surf.fill_rect(0, tab_bar_h - b1, w, b1, pal.line);

    // Scrollbar on right edge (draggable thumb + track click-jump + generous hit strip)
    let sb_x = w - sb_w;
    surf.fill_rect(sb_x, body_top, sb_w, body_h, pal.scroll_track);
    state.scrollbar = if state.max_scroll[state.tab] > 0 {
        VScrollbar::compute(
            sb_x,
            body_top,
            sb_w,
            body_h,
            body_h,
            total_content_h,
            state.scroll_y[state.tab],
            spx(24.0, scale),
            spx(14.0, scale).max(14),
        )
    } else {
        None
    };
    if let Some(sb) = state.scrollbar {
        let active =
            state.dragging_scrollbar.is_some() || state.hovered == Some(HitTarget::Scrollbar);
        let col = if active { pal.button_hover } else { pal.scroll_handle };
        let m = spx(2.0, scale).max(1);
        surf.fill_rect(sb.track_x + m, sb.thumb_y, sb.track_w - 2 * m, sb.thumb_h, col);
        state.hits.push(HitBox {
            x: sb.hit_x,
            y: sb.track_y,
            w: sb.hit_w,
            h: sb.track_h,
            target: HitTarget::Scrollbar,
        });
    }

    // Subtle pane border
    let _ = pal.pane;
    let _ = pal.border;
}

fn submit_alias(state: &mut PanelState) -> bool {
    let n = state.name_input.trim().to_string();
    let t = state.target_input.trim().to_string();
    if n.is_empty() || t.is_empty() {
        return false;
    }
    match settings::do_action("add_alias", &format!("{n}={t}")) {
        Ok(_) => {
            state.status = PanelStatus::Saved;
            state.name_input.clear();
            state.target_input.clear();
            state.reload_aliases();
        }
        Err(e) => state.status = PanelStatus::ActionError(e),
    }
    true
}

fn wait_readable(xfd: i32, extra: Option<i32>, timeout_ms: i32) -> bool {
    let mut pfds = [
        libc::pollfd {
            fd: xfd,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: extra.unwrap_or(-1),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    // SAFETY: `pfds` is a valid array of 2 pollfd structs; a negative fd is ignored by poll(2).
    let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
    rc > 0 && pfds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
}

fn spawn_say_again(text: &str) {
    let mut cmd = paths::self_command(wire::APP);
    cmd.args(["--say", text])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let _ = paths::spawn_reaped(&mut cmd);
}

const FALLBACK_WATCH_POLL_MS: u64 = 500;

/// Run the interactive X11 "Voice Commands" panel window.
pub fn run_panel(tab: &str) -> i32 {
    crate::i18n::reload();
    shm_surface::configure_glibc_allocator();
    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        eprintln!("nfua-voice --panel: cannot connect to X11 display");
        return 1;
    };
    let scale = shm_surface::detect_scale_strict(Some(&conn), screen_num);
    let mut theme_cache = ThemeCache::new();
    let mut snap = theme_cache.snapshot().clone();
    let mut light = snap.mode(ThemeTarget::Apps) == ThemeMode::Light;
    let mut pal = Palette::from_theme(light, &snap.accent);

    let mut text_eng = match TextEngine::new(wire::env_var("FONT").as_deref()) {
        Some(e) => e,
        None => {
            eprintln!("nfua-voice --panel: text engine unavailable");
            return 1;
        }
    };
    text_eng.set_mode(TextMode::from(snap.font_smoothing));

    let def_w = (640.0 * scale).round() as u32;
    let def_h = (560.0 * scale).round() as u32;
    let min_w = (420.0 * scale).round() as u32;
    let min_h = (360.0 * scale).round() as u32;

    let store = WindowGeomStore::for_app(wire::APP).ok();
    let saved = store
        .as_ref()
        .and_then(|s| s.load("panel", scale))
        .unwrap_or_else(|| SavedGeom::new(180, 120, def_w, def_h, false, scale));
    let (wx, wy, ww, wh) = window_geom::clamp_to_workarea(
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
        eprintln!("nfua-voice --panel: cannot create window");
        return 1;
    };
    window_geom::set_window_title(&conn, win.window, crate::i18n::tr(TITLE));
    window_geom::set_wm_class(&conn, win.window, CLASS, CLASS);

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
    let mut state = PanelState::new(tab);
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let mut pkeys = PhysicalKeys::from_connection(&conn);
    // Layout-aware text input (Ukrainian names, AltGr), re-read when the keymap changes.
    let xkb_event = xkb::enable_xkb_text_input(&conn);
    let mut tkeys = xkb::CoreKeymap::from_connection(&conn);

    // Paint initial frame BEFORE mapping (zero flash!)
    paint_panel(&mut surf, &mut text_eng, &mut state, pal, scale);
    let _ = conn.map_window(win.window);
    let _ = surf.present(&conn, win.window, win.gc, win.depth);

    let mut cur_w = ww;
    let mut cur_h = wh;
    let mut last_watch_poll = Instant::now();
    let mut locale_sig = config::signature(&nfua_common_rs::i18n::locale_file());
    let mut watcher = FileWatcher::new(&[
        theme::theme_file(),
        theme::fonts_file(),
        nfua_common_rs::i18n::locale_file(),
    ])
    .ok();
    let xfd = conn.stream().as_raw_fd();

    'evloop: loop {
        let watch_due = match watcher.as_mut() {
            Some(w) => !w.drain_changes().is_empty(),
            None => last_watch_poll.elapsed() >= Duration::from_millis(FALLBACK_WATCH_POLL_MS),
        };
        if watch_due {
            last_watch_poll = Instant::now();
            let theme_changed = theme_cache.refresh();
            let next_locale_sig = config::signature(&nfua_common_rs::i18n::locale_file());
            let locale_changed = next_locale_sig != locale_sig;
            locale_sig = next_locale_sig;
            if locale_changed {
                crate::i18n::reload();
                window_geom::set_window_title(&conn, win.window, crate::i18n::tr(TITLE));
                state.refresh_locale();
            }
            if theme_changed || locale_changed {
                snap = theme_cache.snapshot().clone();
                let new_light = snap.mode(ThemeTarget::Apps) == ThemeMode::Light;
                if new_light != light || theme_changed {
                    light = new_light;
                    pal = Palette::from_theme(light, &snap.accent);
                }
                text_eng.reload_smoothing();
                paint_panel(&mut surf, &mut text_eng, &mut state, pal, scale);
                let _ = surf.present(&conn, win.window, win.gc, win.depth);
            }
        }

        let ev = match conn.poll_for_event() {
            Ok(Some(e)) => e,
            Ok(None) => {
                let _ = conn.flush();
                let watch_fd = watcher.as_ref().map(FileWatcher::as_raw_fd);
                let timeout_ms = if watch_fd.is_some() {
                    -1
                } else {
                    FALLBACK_WATCH_POLL_MS
                        .saturating_sub(last_watch_poll.elapsed().as_millis() as u64)
                        as i32
                };
                if wait_readable(xfd, watch_fd, timeout_ms) {
                    break 'evloop;
                }
                continue;
            }
            Err(_) => break 'evloop,
        };

        let mut dirty = false;
        match ev {
            Event::Expose(_) => {
                let _ = surf.present(&conn, win.window, win.gc, win.depth);
            }
            Event::ConfigureNotify(cfg) => {
                let nw = (cfg.width as u32).max(1);
                let nh = (cfg.height as u32).max(1);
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
                let mx = m.event_x as i32;
                let my = m.event_y as i32;
                if let Some(grab) = state.dragging_scrollbar {
                    cursors.set(&conn, win.window, CursorKind::Pointer);
                    if let Some(sb) = state.scrollbar {
                        let ms = state.max_scroll[state.tab];
                        let ns = sb.drag_scroll(my, grab).clamp(0, ms);
                        if ns != state.scroll_y[state.tab] {
                            state.scroll_y[state.tab] = ns;
                            dirty = true;
                        }
                    }
                } else {
                    let next_hov = state.hit_at(mx, my);
                    let want_cur = match next_hov {
                        Some(HitTarget::NameField | HitTarget::TargetField) => CursorKind::Text,
                        Some(_) => CursorKind::Pointer,
                        None => CursorKind::Arrow,
                    };
                    cursors.set(&conn, win.window, want_cur);
                    if next_hov != state.hovered {
                        state.hovered = next_hov;
                        dirty = true;
                    }
                }
            }
            Event::LeaveNotify(_) => {
                cursors.set(&conn, win.window, CursorKind::Arrow);
                if state.hovered.is_some() {
                    state.hovered = None;
                    dirty = true;
                }
            }
            Event::ButtonRelease(br) if br.detail == 1 => {
                if state.dragging_scrollbar.take().is_some() {
                    dirty = true;
                }
            }
            Event::ButtonPress(bp) => {
                if bp.detail == 4 || bp.detail == 5 {
                    let step = spx(48.0, scale);
                    let sy = &mut state.scroll_y[state.tab];
                    let ms = state.max_scroll[state.tab];
                    if bp.detail == 4 {
                        *sy = (*sy - step).max(0);
                    } else {
                        *sy = (*sy + step).min(ms);
                    }
                    dirty = true;
                } else if bp.detail == 1 {
                    let bx = bp.event_x as i32;
                    let by = bp.event_y as i32;
                    let mut handled_sb = false;
                    if let Some(sb) = state.scrollbar {
                        if let Some((grab, jumped)) = sb.on_press(bx, by) {
                            if let Some(ns) = jumped {
                                let ms = state.max_scroll[state.tab];
                                state.scroll_y[state.tab] = ns.clamp(0, ms);
                            }
                            state.dragging_scrollbar = Some(grab);
                            dirty = true;
                            handled_sb = true;
                        }
                    }
                    let hit = if handled_sb { None } else { state.hit_at(bx, by) };
                    match hit {
                        Some(HitTarget::Scrollbar) => {}
                        Some(HitTarget::Tab(idx)) => {
                            if state.tab != idx {
                                state.tab = idx;
                                state.focused_field = None;
                                state.dragging_scrollbar = None;
                                dirty = true;
                            }
                        }
                        Some(HitTarget::RunAgain(idx)) => {
                            if let Some(e) = state.entries.get(idx) {
                                spawn_say_again(&e.heard);
                            }
                        }
                        Some(HitTarget::RemoveAlias(idx)) => {
                            if let Some((name, _)) = state.aliases.get(idx).cloned() {
                                match settings::do_action("remove_alias", &name) {
                                    Ok(_) => {
                                        state.status = PanelStatus::Saved;
                                        state.reload_aliases();
                                    }
                                    Err(e) => state.status = PanelStatus::ActionError(e),
                                }
                                dirty = true;
                            }
                        }
                        Some(HitTarget::NameField) => {
                            state.focused_field = Some(0);
                            dirty = true;
                        }
                        Some(HitTarget::TargetField) => {
                            state.focused_field = Some(1);
                            dirty = true;
                        }
                        Some(HitTarget::SayItBtn) => {
                            state.status = PanelStatus::SayItHint;
                            dirty = true;
                        }
                        Some(HitTarget::AddAliasBtn) => {
                            if submit_alias(&mut state) {
                                dirty = true;
                            }
                        }
                        None => {
                            if state.focused_field.is_some() {
                                state.focused_field = None;
                                dirty = true;
                            }
                        }
                    }
                }
            }
            Event::KeyPress(kp) => {
                let sym = pkeys.group0_keysym(kp.detail);
                let ctrl = (kp.state.bits() & 4) != 0;
                let shift = (kp.state.bits() & 1) != 0;
                if sym == XK_ESCAPE {
                    break 'evloop;
                } else if ctrl && sym == XK_TAB {
                    state.tab = (state.tab + 1) % 3;
                    state.focused_field = None;
                    dirty = true;
                } else if let Some(field) = state.focused_field {
                    let target = if field == 0 {
                        &mut state.name_input
                    } else {
                        &mut state.target_input
                    };
                    if sym == 0xff08 {
                        // BackSpace
                        target.pop();
                        dirty = true;
                    } else if sym == XK_RETURN {
                        if submit_alias(&mut state) {
                            dirty = true;
                        }
                    } else if !ctrl {
                        let typed = tkeys.text_char(kp.detail, kp.state.bits()).or_else(|| {
                            let shifted = pkeys.shifted_keysym(kp.detail, shift);
                            (0x20..=0x7e).contains(&shifted).then_some(shifted as u8 as char)
                        });
                        if let Some(c) = typed.filter(|c| !c.is_control()) {
                            if target.chars().count() < MAX_FIELD_CHARS {
                                target.push(c);
                                dirty = true;
                            }
                        }
                    }
                }
            }
            Event::MappingNotify(_) => {
                pkeys = PhysicalKeys::from_connection(&conn);
                tkeys = xkb::CoreKeymap::from_connection(&conn);
            }
            ref ev if nfua_common_rs::xkb::is_keymap_change_event(ev, xkb_event) => {
                pkeys = PhysicalKeys::from_connection(&conn);
                tkeys = xkb::CoreKeymap::from_connection(&conn);
            }
            _ => {}
        }
        if dirty {
            paint_panel(&mut surf, &mut text_eng, &mut state, pal, scale);
            let _ = surf.present(&conn, win.window, win.gc, win.depth);
        }
    }

    if let Some(ref s) = store {
        if let Some((ox, oy, ow, oh)) =
            window_geom::query_outer_geometry(&conn, win.root, win.window)
        {
            let _ = s.save("panel", SavedGeom::new(ox, oy, ow, oh, false, scale));
        }
    }
    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.destroy_window(win.window);
    let _ = conn.flush();
    0
}

/// Render a 200% HiDPI proof PNG of the panel on the requested tab & current theme.
pub fn render_panel_shot(out_path: &Path, tab: &str) -> Result<(), String> {
    crate::i18n::reload();
    let (conn, screen_num) =
        RustConnection::connect(None).map_err(|e| format!("X11 connect: {e}"))?;
    let scale = shm_surface::detect_scale_strict(Some(&conn), screen_num);
    let snap = theme::current_theme();
    let light = snap.mode(ThemeTarget::Apps) == ThemeMode::Light;
    let pal = Palette::from_theme(light, &snap.accent);
    let mut text_eng = TextEngine::new(wire::env_var("FONT").as_deref())
        .ok_or_else(|| "text engine unavailable".to_string())?;
    text_eng.set_mode(TextMode::from(snap.font_smoothing));

    let pw = (640.0 * scale).round() as u32;
    let ph = (560.0 * scale).round() as u32;
    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, pw, ph);
    let mut state = PanelState::new(tab);
    paint_panel(&mut surf, &mut text_eng, &mut state, pal, scale);
    surf.save_png(out_path)?;
    surf.release(&conn);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::osd::{measure_pill, paint_pill_at, PillState};
    use std::env;
    use std::process::Command;

    #[test]
    fn ukrainian_panel_and_osd_render_without_overlap() {
        const CHILD_ENV: &str = "NFUA_VOICE_I18N_CHILD";
        if env::var_os(CHILD_ENV).as_deref() == Some(std::ffi::OsStr::new("1")) {
            let cfg_home = env::temp_dir().join(format!("nfua-voice-uk-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&cfg_home);
            std::fs::create_dir_all(cfg_home.join("nfua")).unwrap();
            env::set_var("XDG_CONFIG_HOME", &cfg_home);
            env::set_var("HOME", &cfg_home);

            let Some(mut text_eng) = TextEngine::new(None) else {
                let _ = std::fs::remove_dir_all(&cfg_home);
                return;
            };

            let locale_path = nfua_common_rs::i18n::locale_file();
            let pal = Palette::from_theme(false, "#0078D7");

            // Render EN baseline
            nfua_common_rs::i18n::save_locale_to(&locale_path, "en").unwrap();
            crate::i18n::reload();
            assert_eq!(crate::i18n::locale(), "en");

            let sample_entries = vec![HistoryEntry {
                time: "2026-11-19 11:30:00".into(),
                heard: "Open Paint".into(),
                ok: true,
                say: "Opening Paint".into(),
                dry_run: false,
                kind: "heard".into(),
            }];
            let sample_aliases = vec![("my game".into(), "Dota 2".into())];

            let mut en_frames = Vec::new();
            for tab in 0..3 {
                let mut surf = ShmSurface::new_offscreen(640, 560);
                let mut st = PanelState::new("commands");
                st.tab = tab;
                st.entries = sample_entries.clone();
                st.aliases = sample_aliases.clone();
                st.status = PanelStatus::Saved;
                paint_panel(&mut surf, &mut text_eng, &mut st, pal, 1.0);
                en_frames.push(surf.pixels().to_vec());
            }

            let mut pill_en = ShmSurface::new_offscreen(420, 48);
            paint_pill_at(
                &mut pill_en,
                &mut text_eng,
                PillState::Listening,
                "",
                (0, 0),
                (420, 48),
                1.0,
            );

            // Switch to UK and verify translations, pixel diffs, bounds, and zero overlaps
            nfua_common_rs::i18n::save_locale_to(&locale_path, "uk").unwrap();
            crate::i18n::reload();
            assert_eq!(crate::i18n::locale(), "uk");
            assert_ne!(crate::i18n::tr(TITLE), TITLE);
            assert_ne!(
                crate::i18n::pill_default_text(PillState::Listening),
                PillState::Listening.default_text()
            );
            assert_eq!(
                crate::i18n::translate_osd_label("\"Open Paint\"  Opening Paint"),
                "«Відкрити Paint»  Відкриваю Paint"
            );
            assert_ne!(crate::i18n::help_group("Web and files"), "Web and files");

            let (pw, ph) = measure_pill(
                &mut text_eng,
                crate::i18n::pill_default_text(PillState::Listening),
                1.0,
            );
            assert!(pw <= 500 && ph >= 32, "unexpected uk pill size {pw}x{ph}");
            let mut pill_uk = ShmSurface::new_offscreen(420, 48);
            paint_pill_at(
                &mut pill_uk,
                &mut text_eng,
                PillState::Listening,
                "",
                (0, 0),
                (420, 48),
                1.0,
            );
            assert_ne!(pill_en.pixels(), pill_uk.pixels());

            for &(w, h, scale) in &[(640u32, 560u32, 1.0f32), (1280, 1120, 2.0), (420, 360, 1.0)] {
                for (tab, en_px) in en_frames.iter().enumerate() {
                    let mut surf = ShmSurface::new_offscreen(w, h);
                    let mut st = PanelState::new("commands");
                    st.tab = tab;
                    st.entries = sample_entries.clone();
                    st.aliases = sample_aliases.clone();
                    st.status = if tab == 2 {
                        PanelStatus::SayItHint
                    } else {
                        PanelStatus::None
                    };
                    paint_panel(&mut surf, &mut text_eng, &mut st, pal, scale);

                    if w == 640 && h == 560 {
                        assert_ne!(en_px.as_slice(), surf.pixels(), "tab {tab} unchanged in uk");
                    }

                    for hb in &st.hits {
                        assert!(
                            hb.x >= 0 && hb.y >= 0 && hb.x + hb.w <= w as i32 && hb.y + hb.h <= h as i32,
                            "hit out of bounds ({w}x{h} tab {tab}): {hb:?}"
                        );
                    }
                    for i in 0..st.hits.len() {
                        for j in (i + 1)..st.hits.len() {
                            let a = &st.hits[i];
                            let b = &st.hits[j];
                            let ox = a.x.max(b.x) < (a.x + a.w).min(b.x + b.w);
                            let oy = a.y.max(b.y) < (a.y + a.h).min(b.y + b.h);
                            assert!(
                                !(ox && oy),
                                "overlapping hits ({w}x{h} tab {tab}): {a:?} vs {b:?}"
                            );
                        }
                    }
                }
            }

            let _ = std::fs::remove_dir_all(&cfg_home);
            return;
        }

        let exe = env::current_exe().unwrap();
        let out = Command::new(exe)
            .args([
                "--exact",
                "panel::tests::ukrainian_panel_and_osd_render_without_overlap",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "child test failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
