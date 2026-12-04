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
use nfua_common_rs::paths;
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{self, PhysicalKeys, ShmSurface, XK_ESCAPE, XK_RETURN, XK_TAB};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::{self, ThemeMode, ThemeTarget};
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use nfua_common_rs::xkb;
use std::path::Path;
use std::process::Stdio;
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
    status_msg: String,
    hovered: Option<HitTarget>,
    hits: Vec<HitBox>,
    intro_keys_line: String,
}

impl PanelState {
    fn new(tab_name: &str) -> Self {
        let tab = match tab_name {
            "history" => 1,
            "names" => 2,
            _ => 0,
        };
        let keys_raw = settings::value("keys")
            .as_str()
            .unwrap_or("<Super>c,Menu")
            .to_string();
        let press = match hotkeys::parse(&keys_raw) {
            Ok(parsed) => {
                let labs = hotkeys::labels(&parsed, 2);
                if labs.is_empty() {
                    "the Voice Commands key".to_string()
                } else {
                    labs.join(" or ")
                }
            }
            Err(_) => "the Voice Commands key".to_string(),
        };
        let intro_keys_line = format!(
            "Press {press}, say one of these, stop talking. Press it again to end at once."
        );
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
            status_msg: String::new(),
            hovered: None,
            hits: Vec::new(),
            intro_keys_line,
        }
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

fn draw_button(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    pal: Palette,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    label: &str,
    hovered: bool,
    scale: f32,
) {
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

    let tab_titles = ["What you can say", "Recent commands", "Your names"];
    let mut tx = spx(10.0, scale);
    for (idx, &title) in tab_titles.iter().enumerate() {
        let active = state.tab == idx;
        let role = if active { FontRole::UiBold } else { FontRole::UiRegular };
        let bold_w = text_eng
            .layout_line(title, 13.0, scale, FontRole::UiBold)
            .width_phys;
        let lay = text_eng.layout_line(title, 13.0, scale, role);
        let tw = bold_w + spx(28.0, scale);
        let th = tab_bar_h - spx(4.0, scale);
        let ty = spx(4.0, scale);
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
        let text_x = tx + (tw - lay.width_phys) / 2;
        surf.draw_text(
            text_eng,
            text_x,
            baseline,
            tx + tw - spx(4.0, scale),
            title,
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
        tx += tw + spx(4.0, scale);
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
            let intro_h = spx(22.0, scale);
            if y + intro_h > body_top && y < h {
                let elided = text_eng.elide_right(
                    &state.intro_keys_line,
                    content_w - pad_x * 2,
                    12.5,
                    scale,
                    FontRole::UiRegular,
                );
                let lay = text_eng.layout_line(&elided, 12.5, scale, FontRole::UiRegular);
                surf.draw_text(
                    text_eng,
                    pad_x,
                    y + lay.ascent_phys,
                    content_w - pad_x,
                    &elided,
                    12.5,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            }
            y += intro_h + spx(6.0, scale);

            let col_gap = spx(24.0, scale);
            let col_w = ((content_w - pad_x * 2 - col_gap) / 2).max(80);
            let col_x = [pad_x, pad_x + col_w + col_gap];
            let row_h = spx(20.0, scale);

            for &(group, examples) in parse::HELP {
                y += spx(8.0, scale);
                if y + row_h > body_top && y < h {
                    let lay = text_eng.layout_line(group, 13.0, scale, FontRole::UiBold);
                    surf.draw_text(
                        text_eng,
                        pad_x,
                        y + lay.ascent_phys,
                        content_w - pad_x,
                        group,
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
                        for c in 0..2 {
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
                                    col_x[c],
                                    y + lay.ascent_phys,
                                    col_x[c] + col_w,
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
                let lay = text_eng.layout_line("No commands yet.", 13.0, scale, FontRole::UiRegular);
                surf.draw_text(
                    text_eng,
                    pad_x,
                    y + lay.ascent_phys,
                    content_w - pad_x,
                    "No commands yet.",
                    13.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
                y += row_h;
            } else {
                let btn_w = spx(82.0, scale);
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
                        let what_txt = format!("“{}”  →  {}", e.heard.trim_end_matches('.'), e.say);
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
                        if e.ok {
                            let bx = content_w - pad_x - btn_w;
                            let by = y + (row_h - btn_h) / 2;
                            draw_button(
                                surf,
                                text_eng,
                                pal,
                                bx,
                                by,
                                btn_w,
                                btn_h,
                                "Run again",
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
            let intro = "Say a name of your own for an app, a site (url:https://...) or a folder (folder:~/Path).";
            let elided_intro = text_eng.elide_right(intro, content_w - pad_x * 2, 12.5, scale, FontRole::UiRegular);
            let lay_i = text_eng.layout_line(&elided_intro, 12.5, scale, FontRole::UiRegular);
            surf.draw_text(
                text_eng,
                pad_x,
                y + lay_i.ascent_phys,
                content_w - pad_x,
                &elided_intro,
                12.5,
                scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            y += spx(28.0, scale);

            let row_h = spx(30.0, scale);
            let rm_w = spx(74.0, scale);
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
                    let bx = content_w - pad_x - rm_w;
                    let by = y + (row_h - btn_h) / 2;
                    draw_button(
                        surf,
                        text_eng,
                        pal,
                        bx,
                        by,
                        rm_w,
                        btn_h,
                        "Remove",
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
                    surf.fill_rect(pad_x, y + row_h - b1, content_w - pad_x * 2, b1, pal.line);
                }
                y += row_h + spx(2.0, scale);
            }

            // Add row: [spoken name] [Say it] [target] [Add]
            y += spx(10.0, scale);
            let field_h = spx(28.0, scale);
            let gap = spx(8.0, scale);
            let say_w = spx(64.0, scale);
            let add_w = spx(58.0, scale);
            let avail = (content_w - pad_x * 2 - say_w - add_w - gap * 3).max(120);
            let name_w = avail / 2;
            let target_w = avail - name_w;

            let nx = pad_x;
            let sx = nx + name_w + gap;
            let tx_f = sx + say_w + gap;
            let ax = tx_f + target_w + gap;

            // Name input field
            let nb = if state.focused_field == Some(0) { pal.accent } else { pal.field_border };
            surf.fill_rect(nx, y, name_w, field_h, pal.field);
            surf.stroke_rect(nx, y, name_w, field_h, b1, nb);
            let n_txt = if state.name_input.is_empty() { "spoken name" } else { &state.name_input };
            let n_col = if state.name_input.is_empty() { pal.text_dim } else { pal.text };
            let lay_n = text_eng.layout_line(n_txt, 12.5, scale, FontRole::UiRegular);
            let f_base = y + (field_h + lay_n.ascent_phys - lay_n.descent_phys) / 2;
            surf.draw_text(
                text_eng,
                nx + spx(8.0, scale),
                f_base,
                nx + name_w - spx(6.0, scale),
                n_txt,
                12.5,
                scale,
                FontRole::UiRegular,
                n_col,
            );
            state.hits.push(HitBox {
                x: nx,
                y,
                w: name_w,
                h: field_h,
                target: HitTarget::NameField,
            });

            // Say it button
            draw_button(
                surf,
                text_eng,
                pal,
                sx,
                y,
                say_w,
                field_h,
                "Say it",
                state.hovered == Some(HitTarget::SayItBtn),
                scale,
            );
            state.hits.push(HitBox {
                x: sx,
                y,
                w: say_w,
                h: field_h,
                target: HitTarget::SayItBtn,
            });

            // Target input field
            let tb = if state.focused_field == Some(1) { pal.accent } else { pal.field_border };
            surf.fill_rect(tx_f, y, target_w, field_h, pal.field);
            surf.stroke_rect(tx_f, y, target_w, field_h, b1, tb);
            let t_txt = if state.target_input.is_empty() {
                "desktop-id | url:... | folder:..."
            } else {
                &state.target_input
            };
            let t_col = if state.target_input.is_empty() { pal.text_dim } else { pal.text };
            surf.draw_text(
                text_eng,
                tx_f + spx(8.0, scale),
                f_base,
                tx_f + target_w - spx(6.0, scale),
                t_txt,
                12.5,
                scale,
                FontRole::UiRegular,
                t_col,
            );
            state.hits.push(HitBox {
                x: tx_f,
                y,
                w: target_w,
                h: field_h,
                target: HitTarget::TargetField,
            });

            // Add button
            draw_button(
                surf,
                text_eng,
                pal,
                ax,
                y,
                add_w,
                field_h,
                "Add",
                state.hovered == Some(HitTarget::AddAliasBtn),
                scale,
            );
            state.hits.push(HitBox {
                x: ax,
                y,
                w: add_w,
                h: field_h,
                target: HitTarget::AddAliasBtn,
            });

            y += field_h + spx(10.0, scale);
            if !state.status_msg.is_empty() {
                let lay_s = text_eng.layout_line(&state.status_msg, 12.0, scale, FontRole::UiRegular);
                surf.draw_text(
                    text_eng,
                    pad_x,
                    y + lay_s.ascent_phys,
                    content_w - pad_x,
                    &state.status_msg,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.text_dim,
                );
            }
            y += spx(24.0, scale);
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

fn spawn_say_again(text: &str) {
    let mut cmd = paths::self_command(wire::APP);
    cmd.args(["--say", text])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let _ = paths::spawn_reaped(&mut cmd);
}

/// Run the interactive X11 "Voice Commands" panel window.
pub fn run_panel(tab: &str) -> i32 {
    shm_surface::configure_glibc_allocator();
    let Ok((conn, screen_num)) = RustConnection::connect(None) else {
        eprintln!("nfua-voice --panel: cannot connect to X11 display");
        return 1;
    };
    let scale = shm_surface::detect_scale_strict(Some(&conn), screen_num);
    let snap = theme::current_theme();
    let light = snap.mode(ThemeTarget::Apps) == ThemeMode::Light;
    let pal = Palette::from_theme(light, &snap.accent);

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
    window_geom::set_window_title(&conn, win.window, TITLE);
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

    'evloop: while let Ok(ev) = conn.wait_for_event() {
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
                                        state.status_msg = "Saved".into();
                                        state.reload_aliases();
                                    }
                                    Err(e) => state.status_msg = e,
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
                            state.status_msg =
                                "Use `nfua-voice --listen-once --for name` to dictate a spoken name"
                                    .into();
                            dirty = true;
                        }
                        Some(HitTarget::AddAliasBtn) => {
                            let n = state.name_input.trim().to_string();
                            let t = state.target_input.trim().to_string();
                            if !n.is_empty() && !t.is_empty() {
                                match settings::do_action("add_alias", &format!("{n}={t}")) {
                                    Ok(_) => {
                                        state.status_msg = "Saved".into();
                                        state.name_input.clear();
                                        state.target_input.clear();
                                        state.reload_aliases();
                                    }
                                    Err(e) => state.status_msg = e,
                                }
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
                        let n = state.name_input.trim().to_string();
                        let t = state.target_input.trim().to_string();
                        if !n.is_empty() && !t.is_empty() {
                            match settings::do_action("add_alias", &format!("{n}={t}")) {
                                Ok(_) => {
                                    state.status_msg = "Saved".into();
                                    state.name_input.clear();
                                    state.target_input.clear();
                                    state.reload_aliases();
                                }
                                Err(e) => state.status_msg = e,
                            }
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
            Event::Unknown(ref raw)
                if xkb_event.is_some_and(|code| xkb::is_xkb_keymap_change(raw, code)) =>
            {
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
