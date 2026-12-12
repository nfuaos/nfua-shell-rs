//! Notes List hub window styled with NFUA OS Modern Design Code
//! (`C6 — Titanium Neon` + Code C Plush Shapes).
//!
//! Features:
//! - Jet-black `#060709` (dark) / `#f5f6f9` (light) canvas via `ModernTokens`
//! - Vivid accent full-pill `+ New note` button + `10 lpx` rounded live Search input
//! - Segmented pill switcher for `Notes` / `Recently deleted` with live counts
//! - `12 lpx` rounded note preview cards (`#12151c` dark / `#ffffff` light) with `4 lpx` colour
//!   accent pill bar, bold title, timestamp, preview snippet, and hover quick-open / quick-delete pills
//! - Single-click select, double-click/Enter open or restore, Delete key, right-click context menu
//! - Exact outer geometry save/restore (`~/.config/nfua/sticky/list-window.json`)

use std::time::{Duration, Instant};

use nfua_common_rs::context_menu::{self, MenuItem};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::modern_ui::{
    draw_card, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    PhysicalKeys, ShmSurface, XK_DELETE, XK_DOWN, XK_ESCAPE, XK_RETURN, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    BackPixmap, ConfigureWindowAux, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask,
    Gravity, KeyButMask, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

type Rect4 = (i32, i32, i32, i32);

use crate::store::{self, format_datetime, NoteRecord, DISPLAY_NAME, KEEP_DELETED_DAYS};
use crate::theme_look::{
    draw_close_icon, draw_open_icon, draw_plus_icon, draw_restore_icon, draw_search_icon,
    draw_trash_icon, list_palette, note_strip_body, Rgb,
};
use crate::x11_util::{self, CursorKind, HiDpiCursors, X11Atoms};

const XK_BACKSPACE: u32 = 0xff08;
const XK_F1: u32 = 0xffbe;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListAction {
    None,
    NewNote,
    OpenNote(String),
    CopyNote(String, bool),
    DuplicateNote(String),
    DeleteNotes(Vec<String>),
    RestoreNotes(Vec<String>),
    ForgetNotes(Vec<String>),
    CloseSelf,
    ShowAbout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardQuickAct {
    Primary, // Open (Notes tab) or Restore (Recently deleted tab)
    Delete,  // Delete (Notes tab) or Delete for good (Recently deleted tab)
}

pub struct NotesListWindow {
    pub win: Window,
    pub gc: u32,
    pub surf: ShmSurface,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub scale: f32,
    pub new_btn_w: i32,
    pub visible: bool,
    pub painted: bool,
    pub tab: usize, // 0 = Notes, 1 = Recently deleted
    pub search: String,
    pub search_focused: bool,
    /// Ctrl+A in the search box: the whole query is selected (BackSpace / Delete clear it,
    /// typing replaces it). The box has no caret movement, so this is its only selection.
    pub search_all_selected: bool,
    pub notes_all: Vec<NoteRecord>,
    pub bad_files: Vec<String>,
    pub filtered: Vec<NoteRecord>,
    pub selected_id: Option<String>,
    pub hovered_row: Option<usize>,
    pub hovered_card_act: Option<(usize, CardQuickAct)>,
    pub hovered_new: bool,
    pub hovered_clear: bool,
    pub hovered_tab: Option<usize>,
    pub scroll_y: i32,
    sb_drag_grab: Option<i32>,
    sb_hovered: bool,
    pub caret_visible: bool,
    pub last_blink: Instant,
    last_click_at: Option<Instant>,
    last_click_row: Option<usize>,
}

impl NotesListWindow {
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        conn: &RustConnection,
        screen_num: usize,
        atoms: &X11Atoms,
        text: &mut TextEngine,
        scale: f32,
        light: bool,
        accent: Rgb,
        notes: Vec<NoteRecord>,
        bad: Vec<String>,
    ) -> Result<Self, String> {
        let scr = &conn.setup().roots[screen_num];
        let s = |v: i32| ((v as f32) * scale).round() as i32;
        let def_w = s(400);
        let def_h = s(540);
        let min_w = s(280);
        let min_h = s(320);
        let wa = x11_util::workarea(conn, screen_num, atoms);

        let [mut gx, mut gy, mut gw, mut gh] = store::load_list_geometry().unwrap_or([
            wa[0] + (wa[2] - def_w) / 2,
            wa[1] + (wa[3] - def_h) / 2,
            def_w,
            def_h,
        ]);
        gw = gw.max(min_w);
        gh = gh.max(min_h);
        gx = gx.clamp(wa[0], (wa[0] + wa[2] - gw).max(wa[0]));
        gy = gy.clamp(wa[1], (wa[1] + wa[3] - gh).max(wa[1]));

        let win = conn.generate_id().map_err(|e| format!("{e}"))?;
        let gc = conn.generate_id().map_err(|e| format!("{e}"))?;
        let aux = CreateWindowAux::new()
            .background_pixmap(BackPixmap::NONE)
            .bit_gravity(Gravity::NORTH_WEST)
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::STRUCTURE_NOTIFY
                    | EventMask::FOCUS_CHANGE
                    | EventMask::KEY_PRESS
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::POINTER_MOTION
                    | EventMask::LEAVE_WINDOW,
            );
        conn.create_window(
            scr.root_depth,
            win,
            scr.root,
            gx as i16,
            gy as i16,
            gw as u16,
            gh as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            scr.root_visual,
            &aux,
        )
        .map_err(|e| format!("{e}"))?;
        conn.create_gc(gc, win, &CreateGCAux::new().graphics_exposures(0))
            .map_err(|e| format!("{e}"))?;

        x11_util::set_window_title(conn, win, atoms, i18n::tr(DISPLAY_NAME));
        x11_util::set_wm_class(conn, win, store::APP, store::APP);
        nfua_common_rs::window_icon::set_window_icon(conn, win, store::APP);
        x11_util::set_wm_protocols(conn, win, atoms);
        x11_util::set_normal_hints(conn, win, gx, gy, gw, gh, min_w, min_h);

        let mut surf = ShmSurface::new(conn);
        surf.ensure_size(conn, gw as u32, gh as u32);
        let new_btn_w = Self::calc_new_btn_w(text, scale);

        let mut lw = Self {
            win,
            gc,
            surf,
            x: gx,
            y: gy,
            w: gw,
            h: gh,
            scale,
            new_btn_w,
            visible: true,
            painted: false,
            tab: 0,
            search: String::new(),
            search_focused: true,
            search_all_selected: false,
            notes_all: notes,
            bad_files: bad,
            filtered: Vec::new(),
            selected_id: None,
            hovered_row: None,
            hovered_card_act: None,
            hovered_new: false,
            hovered_clear: false,
            hovered_tab: None,
            scroll_y: 0,
            sb_drag_grab: None,
            sb_hovered: false,
            caret_visible: true,
            last_blink: Instant::now(),
            last_click_at: None,
            last_click_row: None,
        };
        lw.refilter();
        lw.render(text, light, accent);
        let _ = conn.configure_window(
            win,
            &ConfigureWindowAux::new()
                .x(gx)
                .y(gy)
                .width(gw as u32)
                .height(gh as u32),
        );
        let _ = conn.map_window(win);
        let _ = lw.surf.present(conn, win, gc, scr.root_depth);
        let _ = conn.flush();
        lw.painted = true;
        Ok(lw)
    }

    pub fn s(&self, v: i32) -> i32 {
        ((v as f32) * self.scale).round() as i32
    }

    fn row_height(&self) -> i32 {
        self.s(74)
    }

    pub fn update_notes(&mut self, notes: Vec<NoteRecord>, bad: Vec<String>) {
        self.notes_all = notes;
        self.bad_files = bad;
        self.refilter();
    }

    pub fn refilter(&mut self) {
        let want_del = self.tab == 1;
        self.filtered = self
            .notes_all
            .iter()
            .filter(|d| d.deleted.is_some() == want_del && d.matches(&self.search))
            .cloned()
            .collect();
        if let Some(ref sid) = self.selected_id {
            if !self.filtered.iter().any(|d| &d.id == sid) {
                self.selected_id = None;
            }
        }
        let (_, _, _, lh) = self.list_rect();
        let total_h = (self.filtered.len() as i32) * self.row_height();
        self.scroll_y = self.scroll_y.clamp(0, (total_h - lh).max(0));
    }

    fn calc_new_btn_w(text: &mut TextEngine, scale: f32) -> i32 {
        let lbl = i18n::tr("New note");
        let tw = text.measure_width(lbl, 12.0, scale, FontRole::UiBold);
        let s = |v: i32| ((v as f32) * scale).round() as i32;
        s(104).max(s(13) + s(5) + tw + s(24))
    }

    fn new_btn_rect(&self) -> (i32, i32, i32, i32) {
        (self.s(14), self.s(14), self.new_btn_w, self.s(34))
    }

    fn search_rect(&self) -> (i32, i32, i32, i32) {
        let (nx, ny, nw, nh) = self.new_btn_rect();
        let x = nx + nw + self.s(10);
        (x, ny, (self.w - self.s(14) - x).max(self.s(90)), nh)
    }

    fn search_clear_rect(&self) -> (i32, i32, i32, i32) {
        let (sx, sy, sw, sh) = self.search_rect();
        let sz = self.s(20);
        (sx + sw - sz - self.s(6), sy + (sh - sz) / 2, sz, sz)
    }

    fn tab_bar_rect(&self) -> (i32, i32, i32, i32) {
        let (_, ny, _, nh) = self.new_btn_rect();
        (
            self.s(14),
            ny + nh + self.s(12),
            (self.w - self.s(28)).max(120),
            self.s(32),
        )
    }

    fn tab_rect(&self, idx: usize) -> (i32, i32, i32, i32) {
        let (tx, ty, tw, th) = self.tab_bar_rect();
        let pad = self.s(3);
        let inner_w = (tw - pad * 2).max(40);
        let inner_h = (th - pad * 2).max(16);
        let half = inner_w / 2;
        if idx == 0 {
            (tx + pad, ty + pad, half, inner_h)
        } else {
            (tx + pad + half, ty + pad, inner_w - half, inner_h)
        }
    }

    fn footer_rect(&self) -> (i32, i32, i32, i32) {
        let fh = self.s(28);
        (
            self.s(14),
            self.h - self.s(4) - fh,
            (self.w - self.s(28)).max(80),
            fh,
        )
    }

    fn list_rect(&self) -> (i32, i32, i32, i32) {
        let (_, ty, _, th) = self.tab_bar_rect();
        let (_, fy, _, _) = self.footer_rect();
        let y = ty + th + self.s(10);
        (
            self.s(14),
            y,
            (self.w - self.s(28)).max(100),
            (fy - self.s(8) - y).max(40),
        )
    }

    fn vscrollbar(&self) -> Option<VScrollbar> {
        let (lx, ly, lw, lh) = self.list_rect();
        if lh <= 20 {
            return None;
        }
        let total_h = (self.filtered.len() as i32) * self.row_height();
        let sb_w = self.s(6).max(4);
        let sbx = lx + lw - sb_w;
        let min_thumb = self.s(26).max(16);
        let min_hit_w = (14.0 * self.scale).round() as i32;
        VScrollbar::compute(
            sbx,
            ly,
            sb_w,
            lh,
            lh,
            total_h,
            self.scroll_y,
            min_thumb,
            min_hit_w,
        )
    }

    fn card_rect_for_idx(&self, idx: usize) -> (i32, i32, i32, i32) {
        let (lx, ly, lw, lh) = self.list_rect();
        let row_h = self.row_height();
        let total_h = (self.filtered.len() as i32) * row_h;
        let sb_w = if total_h > lh { self.s(12) } else { 0 };
        let rw = (lw - sb_w).max(60);
        let ry = ly + (idx as i32) * row_h - self.scroll_y;
        let gap_y = self.s(4);
        (lx, ry + gap_y, rw, (row_h - gap_y * 2).max(32))
    }

    fn card_action_rects(&self, idx: usize) -> (Rect4, Rect4) {
        let (rx, cy, rw, ch) = self.card_rect_for_idx(idx);
        let bsz = self.s(26);
        let gap = self.s(6);
        let pad_r = self.s(10);
        let by = cy + (ch - bsz) / 2;
        let del_r = (rx + rw - pad_r - bsz, by, bsz, bsz);
        let pri_r = (del_r.0 - gap - bsz, by, bsz, bsz);
        (pri_r, del_r)
    }

    pub fn render(&mut self, text: &mut TextEngine, light: bool, accent: Rgb) {
        self.new_btn_w = Self::calc_new_btn_w(text, self.scale);
        let pal = list_palette(light, accent);
        let w = self.w;
        let h = self.h;
        let bdr = self.s(1).max(1);

        // Full C6 Titanium Neon canvas
        self.surf.fill_rect(0, 0, w, h, pal.window);

        // 1. Scrollable Rounded Note Preview Cards (painted first so header/footer cleanly mask edges)
        let (lx, ly, lw, lh) = self.list_rect();
        let row_h = self.row_height();

        let (asc_b, _, lh_b) = text.line_metrics(12.5, self.scale, FontRole::UiBold);
        let (asc_s, _, _) = text.line_metrics(11.0, self.scale, FontRole::UiRegular);
        let (asc_t, _, _) = text.line_metrics(10.5, self.scale, FontRole::UiRegular);

        if self.filtered.is_empty() {
            let empty_msg = i18n::tr(if !self.search.trim().is_empty() {
                "No matching notes"
            } else if self.tab == 1 {
                "No recently deleted notes"
            } else {
                "No notes yet — click + New note"
            });
            let (ea, ed, _) = text.line_metrics(12.0, self.scale, FontRole::UiRegular);
            let elided_empty = elide_text(text, empty_msg, 12.0, self.scale, FontRole::UiRegular, lw - self.s(16));
            let ew = text.measure_width(&elided_empty, 12.0, self.scale, FontRole::UiRegular);
            self.surf.draw_text(
                text,
                lx + (lw - ew) / 2,
                ly + lh / 3 + (ea - ed) / 2,
                lx + lw,
                &elided_empty,
                12.0,
                self.scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
        } else {
            let act_icon_sz = self.s(14);
            for (idx, note) in self.filtered.iter().enumerate() {
                let ry = ly + (idx as i32) * row_h - self.scroll_y;
                if ry + row_h <= ly || ry >= ly + lh {
                    continue;
                }
                let (rx, cy, rw, ch) = self.card_rect_for_idx(idx);
                let is_sel = self.selected_id.as_deref() == Some(note.id.as_str());
                let is_hov = self.hovered_row == Some(idx);

                let r_card = ModernTokens::radius_px(pal.tok.r_card, rw, ch, self.scale);
                if !is_sel && !is_hov {
                    draw_card(&mut self.surf, rx, cy, rw, ch, self.scale, &pal.tok);
                } else {
                    let card_bg = if is_sel { pal.card_sel } else { pal.card_hover };
                    let card_bdr = if is_sel {
                        pal.accent
                    } else {
                        pal.tok.border_strong
                    };
                    fill_rounded_rect(&mut self.surf, rx, cy, rw, ch, r_card, card_bg);
                    stroke_rounded_rect(&mut self.surf, rx, cy, rw, ch, r_card, bdr, card_bdr);
                }

                // Crisp 4 lpx rounded coloured left accent bar inside card
                let bar_w = self.s(4).max(3);
                let bar_x = rx + self.s(8);
                let bar_y = cy + self.s(10);
                let bar_h = (ch - self.s(20)).max(8);
                let bar_r = ModernTokens::radius_px(pal.tok.r_pill, bar_w, bar_h, self.scale);
                let (strip_rgb, _) = note_strip_body(&note.colour, light);
                fill_rounded_rect(&mut self.surf, bar_x, bar_y, bar_w, bar_h, bar_r, strip_rgb);

                // Card content area
                let tx = bar_x + bar_w + self.s(10);
                let (pri_r, del_r) = self.card_action_rects(idx);
                let tr = if is_hov {
                    pri_r.0 - self.s(8)
                } else {
                    rx + rw - self.s(12)
                };
                let ty = cy + self.s(11);

                let title_str = {
                    let t = note.title(60);
                    if t.is_empty() {
                        i18n::tr("(empty note)").to_owned()
                    } else {
                        t
                    }
                };
                let when = format_datetime(note.deleted.unwrap_or(note.modified));
                let when_w = text.measure_width(&when, 10.5, self.scale, FontRole::UiRegular);
                let title_max_w = if is_hov {
                    (tr - tx).max(self.s(40))
                } else {
                    (tr - tx - when_w - self.s(8)).max(self.s(40))
                };
                let title_elided =
                    elide_text(text, &title_str, 12.5, self.scale, FontRole::UiBold, title_max_w);

                self.surf.draw_text(
                    text,
                    tx,
                    ty + asc_b,
                    tx + title_max_w,
                    &title_elided,
                    12.5,
                    self.scale,
                    FontRole::UiBold,
                    pal.text,
                );

                if !is_hov {
                    self.surf.draw_text(
                        text,
                        tr - when_w,
                        ty + asc_t + (asc_b - asc_t) / 2,
                        tr + self.s(2),
                        &when,
                        10.5,
                        self.scale,
                        FontRole::UiRegular,
                        pal.text_dim,
                    );
                }

                // Second line preview snippet
                let rest_parts: Vec<&str> = note
                    .text
                    .lines()
                    .skip(1)
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .collect();
                let mut rest = rest_parts.join(" ");
                if let Some(del_ts) = note.deleted {
                    let elapsed_days =
                        ((store::now_unix() - del_ts).max(0.0) / 86400.0).floor() as i64;
                    let left = (KEEP_DELETED_DAYS - elapsed_days).max(0);
                    let prefix = if i18n::current_locale() == "en" {
                        format!("kept {left} more day{}", if left == 1 { "" } else { "s" })
                    } else if left == 1 {
                        i18n::tr("1 day").to_owned()
                    } else if left == 7 {
                        i18n::tr("7 days").to_owned()
                    } else {
                        format!("{left} / {}", i18n::tr("7 days"))
                    };
                    rest = if rest.is_empty() {
                        prefix
                    } else {
                        format!("{prefix} · {rest}")
                    };
                }
                if rest.is_empty() && is_hov {
                    rest = when;
                }
                if !rest.is_empty() {
                    let prev_max = (tr - tx).max(self.s(40));
                    let prev_elided =
                        elide_text(text, &rest, 11.0, self.scale, FontRole::UiRegular, prev_max);
                    self.surf.draw_text(
                        text,
                        tx,
                        ty + lh_b + self.s(4) + asc_s,
                        tx + prev_max,
                        &prev_elided,
                        11.0,
                        self.scale,
                        FontRole::UiRegular,
                        pal.text_dim,
                    );
                }

                // Hover quick-action pills (Open/Restore + Delete/Forget)
                if is_hov {
                    let hov_pri = self.hovered_card_act == Some((idx, CardQuickAct::Primary));
                    let hov_del = self.hovered_card_act == Some((idx, CardQuickAct::Delete));

                    let rp = ModernTokens::radius_px(pal.tok.r_pill, pri_r.2, pri_r.3, self.scale);
                    let p_bg = if hov_pri {
                        pal.tok.accent_soft
                    } else {
                        pal.tok.card
                    };
                    let p_bdr = if hov_pri { pal.accent } else { pal.border };
                    let p_fg = if hov_pri { pal.accent } else { pal.text };
                    fill_rounded_rect(&mut self.surf, pri_r.0, pri_r.1, pri_r.2, pri_r.3, rp, p_bg);
                    stroke_rounded_rect(
                        &mut self.surf,
                        pri_r.0,
                        pri_r.1,
                        pri_r.2,
                        pri_r.3,
                        rp,
                        bdr,
                        p_bdr,
                    );
                    let pix = pri_r.0 + (pri_r.2 - act_icon_sz) / 2;
                    let piy = pri_r.1 + (pri_r.3 - act_icon_sz) / 2;
                    if self.tab == 1 {
                        draw_restore_icon(&mut self.surf, pix, piy, act_icon_sz, p_fg);
                    } else {
                        draw_open_icon(&mut self.surf, pix, piy, act_icon_sz, p_fg);
                    }

                    let rd = ModernTokens::radius_px(pal.tok.r_pill, del_r.2, del_r.3, self.scale);
                    let d_bg = if hov_del {
                        pal.tok.danger
                    } else {
                        pal.tok.card
                    };
                    let d_bdr = if hov_del { pal.tok.danger } else { pal.border };
                    let d_fg = if hov_del {
                        (255, 255, 255)
                    } else {
                        pal.text_dim
                    };
                    fill_rounded_rect(&mut self.surf, del_r.0, del_r.1, del_r.2, del_r.3, rd, d_bg);
                    stroke_rounded_rect(
                        &mut self.surf,
                        del_r.0,
                        del_r.1,
                        del_r.2,
                        del_r.3,
                        rd,
                        bdr,
                        d_bdr,
                    );
                    let dix = del_r.0 + (del_r.2 - act_icon_sz) / 2;
                    let diy = del_r.1 + (del_r.3 - act_icon_sz) / 2;
                    draw_trash_icon(&mut self.surf, dix, diy, act_icon_sz, d_fg);
                }
            }
        }

        // Slim pill scrollbar if needed
        if let Some(sb) = self.vscrollbar() {
            let active = self.sb_drag_grab.is_some();
            let sb_col = if active {
                pal.accent
            } else if self.sb_hovered {
                mix_rgb(pal.scroll_handle, pal.accent, 0.45)
            } else {
                pal.scroll_handle
            };
            if active || self.sb_hovered {
                let track_col = mix_rgb(pal.window, pal.scroll_handle, 0.18);
                let tr_r = ModernTokens::radius_px(pal.tok.r_pill, sb.track_w, sb.track_h, self.scale);
                fill_rounded_rect(
                    &mut self.surf,
                    sb.track_x,
                    sb.track_y,
                    sb.track_w,
                    sb.track_h,
                    tr_r,
                    track_col,
                );
            }
            let sb_r = ModernTokens::radius_px(pal.tok.r_pill, sb.track_w, sb.thumb_h, self.scale);
            fill_rounded_rect(
                &mut self.surf,
                sb.track_x,
                sb.thumb_y,
                sb.track_w,
                sb.thumb_h,
                sb_r,
                sb_col,
            );
        }

        // Clean top mask over any scrolled card overhang
        self.surf.fill_rect(0, 0, w, ly, pal.window);

        // 2. Top bar: Vivid full-pill [+ New note] button + 10 lpx rounded Search field
        let (nx, ny, nw, nh) = self.new_btn_rect();
        let nb_bg = if self.hovered_new {
            pal.accent_hover
        } else {
            pal.accent_text_bg
        };
        let r_new = ModernTokens::radius_px(pal.tok.r_pill, nw, nh, self.scale);
        fill_rounded_rect(&mut self.surf, nx, ny, nw, nh, r_new, nb_bg);

        let (asc12, desc12, _) = text.line_metrics(12.0, self.scale, FontRole::UiBold);
        let new_lbl = i18n::tr("New note");
        let plus_sz = self.s(13);
        let new_tw = text.measure_width(new_lbl, 12.0, self.scale, FontRole::UiBold);
        let content_w = plus_sz + self.s(5) + new_tw;
        let content_x = nx + (nw - content_w) / 2;
        draw_plus_icon(
            &mut self.surf,
            content_x,
            ny + (nh - plus_sz) / 2,
            plus_sz,
            pal.accent_text,
        );
        self.surf.draw_text(
            text,
            content_x + plus_sz + self.s(5),
            ny + (nh + asc12 - desc12) / 2,
            nx + nw - self.s(6),
            new_lbl,
            12.0,
            self.scale,
            FontRole::UiBold,
            pal.accent_text,
        );

        let (sx, sy, sw, sh) = self.search_rect();
        let r_inp = ModernTokens::radius_px(pal.tok.r_input, sw, sh, self.scale);
        fill_rounded_rect(&mut self.surf, sx, sy, sw, sh, r_inp, pal.field);
        let s_bdr = if self.search_focused {
            pal.field_border_focus
        } else {
            pal.field_border
        };
        let s_bw = if self.search_focused {
            self.s(2).max(2)
        } else {
            bdr
        };
        stroke_rounded_rect(&mut self.surf, sx, sy, sw, sh, r_inp, s_bw, s_bdr);

        // Leading search magnifying glass icon
        let ico = self.s(13);
        let sx_ico = sx + self.s(10);
        let ico_col = if self.search_focused {
            pal.accent
        } else {
            pal.text_dim
        };
        draw_search_icon(&mut self.surf, sx_ico, sy + (sh - ico) / 2, ico, ico_col);

        let (asc_r, desc_r, _) = text.line_metrics(12.0, self.scale, FontRole::UiRegular);
        let text_x = sx + self.s(29);
        let text_max = if self.search.is_empty() {
            sx + sw - self.s(10)
        } else {
            self.search_clear_rect().0 - self.s(6)
        };
        let text_y = sy + (sh + asc_r - desc_r) / 2;
        if self.search.is_empty() {
            self.surf.draw_text(
                text,
                text_x,
                text_y,
                text_max,
                i18n::tr("Search notes…"),
                12.0,
                self.scale,
                FontRole::UiRegular,
                pal.text_dim,
            );
            if self.search_focused && self.caret_visible {
                self.surf.fill_rect(
                    text_x,
                    sy + self.s(7),
                    self.s(2).max(1),
                    sh - self.s(14),
                    pal.accent,
                );
            }
        } else {
            let mut field_text = pal.field_text;
            if self.search_focused && self.search_all_selected {
                let sw_px = text.measure_width(&self.search, 12.0, self.scale, FontRole::UiRegular);
                let hl_w = sw_px.min(text_max - text_x).max(1);
                self.surf.fill_rect(text_x, sy + self.s(6), hl_w, sh - self.s(12), pal.accent_text_bg);
                field_text = pal.accent_text;
            }
            self.surf.draw_text(
                text,
                text_x,
                text_y,
                text_max,
                &self.search,
                12.0,
                self.scale,
                FontRole::UiRegular,
                field_text,
            );
            if self.search_focused && self.caret_visible {
                let sw_px = text.measure_width(&self.search, 12.0, self.scale, FontRole::UiRegular);
                let cx = (text_x + sw_px).min(text_max);
                self.surf.fill_rect(
                    cx,
                    sy + self.s(7),
                    self.s(2).max(1),
                    sh - self.s(14),
                    pal.accent,
                );
            }
            let (cx, cy, cw, ch) = self.search_clear_rect();
            if self.hovered_clear {
                let rc = ModernTokens::radius_px(pal.tok.r_pill, cw, ch, self.scale);
                fill_rounded_rect(&mut self.surf, cx, cy, cw, ch, rc, pal.hover);
            }
            let csz = self.s(11);
            draw_close_icon(
                &mut self.surf,
                cx + (cw - csz) / 2,
                cy + (ch - csz) / 2,
                csz,
                if self.hovered_clear {
                    pal.text
                } else {
                    pal.text_dim
                },
            );
        }

        // 3. Segmented Pill Tab Switcher: Notes | Recently deleted
        let (tbx, tby, tbw, tbh) = self.tab_bar_rect();
        let r_track = ModernTokens::radius_px(pal.tok.r_pill, tbw, tbh, self.scale);
        let track_bg = pal.tok.sidebar;
        fill_rounded_rect(&mut self.surf, tbx, tby, tbw, tbh, r_track, track_bg);
        stroke_rounded_rect(&mut self.surf, tbx, tby, tbw, tbh, r_track, bdr, pal.border);

        let total = self.notes_all.iter().filter(|d| d.deleted.is_none()).count();
        let gone = self.notes_all.len() - total;
        let notes_hdr = i18n::tr("Notes");
        let del_hdr = i18n::tr("Recently deleted");
        let tab_labels = [
            if total > 0 {
                format!("{notes_hdr} ({total})")
            } else {
                notes_hdr.to_owned()
            },
            if gone > 0 {
                format!("{del_hdr} ({gone})")
            } else {
                del_hdr.to_owned()
            },
        ];

        for (i, label) in tab_labels.iter().enumerate() {
            let (tx, ty, tw, th) = self.tab_rect(i);
            let is_sel = self.tab == i;
            let r_seg = ModernTokens::radius_px(pal.tok.r_pill, tw, th, self.scale);
            if is_sel {
                let seg_bg = if light { pal.card } else { pal.tok.card2 };
                let seg_bdr = if light {
                    pal.border
                } else {
                    pal.tok.border_strong
                };
                fill_rounded_rect(&mut self.surf, tx, ty, tw, th, r_seg, seg_bg);
                stroke_rounded_rect(&mut self.surf, tx, ty, tw, th, r_seg, bdr, seg_bdr);
            } else if self.hovered_tab == Some(i) {
                fill_rounded_rect(&mut self.surf, tx, ty, tw, th, r_seg, pal.hover);
            }
            let role = if is_sel {
                FontRole::UiBold
            } else {
                FontRole::UiRegular
            };
            let (ta, td, _) = text.line_metrics(11.5, self.scale, role);
            let max_lw = (tw - self.s(12)).max(self.s(24));
            let label_drawn = elide_text(text, label, 11.5, self.scale, role, max_lw);
            let label_w = text.measure_width(&label_drawn, 11.5, self.scale, role);
            let fg = if is_sel { pal.text } else { pal.text_dim };
            let max_tx = tx + tw - self.s(6);
            self.surf.draw_text(
                text,
                tx + (tw - label_w) / 2,
                ty + (th + ta - td) / 2,
                max_tx,
                &label_drawn,
                11.5,
                self.scale,
                role,
                fg,
            );
        }

        // 4. Clean Footer mask + hairline + status line
        let (fx, fy, fw, fh) = self.footer_rect();
        let foot_top = fy - self.s(4);
        self.surf
            .fill_rect(0, foot_top, w, h - foot_top, pal.window);
        self.surf.fill_rect(fx, foot_top, fw, bdr, pal.border);

        let is_en = i18n::current_locale() == "en";
        let mut parts = if is_en {
            vec![format!("{total} note{}", if total == 1 { "" } else { "s" })]
        } else {
            vec![format!("{}: {total}", i18n::tr("Notes"))]
        };
        if gone > 0 {
            if is_en {
                parts.push(format!("{gone} recently deleted"));
            } else {
                parts.push(format!("{}: {gone}", i18n::tr("Recently deleted")));
            }
        }
        if !self.search.trim().is_empty() {
            if is_en {
                parts.push(format!("{} found", self.filtered.len()));
            } else {
                parts.push(format!("{}: {}", i18n::tr("Found"), self.filtered.len()));
            }
        }
        let mut foot = parts.join(" · ");
        if !self.bad_files.is_empty() {
            let nb = self.bad_files.len();
            if is_en {
                foot.push_str(&format!(
                    " · {nb} file{} could not be read (left as they are)",
                    if nb == 1 { "" } else { "s" }
                ));
            } else {
                foot.push_str(&format!(
                    " · {} ({nb})",
                    i18n::tr("some files could not be read")
                ));
            }
        }
        if self.tab == 1 {
            if is_en {
                foot.push_str(&format!(" · kept {KEEP_DELETED_DAYS} days"));
            } else {
                foot.push_str(&format!(" · {}", i18n::tr("7 days")));
            }
        }
        let foot_col = if self.bad_files.is_empty() {
            pal.text_dim
        } else {
            pal.warn
        };
        let (fa, fd, _) = text.line_metrics(11.0, self.scale, FontRole::UiRegular);
        self.surf.draw_text(
            text,
            fx,
            fy + (fh + fa - fd) / 2,
            fx + fw,
            &foot,
            11.0,
            self.scale,
            FontRole::UiRegular,
            foot_col,
        );
    }

    pub fn present(&mut self, conn: &RustConnection, depth: u8) {
        let _ = self.surf.present(conn, self.win, self.gc, depth);
        self.painted = true;
    }

    pub fn on_configure(&mut self, conn: &RustConnection, x: i32, y: i32, w: i32, h: i32) -> bool {
        self.x = x;
        self.y = y;
        if (w != self.w || h != self.h) && w > 0 && h > 0 {
            self.w = w;
            self.h = h;
            self.surf.ensure_size(conn, w as u32, h as u32);
            return true;
        }
        false
    }

    fn row_at(&self, px: i32, py: i32) -> Option<usize> {
        let (lx, ly, lw, lh) = self.list_rect();
        if px < lx || px >= lx + lw || py < ly || py >= ly + lh {
            return None;
        }
        let idx = ((py - ly + self.scroll_y) / self.row_height()) as usize;
        (idx < self.filtered.len()).then_some(idx)
    }

    pub fn on_leave(&mut self) -> bool {
        let changed = self.hovered_row.is_some()
            || self.hovered_card_act.is_some()
            || self.hovered_new
            || self.hovered_clear
            || self.hovered_tab.is_some()
            || self.sb_hovered;
        self.hovered_row = None;
        self.hovered_card_act = None;
        self.hovered_new = false;
        self.hovered_clear = false;
        self.hovered_tab = None;
        self.sb_hovered = false;
        changed
    }

    pub fn on_button_release(&mut self) -> bool {
        self.sb_drag_grab.take().is_some()
    }

    pub fn on_motion(
        &mut self,
        conn: &RustConnection,
        cursors: &mut HiDpiCursors,
        px: i32,
        py: i32,
    ) -> bool {
        if let Some(grab) = self.sb_drag_grab {
            if let Some(sb) = self.vscrollbar() {
                let ns = sb.drag_scroll(py, grab);
                if ns != self.scroll_y {
                    self.scroll_y = ns;
                    return true;
                }
            }
            return false;
        }
        let in_r = |r: (i32, i32, i32, i32)| {
            px >= r.0 && px < r.0 + r.2 && py >= r.1 && py < r.1 + r.3
        };
        let sb_hov = self.vscrollbar().is_some_and(|sb| sb.hit_track(px, py));
        let hov_new = in_r(self.new_btn_rect());
        let hov_clear = !self.search.is_empty() && in_r(self.search_clear_rect());
        let hov_tab = if in_r(self.tab_rect(0)) {
            Some(0)
        } else if in_r(self.tab_rect(1)) {
            Some(1)
        } else {
            None
        };
        let hov_row = if sb_hov { None } else { self.row_at(px, py) };
        let hov_card_act = hov_row.and_then(|idx| {
            let (pri_r, del_r) = self.card_action_rects(idx);
            if in_r(pri_r) {
                Some((idx, CardQuickAct::Primary))
            } else if in_r(del_r) {
                Some((idx, CardQuickAct::Delete))
            } else {
                None
            }
        });

        let ckind = if in_r(self.search_rect()) && !hov_clear {
            CursorKind::IBeam
        } else {
            CursorKind::Default
        };
        cursors.set(conn, self.win, ckind);

        let changed = hov_new != self.hovered_new
            || hov_clear != self.hovered_clear
            || hov_tab != self.hovered_tab
            || hov_row != self.hovered_row
            || hov_card_act != self.hovered_card_act
            || sb_hov != self.sb_hovered;
        self.hovered_new = hov_new;
        self.hovered_clear = hov_clear;
        self.hovered_tab = hov_tab;
        self.hovered_row = hov_row;
        self.hovered_card_act = hov_card_act;
        self.sb_hovered = sb_hov;
        changed
    }

    #[allow(clippy::too_many_arguments)]
    pub fn on_button_press(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        text: &mut TextEngine,
        icons: &mut IconLoader,
        pkeys: &PhysicalKeys,
        light: bool,
        accent: Rgb,
        px: i32,
        py: i32,
        root_x: i32,
        root_y: i32,
        button: u8,
    ) -> (bool, ListAction) {
        if button == 4 || button == 5 {
            let (_, _, _, lh) = self.list_rect();
            let total_h = (self.filtered.len() as i32) * self.row_height();
            let max_s = (total_h - lh).max(0);
            let step = self.s(48);
            let ns = if button == 4 {
                (self.scroll_y - step).max(0)
            } else {
                (self.scroll_y + step).min(max_s)
            };
            if ns != self.scroll_y {
                self.scroll_y = ns;
                return (true, ListAction::None);
            }
            return (false, ListAction::None);
        }

        let in_r = |r: (i32, i32, i32, i32)| {
            px >= r.0 && px < r.0 + r.2 && py >= r.1 && py < r.1 + r.3
        };

        if button == 3 {
            if let Some(idx) = self.row_at(px, py) {
                let nid = self.filtered[idx].id.clone();
                self.selected_id = Some(nid.clone());
                let items = if self.tab == 1 {
                    vec![
                        MenuItem::action("restore", i18n::tr("Restore")),
                        MenuItem::action("forget", i18n::tr("Delete for good…")).with_danger(),
                    ]
                } else {
                    vec![
                        MenuItem::action("open", i18n::tr("Open note")),
                        MenuItem::Separator,
                        MenuItem::action("copy_note", i18n::tr("Copy note")).with_shortcut("Ctrl+Shift+C"),
                        MenuItem::action("copy_note_rich", i18n::tr("Copy note with formatting")),
                        MenuItem::action("duplicate", i18n::tr("Duplicate note")),
                        MenuItem::Separator,
                        MenuItem::action("delete", i18n::tr("Delete note")).with_danger(),
                    ]
                };
                let _ = (pkeys, accent);
                let depth = conn.setup().roots[screen_num].root_depth;
                let mut on_expose = || {
                    let _ = self.surf.present(conn, self.win, self.gc, depth);
                    let _ = conn.flush();
                };
                if let Some(picked) = context_menu::show_context_menu_with_expose(
                    conn,
                    screen_num,
                    text,
                    icons,
                    &items,
                    root_x,
                    root_y,
                    self.scale,
                    None,
                    Some(light),
                    Some(&mut on_expose),
                ) {
                    let act = match picked.as_str() {
                        "open" => ListAction::OpenNote(nid),
                        "copy_note" => ListAction::CopyNote(nid, false),
                        "copy_note_rich" => ListAction::CopyNote(nid, true),
                        "duplicate" => ListAction::DuplicateNote(nid),
                        "delete" => ListAction::DeleteNotes(vec![nid]),
                        "restore" => ListAction::RestoreNotes(vec![nid]),
                        "forget" => ListAction::ForgetNotes(vec![nid]),
                        _ => ListAction::None,
                    };
                    return (true, act);
                }
                return (true, ListAction::None);
            }
            return (false, ListAction::None);
        }

        if button != 1 {
            return (false, ListAction::None);
        }

        if in_r(self.new_btn_rect()) {
            return (false, ListAction::NewNote);
        }
        self.search_all_selected = false;
        if !self.search.is_empty() && in_r(self.search_clear_rect()) {
            self.search.clear();
            self.search_focused = true;
            self.hovered_clear = false;
            self.refilter();
            return (true, ListAction::None);
        }
        if in_r(self.search_rect()) {
            self.search_focused = true;
            self.caret_visible = true;
            self.last_blink = Instant::now();
            return (true, ListAction::None);
        }
        for i in 0..2 {
            if in_r(self.tab_rect(i)) {
                self.search_focused = false;
                if self.tab != i {
                    self.tab = i;
                    self.scroll_y = 0;
                    self.hovered_card_act = None;
                    self.refilter();
                }
                return (true, ListAction::None);
            }
        }
        if let Some(sb) = self.vscrollbar() {
            if let Some((grab, jumped)) = sb.on_press(px, py) {
                self.sb_drag_grab = Some(grab);
                self.sb_hovered = true;
                if let Some(ns) = jumped {
                    self.scroll_y = ns;
                }
                return (true, ListAction::None);
            }
        }
        if let Some(idx) = self.row_at(px, py) {
            self.search_focused = false;
            let nid = self.filtered[idx].id.clone();
            self.selected_id = Some(nid.clone());

            // Check quick hover action pills first
            let (pri_r, del_r) = self.card_action_rects(idx);
            if in_r(pri_r) {
                let act = if self.tab == 1 {
                    ListAction::RestoreNotes(vec![nid])
                } else {
                    ListAction::OpenNote(nid)
                };
                return (true, act);
            }
            if in_r(del_r) {
                let act = if self.tab == 1 {
                    ListAction::ForgetNotes(vec![nid])
                } else {
                    ListAction::DeleteNotes(vec![nid])
                };
                return (true, act);
            }

            let now = Instant::now();
            let is_dbl = self.last_click_row == Some(idx)
                && self
                    .last_click_at
                    .is_some_and(|t| now.duration_since(t) < Duration::from_millis(400));
            self.last_click_at = Some(now);
            self.last_click_row = Some(idx);
            if is_dbl {
                self.last_click_row = None;
                let act = if self.tab == 1 {
                    ListAction::RestoreNotes(vec![nid])
                } else {
                    ListAction::OpenNote(nid)
                };
                return (true, act);
            }
            return (true, ListAction::None);
        }
        (false, ListAction::None)
    }

    pub fn on_key_press(
        &mut self,
        pkeys: &PhysicalKeys,
        tkeys: &x11_util::TextKeys,
        keycode: u8,
        state: KeyButMask,
    ) -> (bool, ListAction) {
        let ctrl = state.contains(KeyButMask::CONTROL);
        let alt = state.contains(KeyButMask::MOD1);
        let sym = pkeys.group0_keysym(keycode);

        if sym == XK_F1 {
            return (false, ListAction::ShowAbout);
        }
        if sym == XK_ESCAPE {
            return (false, ListAction::CloseSelf);
        }
        if ctrl && !alt {
            let lower = if (b'A' as u32..=b'Z' as u32).contains(&sym) {
                sym + 32
            } else {
                sym
            };
            match lower {
                0x6e => return (false, ListAction::NewNote), // Ctrl+N
                0x66 => {
                    self.search_focused = true;
                    self.caret_visible = true;
                    self.last_blink = Instant::now();
                    return (true, ListAction::None);
                }
                0x61 if self.search_focused => {
                    // Ctrl+A: select the whole query (was a silent no-op).
                    let changed = search_select_all(&self.search, &mut self.search_all_selected);
                    return (changed, ListAction::None);
                }
                _ => {}
            }
        }

        if sym == XK_UP || sym == XK_DOWN {
            if !self.filtered.is_empty() {
                self.search_focused = false;
                let cur = self
                    .selected_id
                    .as_deref()
                    .and_then(|id| self.filtered.iter().position(|n| n.id == id));
                let next = match (cur, sym == XK_UP) {
                    (None, _) => 0,
                    (Some(i), true) => i.saturating_sub(1),
                    (Some(i), false) => (i + 1).min(self.filtered.len() - 1),
                };
                self.selected_id = Some(self.filtered[next].id.clone());
                return (true, ListAction::None);
            }
            return (false, ListAction::None);
        }

        if sym == XK_RETURN {
            if let Some(ref sid) = self.selected_id {
                let act = if self.tab == 1 {
                    ListAction::RestoreNotes(vec![sid.clone()])
                } else {
                    ListAction::OpenNote(sid.clone())
                };
                return (false, act);
            }
            if let Some(first) = self.filtered.first() {
                let act = if self.tab == 1 {
                    ListAction::RestoreNotes(vec![first.id.clone()])
                } else {
                    ListAction::OpenNote(first.id.clone())
                };
                return (false, act);
            }
            return (false, ListAction::None);
        }

        if sym == XK_DELETE && !self.search_focused {
            if let Some(ref sid) = self.selected_id {
                let act = if self.tab == 1 {
                    ListAction::ForgetNotes(vec![sid.clone()])
                } else {
                    ListAction::DeleteNotes(vec![sid.clone()])
                };
                return (false, act);
            }
        }

        if self.search_focused {
            if sym == XK_BACKSPACE || (sym == XK_DELETE && self.search_all_selected) {
                if search_backspace(&mut self.search, &mut self.search_all_selected) {
                    self.refilter();
                    return (true, ListAction::None);
                }
                return (false, ListAction::None);
            }
            if !ctrl && !alt {
                if let Some(ch) = tkeys.char_for(keycode, state) {
                    search_insert(&mut self.search, &mut self.search_all_selected, ch);
                    self.refilter();
                    return (true, ListAction::None);
                }
            }
            if self.search_all_selected && !ctrl && !is_modifier_keysym(sym) {
                // Any other key (arrows, Home, End …) drops the selection.
                self.search_all_selected = false;
                return (true, ListAction::None);
            }
        }

        (false, ListAction::None)
    }

    /// Next caret blink of the focused search box, or `None` when the list is idle.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.search_focused
            .then(|| self.last_blink + Duration::from_millis(crate::note_win::CARET_BLINK_MS))
    }

    pub fn tick_blink(&mut self) -> bool {
        if self.search_focused && self.last_blink.elapsed() >= Duration::from_millis(crate::note_win::CARET_BLINK_MS) {
            self.caret_visible = !self.caret_visible;
            self.last_blink = Instant::now();
            return true;
        }
        false
    }

    pub fn status_json(&self) -> serde_json::Value {
        serde_json::json!({
            "visible": self.visible,
            "tab": if self.tab == 1 { "deleted" } else { "notes" },
            "rows": self.filtered.len(),
            "search": self.search,
            "unreadable": self.bad_files.len(),
        })
    }

    pub fn save_geometry(&self, conn: &RustConnection, root: Window, atoms: &X11Atoms) {
        if let Some(g) = x11_util::outer_geometry(conn, self.win, root, atoms) {
            store::save_list_geometry(g);
        } else {
            store::save_list_geometry([self.x, self.y, self.w, self.h]);
        }
    }

    pub fn destroy(mut self, conn: &RustConnection, cursors: &mut HiDpiCursors) {
        cursors.forget_window(self.win);
        self.surf.release(conn);
        let _ = conn.free_gc(self.gc);
        let _ = conn.destroy_window(self.win);
    }
}

fn elide_text(
    text: &mut TextEngine,
    s: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    max_w: i32,
) -> String {
    if text.measure_width(s, logical_px, scale, role) <= max_w {
        return s.to_string();
    }
    let ell = "…";
    let ell_w = text.measure_width(ell, logical_px, scale, role);
    let budget = (max_w - ell_w).max(0);
    let mut out = String::new();
    for ch in s.chars() {
        out.push(ch);
        if text.measure_width(&out, logical_px, scale, role) > budget {
            out.pop();
            break;
        }
    }
    out.push('…');
    out
}

/// Ctrl+A in the search box. Returns true when something became selected.
pub fn search_select_all(search: &str, all_selected: &mut bool) -> bool {
    let want = !search.is_empty();
    let changed = *all_selected != want;
    *all_selected = want;
    changed
}

/// BackSpace (or Delete over a selection) in the search box: a selected query is cleared at
/// once, otherwise the last character goes. Returns true when the query changed.
pub fn search_backspace(search: &mut String, all_selected: &mut bool) -> bool {
    if std::mem::take(all_selected) {
        let had = !search.is_empty();
        search.clear();
        return had;
    }
    search.pop().is_some()
}

/// A typed character in the search box: replaces a selected query, otherwise appends.
pub fn search_insert(search: &mut String, all_selected: &mut bool, ch: char) {
    if std::mem::take(all_selected) {
        search.clear();
    }
    search.push(ch);
}

/// Shift / Ctrl / Alt / Super / Caps / Num / ISO level keys: pressing them alone must not
/// drop a Ctrl+A selection (Ctrl is still held from the shortcut itself).
fn is_modifier_keysym(sym: u32) -> bool {
    (0xffe1..=0xffee).contains(&sym) || (0xfe01..=0xfe0f).contains(&sym) || sym == 0xff7f
}
