//! Frameless Sticky Note window styled with NFUA OS Modern Design Code
//! (`C6 — Titanium Neon` + Code C Plush Shapes).
//!
//! - Zero-flicker MIT-SHM rendering (`BackPixmap::NONE`, `NorthWestGravity`, `graphics_exposures(0)`)
//! - Exact outer geometry persistence via `WM_NORMAL_HINTS` + `translate_coordinates`
//! - Crisp `4 lpx` vivid note-colour top accent bar + minimal elevated header strip with pill icons
//!   (Colour Picker, `+` New Note, Pin / Always on Top, Notes List, `⋯` More, `×` Close)
//! - Generous writing canvas, smooth selection highlight, slim pill scrollbar, rounded pill format bar (`B I U S •`)
//! - Real glyph-width caret hit-testing, drag/double/triple-click selection, Undo/Redo, X11 CLIPBOARD, Ukrainian+Latin typing

use std::time::{Duration, Instant};

use nfua_common_rs::context_menu::{self, MenuItem, MenuMark};
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::modern_ui::{fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens};
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::shm_surface::{
    PhysicalKeys, ShmSurface, XK_DELETE, XK_DOWN, XK_END, XK_HOME, XK_LEFT, XK_RETURN, XK_RIGHT,
    XK_TAB, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    BackPixmap, ConfigureWindowAux, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask,
    Gravity, KeyButMask, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

use crate::doc::{NoteDoc, VisualLine};
use crate::popups;
use crate::store::{self, colour_display_name, NoteRecord, COLOURS, DISPLAY_NAME};
use crate::theme_look::{
    draw_close_icon, draw_colour_dot, draw_disc, draw_format_icon, draw_list_icon, draw_more_icon,
    draw_pin_icon, draw_plus_icon, draw_styled_run, note_palette, swatch_edge, Rgb,
};
use crate::x11_util::{self, ClipboardData, CursorKind, HiDpiCursors, X11Atoms};

pub const TEXT_SAVE_MS: u64 = 400;
pub const PLACE_SAVE_MS: u64 = 600;
const HINT_MS: u64 = 1500;
/// Caret blink half-period (shared by the notes and the list's search box).
pub const CARET_BLINK_MS: u64 = 530;
const XK_BACKSPACE: u32 = 0xff08;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_F1: u32 = 0xffbe;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteAction {
    None,
    NewNoteNear,
    DuplicateSelf,
    ShowList,
    CloseSelf,
    DeleteSelf,
    ShowAbout,
    Saved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StripBtn {
    Dot,
    Add,
    Pin,
    List,
    More,
    Close,
}

const ALL_STRIP_BTNS: [StripBtn; 6] = [
    StripBtn::Dot,
    StripBtn::Add,
    StripBtn::Pin,
    StripBtn::List,
    StripBtn::More,
    StripBtn::Close,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragMode {
    None,
    SelectText,
    MoveWindow { start_rx: i32, start_ry: i32, orig_x: i32, orig_y: i32 },
    ResizeWindow {
        edges: u8, // bit0=L, bit1=R, bit2=T, bit3=B
        start_rx: i32,
        start_ry: i32,
        orig_x: i32,
        orig_y: i32,
        orig_w: i32,
        orig_h: i32,
    },
    ScrollBar { grab_offset: i32 },
    /// Button held on the header or a resize edge with a window manager present: the WM
    /// move / resize starts only once the pointer really moves (see `maybe_start_wm_drag`).
    /// Starting it on the press itself left the note glued to the pointer after a quick
    /// click or a touchpad tap (the release had already happened when the WM grabbed).
    PendingWm { dir: u32, start_rx: i32, start_ry: i32 },
}

/// Pointer travel (physical px at 1x, scaled by the caller) before a held header / edge press
/// becomes a window-manager move / resize.
pub const WM_DRAG_THRESHOLD: i32 = 4;

/// True when a `query_pointer` result lies inside a `w` x `h` window.
pub fn pointer_inside(same_screen: bool, px: i32, py: i32, w: i32, h: i32) -> bool {
    same_screen && px >= 0 && py >= 0 && px < w && py < h
}

/// True once the pointer has left the `threshold` box around the press point.
pub fn drag_threshold_passed(start: (i32, i32), cur: (i32, i32), threshold: i32) -> bool {
    (cur.0 - start.0).abs() > threshold || (cur.1 - start.1).abs() > threshold
}

pub struct NoteWindow {
    pub win: Window,
    pub gc: u32,
    pub surf: ShmSurface,
    pub note: NoteRecord,
    pub doc: NoteDoc,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub scale: f32,
    pub focused: bool,
    pub painted: bool,
    pub dirty: bool,
    pub last_error: String,
    pub text_save_at: Option<Instant>,
    pub place_save_at: Option<Instant>,
    pub hint_text: Option<String>,
    pub hint_until: Option<Instant>,
    pub scroll_y: i32,
    pub content_h: i32,
    pub lines: Vec<VisualLine>,
    pub caret_visible: bool,
    pub last_blink: Instant,
    hov_strip: Option<StripBtn>,
    pressed_strip: Option<StripBtn>,
    hov_fmt: Option<&'static str>,
    sb_hovered: bool,
    drag: DragMode,
    last_click_at: Option<Instant>,
    last_click_pos: (i32, i32),
    click_count: u8,
}

const FMT_KEYS: &[&str] = &["bold", "italic", "underline", "strike", "bullets"];

impl NoteWindow {
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        conn: &RustConnection,
        screen_num: usize,
        atoms: &X11Atoms,
        text: &mut TextEngine,
        scale: f32,
        light: bool,
        accent: Rgb,
        font_size: i32,
        mut note: NoteRecord,
        default_geom: [i32; 4],
    ) -> Result<Self, String> {
        let scr = &conn.setup().roots[screen_num];
        let s = |v: i32| ((v as f32) * scale).round() as i32;
        let min_w = s(160);
        let min_h = s(120);

        let [mut gx, mut gy, mut gw, mut gh] = note.geometry.unwrap_or(default_geom);
        gw = gw.max(min_w);
        gh = gh.max(min_h);
        // Keep inside workarea
        let wa = x11_util::workarea(conn, screen_num, atoms);
        gx = gx.clamp(wa[0], (wa[0] + wa[2] - gw).max(wa[0]));
        gy = gy.clamp(wa[1], (wa[1] + wa[3] - gh).max(wa[1]));
        note.geometry = Some([gx, gy, gw, gh]);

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

        x11_util::set_frameless(conn, win, atoms);
        x11_util::set_window_title(conn, win, atoms, i18n::tr(DISPLAY_NAME));
        x11_util::set_wm_class(conn, win, store::APP, store::APP);
        nfua_common_rs::window_icon::set_window_icon(conn, win, store::APP);
        x11_util::set_wm_protocols(conn, win, atoms);
        x11_util::set_normal_hints(conn, win, gx, gy, gw, gh, min_w, min_h);
        if note.on_top {
            x11_util::set_always_on_top(conn, scr.root, win, atoms, true, false);
        }

        let mut doc = NoteDoc::from_html_or_text(&note.html, &note.text);
        doc.clear_undo();

        let mut surf = ShmSurface::new(conn);
        surf.ensure_size(conn, gw as u32, gh as u32);

        let mut nw = Self {
            win,
            gc,
            surf,
            note,
            doc,
            x: gx,
            y: gy,
            w: gw,
            h: gh,
            scale,
            focused: true,
            painted: false,
            dirty: false,
            last_error: String::new(),
            text_save_at: None,
            place_save_at: None,
            hint_text: None,
            hint_until: None,
            scroll_y: 0,
            content_h: 0,
            lines: Vec::new(),
            caret_visible: true,
            last_blink: Instant::now(),
            hov_strip: None,
            pressed_strip: None,
            hov_fmt: None,
            sb_hovered: false,
            drag: DragMode::None,
            last_click_at: None,
            last_click_pos: (0, 0),
            click_count: 0,
        };

        // Paint initial frame BEFORE map_window -> zero flash, zero drift!
        nw.render(text, light, accent, font_size);
        let _ = conn.configure_window(
            win,
            &ConfigureWindowAux::new()
                .x(gx)
                .y(gy)
                .width(gw as u32)
                .height(gh as u32),
        );
        let _ = conn.map_window(win);
        let _ = nw.surf.present(conn, win, gc, scr.root_depth);
        let _ = conn.flush();
        nw.painted = true;
        Ok(nw)
    }

    pub fn s(&self, v: i32) -> i32 {
        ((v as f32) * self.scale).round() as i32
    }

    fn accent_bar_h(&self) -> i32 {
        self.s(4).max(3)
    }

    fn edge_pad(&self) -> i32 {
        self.s(4).max(3)
    }

    fn strip_rect(&self) -> (i32, i32, i32, i32) {
        let bdr = self.s(1).max(1);
        let ah = self.accent_bar_h();
        (bdr, ah, (self.w - 2 * bdr).max(1), self.s(34))
    }

    fn bar_rect(&self) -> (i32, i32, i32, i32) {
        let bdr = self.s(1).max(1);
        let bh = self.s(34);
        (bdr, (self.h - bdr - bh).max(bdr), (self.w - 2 * bdr).max(1), bh)
    }

    fn body_rect(&self) -> (i32, i32, i32, i32) {
        let (sx, sy, sw, sh) = self.strip_rect();
        let (_, by, _, _) = self.bar_rect();
        (sx, sy + sh, sw, (by - (sy + sh)).max(1))
    }

    fn vscrollbar(&self) -> Option<VScrollbar> {
        let (bx, by, bw, bh) = self.body_rect();
        let (_, _, _, th) = self.text_origin();
        if bh <= 20 {
            return None;
        }
        let sb_w = self.s(6).max(4);
        let sb_pad = self.s(4);
        let sb_x = bx + bw - sb_w - sb_pad;
        let track_y = by + sb_pad;
        let track_h = (bh - sb_pad * 2).max(16);
        let min_thumb = self.s(20).max(14);
        let min_hit_w = (14.0 * self.scale).round() as i32;
        VScrollbar::compute(
            sb_x,
            track_y,
            sb_w,
            track_h,
            th,
            self.content_h,
            self.scroll_y,
            min_thumb,
            min_hit_w,
        )
    }

    fn text_origin(&self) -> (i32, i32, i32, i32) {
        let (bx, by, bw, bh) = self.body_rect();
        let pad_x = self.s(14);
        let pad_top = self.s(10);
        let pad_bot = self.s(8);
        let inner_h = (bh - pad_top - pad_bot).max(16);
        let sb_reserve = if self.content_h > inner_h {
            self.s(12)
        } else {
            0
        };
        (
            bx + pad_x,
            by + pad_top,
            (bw - 2 * pad_x - sb_reserve).max(32),
            inner_h,
        )
    }

    fn strip_btn_rect(&self, btn: StripBtn) -> (i32, i32, i32, i32) {
        let (sx, sy, sw, sh) = self.strip_rect();
        let compact = self.w < self.s(220);
        let pad_x = if compact { self.s(4) } else { self.s(8) };
        let bsz = if compact { self.s(20) } else { self.s(24) };
        let gap = if compact { self.s(2) } else { self.s(4) };
        let by = sy + (sh - bsz) / 2;
        match btn {
            StripBtn::Dot => (sx + pad_x, by, bsz, bsz),
            StripBtn::Add => (sx + pad_x + bsz + gap, by, bsz, bsz),
            StripBtn::Close => (sx + sw - pad_x - bsz, by, bsz, bsz),
            StripBtn::More => (sx + sw - pad_x - 2 * bsz - gap, by, bsz, bsz),
            StripBtn::List => (sx + sw - pad_x - 3 * bsz - 2 * gap, by, bsz, bsz),
            StripBtn::Pin => (sx + sw - pad_x - 4 * bsz - 3 * gap, by, bsz, bsz),
        }
    }

    fn fmt_btn_rect(&self, idx: usize) -> (i32, i32, i32, i32) {
        let (bx, by, _, bh) = self.bar_rect();
        let compact = self.w < self.s(190);
        let pad_x = if compact { self.s(6) } else { self.s(10) };
        let bw = if compact { self.s(22) } else { self.s(26) };
        let bh_btn = if compact { self.s(22) } else { self.s(24) };
        let gap = if compact { self.s(2) } else { self.s(4) };
        (
            bx + pad_x + (idx as i32) * (bw + gap),
            by + (bh - bh_btn) / 2,
            bw,
            bh_btn,
        )
    }

    fn resize_edges_at(&self, px: i32, py: i32) -> u8 {
        let m = self.edge_pad() * 2;
        let mut ed = 0u8;
        if px <= m {
            ed |= 1; // Left
        } else if px >= self.w - m {
            ed |= 2; // Right
        }
        if py <= m {
            ed |= 4; // Top
        } else if py >= self.h - m {
            ed |= 8; // Bottom
        }
        // Bottom-right size grip corner
        let grip = self.s(14);
        if px >= self.w - grip && py >= self.h - grip {
            ed |= 2 | 8;
        }
        ed
    }

    pub fn render(&mut self, text: &mut TextEngine, light: bool, accent: Rgb, font_size: i32) {
        let pal = note_palette(&self.note.colour, light, accent);
        let w = self.w;
        let h = self.h;
        let bdr = self.s(1).max(1);
        let ah = self.accent_bar_h();

        // Full writing canvas background
        self.surf.fill_rect(0, 0, w, h, pal.body);

        // Crisp 4 lpx vivid note-colour top accent stripe
        self.surf.fill_rect(0, 0, w, ah, pal.strip);

        // Minimal elevated header strip + bottom hairline divider
        let (sx, sy, sw, sh) = self.strip_rect();
        self.surf.fill_rect(sx, sy, sw, sh, pal.header);
        self.surf.fill_rect(sx, sy + sh - bdr, sw, bdr, pal.sep);

        let icon_sz = self.s(14);
        let dot_sz = self.s(16);
        for btn in ALL_STRIP_BTNS {
            let (rx, ry, rw, rh) = self.strip_btn_rect(btn);
            let r_pill = ModernTokens::radius_px(pal.tok.r_pill, rw, rh, self.scale);
            let is_pressed = self.pressed_strip == Some(btn);
            let is_hov = self.hov_strip == Some(btn);

            let mut icon_col = if is_hov || is_pressed {
                pal.text
            } else {
                pal.icon
            };

            if btn == StripBtn::Close && (is_hov || is_pressed) {
                let bg = if is_pressed {
                    mix_rgb(pal.tok.danger, (0, 0, 0), 0.16)
                } else {
                    pal.tok.danger
                };
                fill_rounded_rect(&mut self.surf, rx, ry, rw, rh, r_pill, bg);
                icon_col = (255, 255, 255);
            } else if btn == StripBtn::Pin && self.note.on_top {
                let active_bg = if is_pressed {
                    mix_rgb(pal.header, pal.strip, if light { 0.34 } else { 0.36 })
                } else if is_hov {
                    mix_rgb(pal.header, pal.strip, if light { 0.30 } else { 0.32 })
                } else {
                    mix_rgb(pal.header, pal.strip, if light { 0.22 } else { 0.24 })
                };
                fill_rounded_rect(&mut self.surf, rx, ry, rw, rh, r_pill, active_bg);
                stroke_rounded_rect(&mut self.surf, rx, ry, rw, rh, r_pill, bdr, pal.strip);
                icon_col = if light { pal.text } else { pal.strip };
            } else if is_pressed {
                fill_rounded_rect(&mut self.surf, rx, ry, rw, rh, r_pill, pal.icon_press);
            } else if is_hov {
                fill_rounded_rect(&mut self.surf, rx, ry, rw, rh, r_pill, pal.icon_hover);
            }

            let ix = rx + (rw - icon_sz) / 2;
            let iy = ry + (rh - icon_sz) / 2;
            match btn {
                StripBtn::Dot => {
                    let dx = rx + (rw - dot_sz) / 2;
                    let dy = ry + (rh - dot_sz) / 2;
                    let ring = if is_hov || is_pressed {
                        if light {
                            pal.text
                        } else {
                            (255, 255, 255)
                        }
                    } else {
                        swatch_edge(&self.note.colour, light)
                    };
                    draw_colour_dot(&mut self.surf, dx, dy, dot_sz, pal.strip, ring);
                }
                StripBtn::Add => draw_plus_icon(&mut self.surf, ix, iy, icon_sz, icon_col),
                StripBtn::Pin => {
                    draw_pin_icon(&mut self.surf, ix, iy, icon_sz, self.note.on_top, icon_col);
                }
                StripBtn::List => draw_list_icon(&mut self.surf, ix, iy, icon_sz, icon_col),
                StripBtn::More => draw_more_icon(&mut self.surf, ix, iy, icon_sz, icon_col),
                StripBtn::Close => draw_close_icon(&mut self.surf, ix, iy, icon_sz, icon_col),
            }
        }

        // Optional "Copied" pill badge centered in the header drag zone
        if let Some(ref hint) = self.hint_text {
            let (pin_x, _, _, _) = self.strip_btn_rect(StripBtn::Pin);
            let (add_x, _, add_w, _) = self.strip_btn_rect(StripBtn::Add);
            let zone_l = add_x + add_w + self.s(6);
            let zone_r = pin_x - self.s(6);
            if zone_r > zone_l + self.s(20) {
                let (asc, desc, _) = text.line_metrics(10.5, self.scale, FontRole::UiRegular);
                let hw = text.measure_width(hint, 10.5, self.scale, FontRole::UiRegular);
                let badge_h = self.s(20);
                let pad_h = self.s(8);
                let badge_w = (hw + pad_h * 2).min(zone_r - zone_l);
                let bx_p = zone_l + ((zone_r - zone_l) - badge_w) / 2;
                let by_p = sy + (sh - badge_h) / 2;
                let r_b = ModernTokens::radius_px(pal.tok.r_pill, badge_w, badge_h, self.scale);
                fill_rounded_rect(&mut self.surf, bx_p, by_p, badge_w, badge_h, r_b, pal.tool_on);
                stroke_rounded_rect(
                    &mut self.surf,
                    bx_p,
                    by_p,
                    badge_w,
                    badge_h,
                    r_b,
                    bdr,
                    pal.sep,
                );
                let tx_h = bx_p + (badge_w - hw.min((badge_w - self.s(6)).max(0))) / 2;
                let ty_h = by_p + (badge_h + asc - desc) / 2;
                let max_hx = bx_p + badge_w - self.s(3);
                self.surf.draw_text(
                    text,
                    tx_h,
                    ty_h,
                    max_hx,
                    hint,
                    10.5,
                    self.scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
        }

        // Body rich text layout & render
        let font_px = font_size.clamp(9, 28) as f32;
        let (tx, ty, tw, th) = self.text_origin();
        let (lines, total_h) = self.doc.layout(text, font_px, self.scale, tw);
        self.lines = lines;
        self.content_h = total_h;
        let max_scroll = (self.content_h - th).max(0);
        self.scroll_y = self.scroll_y.clamp(0, max_scroll);

        let (_bx, by, _bw, bh) = self.body_rect();
        let (asc, _, _) = text.line_metrics(font_px, self.scale, FontRole::UiRegular);
        let clip_top = by;
        let clip_bot = by + bh;

        if self.doc.is_empty() && !self.doc.paras[0].bullet {
            let py = ty + asc;
            if py < clip_bot {
                self.surf.draw_text(
                    text,
                    tx,
                    py,
                    tx + tw,
                    i18n::tr("Take a note…"),
                    font_px,
                    self.scale,
                    FontRole::UiRegular,
                    pal.dim,
                );
            }
        } else {
            let sel = self.doc.selection_range();
            let sel_r = self.s(3);
            let bullet_col = mix_rgb(pal.text, pal.strip, 0.45);
            for l in &self.lines {
                let ly = ty + l.y_px - self.scroll_y;
                if ly + l.height_px <= clip_top || ly >= clip_bot {
                    continue;
                }
                let baseline = ly + asc;
                // Smooth rounded selection highlight on this line
                if let Some((sa, sb)) = sel {
                    let s0 = sa.max(l.flat_start);
                    let s1 = sb.min(l.flat_end);
                    if s0 < s1 {
                        let i0 = (s0 - l.flat_start).min(l.x_offsets.len().saturating_sub(1));
                        let i1 = (s1 - l.flat_start).min(l.x_offsets.len().saturating_sub(1));
                        let rx = tx + l.indent_px + l.x_offsets[i0];
                        let rw = (l.x_offsets[i1] - l.x_offsets[i0]).max(self.s(2));
                        let fy = ly.max(clip_top);
                        let fh = (ly + l.height_px).min(clip_bot) - fy;
                        if fh > 0 {
                            fill_rounded_rect(&mut self.surf, rx, fy, rw, fh, sel_r, pal.sel_bg);
                        }
                    }
                }
                // Bullet dot
                if l.bullet_first {
                    let dot_x = (tx + self.s(7)) as f32;
                    let dot_y = (ly + l.height_px / 2) as f32;
                    let dot_r = (2.3 * self.scale).max(1.5);
                    if (dot_y as i32) >= clip_top && (dot_y as i32) < clip_bot {
                        draw_disc(&mut self.surf, dot_x, dot_y, dot_r, bullet_col);
                    }
                }
                // Render runs grouped by (CharFmt, selected)
                let p = &self.doc.paras[l.para_idx];
                let mut col = l.start_col;
                while col < l.end_col {
                    let fmt = p.chars[col].fmt;
                    let flat_i = l.flat_start + (col - l.start_col);
                    let in_sel = sel.is_some_and(|(a, b)| flat_i >= a && flat_i < b);
                    let run_start = col;
                    while col < l.end_col {
                        let f_now = l.flat_start + (col - l.start_col);
                        let sel_now = sel.is_some_and(|(a, b)| f_now >= a && f_now < b);
                        if p.chars[col].fmt != fmt || sel_now != in_sel {
                            break;
                        }
                        col += 1;
                    }
                    let run_str: String = p.chars[run_start..col]
                        .iter()
                        .map(|sc| {
                            if sc.ch == '\t' {
                                "    ".to_string()
                            } else {
                                sc.ch.to_string()
                            }
                        })
                        .collect();
                    let rel_i = run_start - l.start_col;
                    let rx = tx + l.indent_px + l.x_offsets[rel_i];
                    let fg = if in_sel { pal.sel_ink } else { pal.text };
                    if baseline - asc >= clip_top - 4 && baseline <= clip_bot + 4 {
                        let max_run_x = tx + tw + self.s(4);
                        draw_styled_run(
                            &mut self.surf,
                            text,
                            rx,
                            baseline,
                            max_run_x,
                            &run_str,
                            font_px,
                            self.scale,
                            fmt.bold,
                            fmt.italic,
                            fmt.underline,
                            fmt.strike,
                            fg,
                        );
                    }
                }
            }
        }

        // Crisp Caret
        if self.focused && self.caret_visible {
            let (_, cx, cy, ch) = NoteDoc::caret_xy(&self.lines, self.doc.caret);
            let draw_x = tx + cx;
            let draw_y = (ty + cy - self.scroll_y).max(clip_top);
            let draw_bot = (ty + cy - self.scroll_y + ch).min(clip_bot);
            if draw_bot > draw_y {
                let cw = self.s(2).max(1);
                let caret_col = mix_rgb(pal.text, pal.strip, 0.28);
                self.surf
                    .fill_rect(draw_x, draw_y, cw, draw_bot - draw_y, caret_col);
            }
        }

        // Slim pill vertical scrollbar if content overflows
        if let Some(sb) = self.vscrollbar() {
            let active = matches!(self.drag, DragMode::ScrollBar { .. });
            let sb_col = if active {
                pal.strip
            } else if self.sb_hovered {
                mix_rgb(pal.scroll_thumb, pal.strip, 0.5)
            } else {
                pal.scroll_thumb
            };
            if active || self.sb_hovered {
                let track_col = mix_rgb(pal.body, pal.scroll_thumb, 0.22);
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

        // Bottom formatting utility bar (repaints cleanly over any body overflow)
        let (bar_x, bar_y, bar_w, bar_h) = self.bar_rect();
        self.surf.fill_rect(bar_x, bar_y, bar_w, bar_h, pal.bar_bg);
        self.surf.fill_rect(bar_x, bar_y, bar_w, bdr, pal.sep);

        let active_fmt = [
            self.doc.typing_fmt.bold,
            self.doc.typing_fmt.italic,
            self.doc.typing_fmt.underline,
            self.doc.typing_fmt.strike,
            self.doc.current_bullet(),
        ];
        let fmt_icon_sz = self.s(15);
        for (i, &key) in FMT_KEYS.iter().enumerate() {
            let (rx, ry, rw, rh) = self.fmt_btn_rect(i);
            let r_btn = ModernTokens::radius_px(pal.tok.r_pill, rw, rh, self.scale);
            let is_on = active_fmt[i];
            let is_hov = self.hov_fmt == Some(key);
            if is_on {
                fill_rounded_rect(&mut self.surf, rx, ry, rw, rh, r_btn, pal.tool_on);
                stroke_rounded_rect(&mut self.surf, rx, ry, rw, rh, r_btn, bdr, pal.strip);
            } else if is_hov {
                fill_rounded_rect(&mut self.surf, rx, ry, rw, rh, r_btn, pal.tool_hover);
            }
            let fg = if is_on {
                pal.tool_on_ink
            } else if is_hov {
                pal.text
            } else {
                pal.icon
            };
            let ix = rx + (rw - fmt_icon_sz) / 2;
            let iy = ry + (rh - fmt_icon_sz) / 2;
            draw_format_icon(&mut self.surf, text, key, (ix, iy), fmt_icon_sz, self.scale, fg);
        }

        // Subtle 3-dot resize corner grip in bottom-right
        let grip_col = mix_rgb(pal.bar_bg, pal.dim, 0.55);
        let grip_r = (1.1 * self.scale).max(1.0);
        let gx = w - self.s(6);
        let gy = h - self.s(6);
        let gstep = self.s(4);
        draw_disc(&mut self.surf, gx as f32, gy as f32, grip_r, grip_col);
        draw_disc(&mut self.surf, (gx - gstep) as f32, gy as f32, grip_r, grip_col);
        draw_disc(&mut self.surf, gx as f32, (gy - gstep) as f32, grip_r, grip_col);

        // Crisp 1px outer frame around left, right, and bottom edges (keeping the 4 lpx top accent bar flush)
        self.surf.fill_rect(0, ah, bdr, (h - ah).max(0), pal.edge);
        self.surf.fill_rect(w - bdr, ah, bdr, (h - ah).max(0), pal.edge);
        self.surf.fill_rect(0, h - bdr, w, bdr, pal.edge);
    }

    pub fn present(&mut self, conn: &RustConnection, depth: u8) {
        let _ = self.surf.present(conn, self.win, self.gc, depth);
        self.painted = true;
    }

    pub fn ensure_caret_visible(&mut self) {
        let (_, _, _, th) = self.text_origin();
        let (_, _, cy, ch) = NoteDoc::caret_xy(&self.lines, self.doc.caret);
        if cy < self.scroll_y {
            self.scroll_y = cy;
        } else if cy + ch > self.scroll_y + th {
            self.scroll_y = (cy + ch - th).max(0);
        }
    }

    pub fn mark_text_dirty(&mut self) {
        self.dirty = true;
        self.text_save_at = Some(Instant::now() + Duration::from_millis(TEXT_SAVE_MS));
        self.caret_visible = true;
        self.last_blink = Instant::now();
    }

    pub fn mark_place_dirty(&mut self) {
        self.dirty = true;
        self.place_save_at = Some(Instant::now() + Duration::from_millis(PLACE_SAVE_MS));
    }

    pub fn snapshot(&self, conn: &RustConnection, root: Window, atoms: &X11Atoms) -> NoteRecord {
        let mut d = self.note.clone();
        let plain = self.doc.to_plain_text();
        d.html = if plain.is_empty() {
            String::new()
        } else {
            self.doc.to_html()
        };
        d.text = plain;
        let geom = x11_util::outer_geometry(conn, self.win, root, atoms)
            .unwrap_or([self.x, self.y, self.w, self.h]);
        d.geometry = Some(geom);
        d
    }

    pub fn flush(
        &mut self,
        conn: &RustConnection,
        root: Window,
        atoms: &X11Atoms,
        force: bool,
        bypass_gate: bool,
    ) -> bool {
        self.text_save_at = None;
        self.place_save_at = None;
        if !(self.dirty || force) {
            return true;
        }
        let mut d = self.snapshot(conn, root, atoms);
        if d.text != self.note.text || d.html != self.note.html {
            d.modified = store::now_unix();
        }
        match store::save_note(&mut d, bypass_gate) {
            Ok(()) => {
                self.note = d;
                self.dirty = false;
                self.last_error.clear();
                true
            }
            Err(e) => {
                self.last_error = e;
                false
            }
        }
    }

    pub fn set_colour(
        &mut self,
        conn: &RustConnection,
        root: Window,
        atoms: &X11Atoms,
        colour: &str,
        bypass_gate: bool,
    ) {
        if !store::is_valid_colour(colour) {
            return;
        }
        self.note.colour = colour.to_string();
        self.dirty = true;
        let _ = self.flush(conn, root, atoms, true, bypass_gate);
    }

    pub fn set_on_top(
        &mut self,
        conn: &RustConnection,
        root: Window,
        atoms: &X11Atoms,
        on: bool,
        bypass_gate: bool,
    ) {
        self.note.on_top = on;
        x11_util::set_always_on_top(conn, root, self.win, atoms, on, true);
        self.dirty = true;
        let _ = self.flush(conn, root, atoms, true, bypass_gate);
    }

    /// Ctrl+C / Ctrl+X / menu Copy, Cut: the selection as plain text plus its formatting as
    /// HTML (a paste back into a note keeps bold / italic / underline / strike / bullets;
    /// Ctrl+Shift+V still pastes plain). False when nothing is selected.
    fn copy_selection(
        &mut self,
        conn: &RustConnection,
        atoms: &X11Atoms,
        clip: &mut ClipboardData,
    ) -> bool {
        let sel = self.doc.selected_text();
        if sel.is_empty() {
            return false;
        }
        clip.text = sel;
        clip.html = self.doc.selected_html();
        x11_util::claim_clipboard(conn, self.win, atoms);
        true
    }

    pub fn copy_note(
        &mut self,
        conn: &RustConnection,
        atoms: &X11Atoms,
        clip: &mut ClipboardData,
        rich: bool,
    ) -> bool {
        let plain = self.doc.to_plain_text();
        if plain.is_empty() {
            return false;
        }
        clip.text = plain;
        clip.html = if rich { Some(self.doc.to_html()) } else { None };
        x11_util::claim_clipboard(conn, self.win, atoms);
        self.hint_text = Some(
            i18n::tr(if rich {
                "Copied with formatting"
            } else {
                "Copied"
            })
            .to_owned(),
        );
        self.hint_until = Some(Instant::now() + Duration::from_millis(HINT_MS));
        true
    }

    pub fn on_configure(&mut self, conn: &RustConnection, x: i32, y: i32, w: i32, h: i32) -> bool {
        let changed_pos = x != self.x || y != self.y;
        let changed_size = w != self.w || h != self.h;
        self.x = x;
        self.y = y;
        if changed_size && w > 0 && h > 0 {
            self.w = w;
            self.h = h;
            self.surf.ensure_size(conn, w as u32, h as u32);
        }
        if changed_pos || changed_size {
            self.mark_place_dirty();
        }
        changed_size
    }

    pub fn update_hover_and_cursor(
        &mut self,
        conn: &RustConnection,
        cursors: &mut HiDpiCursors,
        px: i32,
        py: i32,
        root_x: i32,
        root_y: i32,
    ) -> bool {
        // Handle active software drag / resize / selection
        match self.drag {
            DragMode::SelectText => {
                let (tx, ty, _, _) = self.text_origin();
                let flat = NoteDoc::hit_test(&self.lines, px - tx, py - ty + self.scroll_y);
                if flat != self.doc.caret {
                    self.doc.move_caret(flat, true);
                    self.ensure_caret_visible();
                    return true;
                }
                return false;
            }
            DragMode::MoveWindow {
                start_rx,
                start_ry,
                orig_x,
                orig_y,
            } => {
                let nx = orig_x + (root_x - start_rx);
                let ny = orig_y + (root_y - start_ry);
                if nx != self.x || ny != self.y {
                    self.x = nx;
                    self.y = ny;
                    let _ = conn.configure_window(
                        self.win,
                        &ConfigureWindowAux::new().x(nx).y(ny),
                    );
                    let _ = conn.flush();
                    self.mark_place_dirty();
                }
                return false;
            }
            DragMode::ResizeWindow {
                edges,
                start_rx,
                start_ry,
                orig_x,
                orig_y,
                orig_w,
                orig_h,
            } => {
                let dx = root_x - start_rx;
                let dy = root_y - start_ry;
                let min_w = self.s(160);
                let min_h = self.s(120);
                let mut nx = orig_x;
                let mut ny = orig_y;
                let mut nw = orig_w;
                let mut nh = orig_h;
                if edges & 1 != 0 {
                    nw = (orig_w - dx).max(min_w);
                    nx = orig_x + (orig_w - nw);
                } else if edges & 2 != 0 {
                    nw = (orig_w + dx).max(min_w);
                }
                if edges & 4 != 0 {
                    nh = (orig_h - dy).max(min_h);
                    ny = orig_y + (orig_h - nh);
                } else if edges & 8 != 0 {
                    nh = (orig_h + dy).max(min_h);
                }
                if nx != self.x || ny != self.y || nw != self.w || nh != self.h {
                    self.x = nx;
                    self.y = ny;
                    self.w = nw;
                    self.h = nh;
                    self.surf.ensure_size(conn, nw as u32, nh as u32);
                    let _ = conn.configure_window(
                        self.win,
                        &ConfigureWindowAux::new()
                            .x(nx)
                            .y(ny)
                            .width(nw as u32)
                            .height(nh as u32),
                    );
                    let _ = conn.flush();
                    self.mark_place_dirty();
                    return true;
                }
                return false;
            }
            DragMode::ScrollBar { grab_offset } => {
                if let Some(sb) = self.vscrollbar() {
                    let ns = sb.drag_scroll(py, grab_offset);
                    if ns != self.scroll_y {
                        self.scroll_y = ns;
                        return true;
                    }
                }
                return false;
            }
            DragMode::PendingWm { .. } => return false,
            DragMode::None => {}
        }

        // Hover hit-test & HiDPI Xcursor updates
        let in_r = |r: (i32, i32, i32, i32)| px >= r.0 && px < r.0 + r.2 && py >= r.1 && py < r.1 + r.3;
        let mut new_strip = None;
        for btn in ALL_STRIP_BTNS {
            if in_r(self.strip_btn_rect(btn)) {
                new_strip = Some(btn);
                break;
            }
        }
        let mut new_fmt = None;
        for (i, &k) in FMT_KEYS.iter().enumerate() {
            if in_r(self.fmt_btn_rect(i)) {
                new_fmt = Some(k);
                break;
            }
        }

        let sb_hov = self.vscrollbar().is_some_and(|sb| sb.hit_track(px, py));
        let ed = if new_strip.is_none() && new_fmt.is_none() && !sb_hov {
            self.resize_edges_at(px, py)
        } else {
            0
        };
        let ckind = if ed != 0 {
            match ed {
                1 | 2 => CursorKind::ResizeH,
                4 | 8 => CursorKind::ResizeV,
                5 | 10 => CursorKind::ResizeDiagNWSE, // L+T or R+B
                6 | 9 => CursorKind::ResizeDiagNESW,  // R+T or L+B
                _ => CursorKind::Default,
            }
        } else if sb_hov {
            CursorKind::Default
        } else if in_r(self.body_rect()) {
            CursorKind::IBeam
        } else {
            CursorKind::Default
        };
        cursors.set(conn, self.win, ckind);

        let changed =
            new_strip != self.hov_strip || new_fmt != self.hov_fmt || sb_hov != self.sb_hovered;
        self.hov_strip = new_strip;
        self.hov_fmt = new_fmt;
        self.sb_hovered = sb_hov;
        changed
    }

    /// Re-reads the pointer after a blocking popup (colour picker, menus, confirm dialogs).
    /// The popup's own event loop swallows this window's Leave / Motion events, so without this
    /// the button that opened it stayed painted as hovered after the popup closed.
    pub fn resync_hover(&mut self, conn: &RustConnection, cursors: &mut HiDpiCursors) -> bool {
        if !matches!(self.drag, DragMode::None) {
            return false;
        }
        let Some(q) = conn.query_pointer(self.win).ok().and_then(|c| c.reply().ok()) else {
            return false;
        };
        let (px, py) = (q.win_x as i32, q.win_y as i32);
        if !pointer_inside(q.same_screen, px, py, self.w, self.h) {
            return self.on_leave();
        }
        self.update_hover_and_cursor(conn, cursors, px, py, q.root_x as i32, q.root_y as i32)
    }

    pub fn on_leave(&mut self) -> bool {
        let changed = self.hov_strip.is_some() || self.hov_fmt.is_some() || self.sb_hovered;
        self.hov_strip = None;
        self.hov_fmt = None;
        self.sb_hovered = false;
        changed
    }

    #[allow(clippy::too_many_arguments)]
    pub fn on_button_press(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        atoms: &X11Atoms,
        text: &mut TextEngine,
        icons: &mut IconLoader,
        pkeys: &PhysicalKeys,
        light: bool,
        accent: Rgb,
        clip: &mut ClipboardData,
        bypass_gate: bool,
        px: i32,
        py: i32,
        root_x: i32,
        root_y: i32,
        button: u8,
        state: KeyButMask,
    ) -> (bool, NoteAction) {
        let root = conn.setup().roots[screen_num].root;
        // Mouse wheel scroll (Button4 up, Button5 down)
        if button == 4 || button == 5 {
            let (_, _, _, th) = self.text_origin();
            let max_s = (self.content_h - th).max(0);
            let step = self.s(36);
            let ns = if button == 4 {
                (self.scroll_y - step).max(0)
            } else {
                (self.scroll_y + step).min(max_s)
            };
            if ns != self.scroll_y {
                self.scroll_y = ns;
                return (true, NoteAction::None);
            }
            return (false, NoteAction::None);
        }

        let in_r = |r: (i32, i32, i32, i32)| px >= r.0 && px < r.0 + r.2 && py >= r.1 && py < r.1 + r.3;

        // Right-click context menu
        if button == 3 {
            let is_text = in_r(self.body_rect());
            let act = self.show_context_menu(
                conn,
                screen_num,
                atoms,
                text,
                icons,
                pkeys,
                light,
                accent,
                clip,
                bypass_gate,
                root_x,
                root_y,
                is_text,
            );
            return (true, act);
        }

        if button != 1 {
            return (false, NoteAction::None);
        }

        // Strip buttons
        for btn in ALL_STRIP_BTNS {
            if in_r(self.strip_btn_rect(btn)) {
                self.pressed_strip = Some(btn);
                match btn {
                    StripBtn::Dot => {
                        let (bx, by, _, bh) = self.strip_btn_rect(btn);
                        let orig = x11_util::outer_geometry(conn, self.win, root, atoms)
                            .unwrap_or([self.x, self.y, self.w, self.h]);
                        if let Some(col) = popups::show_colour_popup(
                            conn,
                            screen_num,
                            text,
                            pkeys,
                            self.scale,
                            light,
                            accent,
                            &self.note.colour,
                            orig[0] + bx,
                            orig[1] + by + bh + self.s(4),
                        ) {
                            self.set_colour(conn, root, atoms, &col, bypass_gate);
                            self.pressed_strip = None;
                            return (true, NoteAction::Saved);
                        }
                        self.pressed_strip = None;
                        return (true, NoteAction::None);
                    }
                    StripBtn::Add => {
                        self.pressed_strip = None;
                        return (true, NoteAction::NewNoteNear);
                    }
                    StripBtn::Pin => {
                        self.set_on_top(conn, root, atoms, !self.note.on_top, bypass_gate);
                        self.pressed_strip = None;
                        return (true, NoteAction::Saved);
                    }
                    StripBtn::List => {
                        self.pressed_strip = None;
                        return (true, NoteAction::ShowList);
                    }
                    StripBtn::More => {
                        let (bx, by, _, bh) = self.strip_btn_rect(btn);
                        let orig = x11_util::outer_geometry(conn, self.win, root, atoms)
                            .unwrap_or([self.x, self.y, self.w, self.h]);
                        self.pressed_strip = None;
                        let act = self.show_context_menu(
                            conn,
                            screen_num,
                            atoms,
                            text,
                            icons,
                            pkeys,
                            light,
                            accent,
                            clip,
                            bypass_gate,
                            orig[0] + bx,
                            orig[1] + by + bh + self.s(2),
                            false,
                        );
                        return (true, act);
                    }
                    StripBtn::Close => {
                        // Arm on mousedown; close only fires on mouseup inside the Close button.
                        self.pressed_strip = Some(StripBtn::Close);
                        return (true, NoteAction::None);
                    }
                }
            }
        }

        // Format bar buttons
        for (i, &key) in FMT_KEYS.iter().enumerate() {
            if in_r(self.fmt_btn_rect(i)) {
                if self.doc.toggle_format(key) {
                    self.mark_text_dirty();
                }
                return (true, NoteAction::None);
            }
        }

        // Scrollbar thumb drag & track click-jump (takes precedence over inner right resize band)
        if let Some(sb) = self.vscrollbar() {
            if let Some((grab_offset, jumped)) = sb.on_press(px, py) {
                self.drag = DragMode::ScrollBar { grab_offset };
                self.sb_hovered = true;
                if let Some(ns) = jumped {
                    self.scroll_y = ns;
                }
                return (true, NoteAction::None);
            }
        }

        // Resize edges / bottom-right corner grip
        let ed = self.resize_edges_at(px, py);
        if ed != 0 {
            if x11_util::has_wm(conn, root) {
                let dir = match ed {
                    5 => 0,  // TOPLEFT
                    4 => 1,  // TOP
                    6 => 2,  // TOPRIGHT
                    2 => 3,  // RIGHT
                    10 => 4, // BOTTOMRIGHT
                    8 => 5,  // BOTTOM
                    9 => 6,  // BOTTOMLEFT
                    _ => 7,  // LEFT
                };
                self.drag = DragMode::PendingWm {
                    dir,
                    start_rx: root_x,
                    start_ry: root_y,
                };
            } else {
                self.drag = DragMode::ResizeWindow {
                    edges: ed,
                    start_rx: root_x,
                    start_ry: root_y,
                    orig_x: self.x,
                    orig_y: self.y,
                    orig_w: self.w,
                    orig_h: self.h,
                };
            }
            return (false, NoteAction::None);
        }

        // Top strip drag -> move window
        if in_r(self.strip_rect()) {
            if x11_util::has_wm(conn, root) {
                self.drag = DragMode::PendingWm {
                    dir: 8,
                    start_rx: root_x,
                    start_ry: root_y,
                };
            } else {
                self.drag = DragMode::MoveWindow {
                    start_rx: root_x,
                    start_ry: root_y,
                    orig_x: self.x,
                    orig_y: self.y,
                };
            }
            return (false, NoteAction::None);
        }

        // Text area click -> place caret / double-click word / triple-click paragraph / drag select
        if in_r(self.body_rect()) {
            let now = Instant::now();
            let same_spot = (px - self.last_click_pos.0).abs() <= self.s(6)
                && (py - self.last_click_pos.1).abs() <= self.s(6);
            if self
                .last_click_at
                .is_some_and(|t| now.duration_since(t) < Duration::from_millis(400))
                && same_spot
            {
                self.click_count = (self.click_count % 3) + 1;
            } else {
                self.click_count = 1;
            }
            self.last_click_at = Some(now);
            self.last_click_pos = (px, py);

            let (tx, ty, _, _) = self.text_origin();
            let flat = NoteDoc::hit_test(&self.lines, px - tx, py - ty + self.scroll_y);
            let shift = state.contains(KeyButMask::SHIFT);
            match self.click_count {
                2 => self.doc.select_word_at(flat),
                3 => self.doc.select_paragraph_at(flat),
                _ => {
                    self.doc.move_caret(flat, shift);
                    self.drag = DragMode::SelectText;
                }
            }
            self.caret_visible = true;
            self.last_blink = now;
            return (true, NoteAction::None);
        }

        (false, NoteAction::None)
    }

    /// Hands a held header / edge press over to the window manager once the pointer has moved
    /// past the drag threshold. Returns true when the WM move / resize was started.
    pub fn maybe_start_wm_drag(
        &mut self,
        conn: &RustConnection,
        root: Window,
        atoms: &X11Atoms,
        root_x: i32,
        root_y: i32,
    ) -> bool {
        let DragMode::PendingWm {
            dir,
            start_rx,
            start_ry,
        } = self.drag
        else {
            return false;
        };
        if !drag_threshold_passed(
            (start_rx, start_ry),
            (root_x, root_y),
            self.s(WM_DRAG_THRESHOLD),
        ) {
            return false;
        }
        self.drag = DragMode::None;
        // The press point keeps the grab offset exact: the WM catches up the threshold travel.
        x11_util::start_wm_moveresize(conn, root, self.win, atoms, (start_rx, start_ry), dir, 1);
        true
    }

    pub fn clear_pressed_strip(&mut self) -> bool {
        self.pressed_strip.take().is_some()
    }

    pub fn on_button_release(&mut self, px: i32, py: i32, button: u8) -> (bool, NoteAction) {
        let had_drag = !matches!(self.drag, DragMode::None);
        self.drag = DragMode::None;
        let armed = self.pressed_strip.take();
        if finish_strip_close_release(armed, button, self.strip_btn_rect(StripBtn::Close), px, py) {
            return (true, NoteAction::CloseSelf);
        }
        (had_drag || armed.is_some(), NoteAction::None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn on_key_press(
        &mut self,
        conn: &RustConnection,
        atoms: &X11Atoms,
        pkeys: &PhysicalKeys,
        tkeys: &x11_util::TextKeys,
        clip: &mut ClipboardData,
        keycode: u8,
        state: KeyButMask,
    ) -> (bool, NoteAction) {
        let ctrl = state.contains(KeyButMask::CONTROL);
        let shift = state.contains(KeyButMask::SHIFT);
        let alt = state.contains(KeyButMask::MOD1);
        let sym = pkeys.group0_keysym(keycode);

        if sym == XK_F1 {
            return (false, NoteAction::ShowAbout);
        }

        if ctrl && !alt {
            let lower = if (b'A' as u32..=b'Z' as u32).contains(&sym) {
                sym + 32
            } else {
                sym
            };
            match lower {
                0x62 => {
                    // Ctrl+B
                    if self.doc.toggle_format("bold") {
                        self.mark_text_dirty();
                    }
                    return (true, NoteAction::None);
                }
                0x69 => {
                    // Ctrl+I
                    if self.doc.toggle_format("italic") {
                        self.mark_text_dirty();
                    }
                    return (true, NoteAction::None);
                }
                0x75 => {
                    // Ctrl+U
                    if self.doc.toggle_format("underline") {
                        self.mark_text_dirty();
                    }
                    return (true, NoteAction::None);
                }
                0x74 => {
                    // Ctrl+T
                    if self.doc.toggle_format("strike") {
                        self.mark_text_dirty();
                    }
                    return (true, NoteAction::None);
                }
                0x6c if shift => {
                    // Ctrl+Shift+L
                    self.doc.toggle_format("bullets");
                    self.mark_text_dirty();
                    return (true, NoteAction::None);
                }
                0x6e => return (false, NoteAction::NewNoteNear), // Ctrl+N
                0x68 => return (false, NoteAction::ShowList),    // Ctrl+H
                0x64 => return (false, NoteAction::DeleteSelf),  // Ctrl+D
                0x77 => return (false, NoteAction::CloseSelf),   // Ctrl+W
                0x61 => {
                    // Ctrl+A
                    self.doc.select_all();
                    return (true, NoteAction::None);
                }
                0x63 if shift => {
                    // Ctrl+Shift+C: Copy entire note
                    self.copy_note(conn, atoms, clip, false);
                    return (true, NoteAction::None);
                }
                0x63 => {
                    // Ctrl+C: Copy selection
                    let _ = self.copy_selection(conn, atoms, clip);
                    return (false, NoteAction::None);
                }
                0x78 => {
                    // Ctrl+X: Cut selection
                    if self.copy_selection(conn, atoms, clip) {
                        self.doc.delete_selection();
                        self.mark_text_dirty();
                        self.ensure_caret_visible();
                        return (true, NoteAction::None);
                    }
                    return (false, NoteAction::None);
                }
                0x76 => {
                    // Ctrl+V (rich sanitized) / Ctrl+Shift+V (plain text)
                    let want_html = !shift;
                    if let Some((plain, html)) =
                        x11_util::read_clipboard(conn, self.win, atoms, clip, want_html)
                    {
                        if let Some(h) = html.filter(|s| !s.trim().is_empty()) {
                            self.doc.insert_sanitized_html(&h);
                        } else if !plain.is_empty() {
                            self.doc.insert_plain_text(&plain);
                        }
                        self.mark_text_dirty();
                        self.ensure_caret_visible();
                        return (true, NoteAction::None);
                    }
                    return (false, NoteAction::None);
                }
                0x7a if shift => {
                    // Ctrl+Shift+Z: Redo
                    if self.doc.redo() {
                        self.mark_text_dirty();
                        self.ensure_caret_visible();
                        return (true, NoteAction::None);
                    }
                    return (false, NoteAction::None);
                }
                0x7a => {
                    // Ctrl+Z: Undo
                    if self.doc.undo() {
                        self.mark_text_dirty();
                        self.ensure_caret_visible();
                        return (true, NoteAction::None);
                    }
                    return (false, NoteAction::None);
                }
                0x79 => {
                    // Ctrl+Y: Redo
                    if self.doc.redo() {
                        self.mark_text_dirty();
                        self.ensure_caret_visible();
                        return (true, NoteAction::None);
                    }
                    return (false, NoteAction::None);
                }
                _ => {}
            }
        }

        // Navigation & editing keys
        match sym {
            XK_LEFT => {
                let target = if ctrl {
                    self.doc.prev_word_boundary(self.doc.caret)
                } else {
                    self.doc.caret.saturating_sub(1)
                };
                self.doc.move_caret(target, shift);
                self.ensure_caret_visible();
                return (true, NoteAction::None);
            }
            XK_RIGHT => {
                let target = if ctrl {
                    self.doc.next_word_boundary(self.doc.caret)
                } else {
                    (self.doc.caret + 1).min(self.doc.total_len())
                };
                self.doc.move_caret(target, shift);
                self.ensure_caret_visible();
                return (true, NoteAction::None);
            }
            XK_UP => {
                let (li, cx, _, _) = NoteDoc::caret_xy(&self.lines, self.doc.caret);
                if li > 0 {
                    let prev = &self.lines[li - 1];
                    let target = NoteDoc::hit_test(&self.lines, cx, prev.y_px + prev.height_px / 2);
                    self.doc.move_caret(target, shift);
                } else {
                    self.doc.move_caret(0, shift);
                }
                self.ensure_caret_visible();
                return (true, NoteAction::None);
            }
            XK_DOWN => {
                let (li, cx, _, _) = NoteDoc::caret_xy(&self.lines, self.doc.caret);
                if li + 1 < self.lines.len() {
                    let next = &self.lines[li + 1];
                    let target = NoteDoc::hit_test(&self.lines, cx, next.y_px + next.height_px / 2);
                    self.doc.move_caret(target, shift);
                } else {
                    self.doc.move_caret(self.doc.total_len(), shift);
                }
                self.ensure_caret_visible();
                return (true, NoteAction::None);
            }
            XK_HOME => {
                let target = if ctrl {
                    0
                } else {
                    let (li, _, _, _) = NoteDoc::caret_xy(&self.lines, self.doc.caret);
                    self.lines.get(li).map(|l| l.flat_start).unwrap_or(0)
                };
                self.doc.move_caret(target, shift);
                self.ensure_caret_visible();
                return (true, NoteAction::None);
            }
            XK_END => {
                let target = if ctrl {
                    self.doc.total_len()
                } else {
                    let (li, _, _, _) = NoteDoc::caret_xy(&self.lines, self.doc.caret);
                    self.lines.get(li).map(|l| l.flat_end).unwrap_or(self.doc.total_len())
                };
                self.doc.move_caret(target, shift);
                self.ensure_caret_visible();
                return (true, NoteAction::None);
            }
            XK_PAGE_UP => {
                let (_, _, _, th) = self.text_origin();
                let (_, cx, cy, _) = NoteDoc::caret_xy(&self.lines, self.doc.caret);
                let target = NoteDoc::hit_test(&self.lines, cx, (cy - th).max(0));
                self.doc.move_caret(target, shift);
                self.ensure_caret_visible();
                return (true, NoteAction::None);
            }
            XK_PAGE_DOWN => {
                let (_, _, _, th) = self.text_origin();
                let (_, cx, cy, _) = NoteDoc::caret_xy(&self.lines, self.doc.caret);
                let target = NoteDoc::hit_test(&self.lines, cx, cy + th);
                self.doc.move_caret(target, shift);
                self.ensure_caret_visible();
                return (true, NoteAction::None);
            }
            XK_BACKSPACE => {
                if self.doc.backspace(ctrl) {
                    self.mark_text_dirty();
                    self.ensure_caret_visible();
                    return (true, NoteAction::None);
                }
                return (false, NoteAction::None);
            }
            XK_DELETE => {
                if self.doc.delete_forward() {
                    self.mark_text_dirty();
                    self.ensure_caret_visible();
                    return (true, NoteAction::None);
                }
                return (false, NoteAction::None);
            }
            XK_RETURN | 0xff8d => {
                self.doc.insert_newline();
                self.mark_text_dirty();
                self.ensure_caret_visible();
                return (true, NoteAction::None);
            }
            XK_TAB => {
                self.doc.insert_char('\t');
                self.mark_text_dirty();
                self.ensure_caret_visible();
                return (true, NoteAction::None);
            }
            _ => {}
        }

        if !ctrl && !alt {
            if let Some(ch) = tkeys.char_for(keycode, state) {
                self.doc.insert_char(ch);
                self.mark_text_dirty();
                self.ensure_caret_visible();
                return (true, NoteAction::None);
            }
        }
        (false, NoteAction::None)
    }

    #[allow(clippy::too_many_arguments)]
    fn show_context_menu(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        atoms: &X11Atoms,
        text: &mut TextEngine,
        icons: &mut IconLoader,
        pkeys: &PhysicalKeys,
        light: bool,
        accent: Rgb,
        clip: &mut ClipboardData,
        bypass_gate: bool,
        root_x: i32,
        root_y: i32,
        include_text_items: bool,
    ) -> NoteAction {
        let root = conn.setup().roots[screen_num].root;
        let has_text = !self.doc.is_empty();
        let has_sel = self.doc.has_selection();
        let can_paste = x11_util::clipboard_has_owner(conn, self.win, atoms, clip);

        let mut items = vec![
            MenuItem::action("copy_note", i18n::tr("Copy note"))
                .with_shortcut("Ctrl+Shift+C")
                .with_enabled(has_text),
            MenuItem::action("copy_note_rich", i18n::tr("Copy note with formatting"))
                .with_enabled(has_text),
            MenuItem::action("duplicate_note", i18n::tr("Duplicate note")),
        ];

        if include_text_items {
            items.push(MenuItem::Separator);
            items.push(
                MenuItem::action("cut", i18n::tr("Cut"))
                    .with_shortcut("Ctrl+X")
                    .with_enabled(has_sel),
            );
            items.push(
                MenuItem::action("copy", i18n::tr("Copy"))
                    .with_shortcut("Ctrl+C")
                    .with_enabled(has_sel),
            );
            items.push(
                MenuItem::action("paste", i18n::tr("Paste"))
                    .with_shortcut("Ctrl+V")
                    .with_enabled(can_paste),
            );
            items.push(
                MenuItem::action("paste_plain", i18n::tr("Paste as plain text"))
                    .with_shortcut("Ctrl+Shift+V")
                    .with_enabled(can_paste),
            );
            items.push(
                MenuItem::action("select_all", i18n::tr("Select all"))
                    .with_shortcut("Ctrl+A")
                    .with_enabled(has_text),
            );
            items.push(MenuItem::Separator);
            items.push(
                MenuItem::action("undo", i18n::tr("Undo"))
                    .with_shortcut("Ctrl+Z")
                    .with_enabled(self.doc.can_undo()),
            );
            items.push(
                MenuItem::action("redo", i18n::tr("Redo"))
                    .with_shortcut("Ctrl+Y")
                    .with_enabled(self.doc.can_redo()),
            );
        }

        items.push(MenuItem::Separator);
        let col_sub: Vec<MenuItem> = COLOURS
            .iter()
            .map(|&c| {
                MenuItem::action(format!("colour:{c}"), colour_display_name(c)).with_mark(
                    if self.note.colour == c {
                        MenuMark::Radio
                    } else {
                        MenuMark::None
                    },
                )
            })
            .collect();
        items.push(MenuItem::submenu(i18n::tr("Colour"), col_sub));
        items.push(MenuItem::action("on_top", i18n::tr("Keep on top")).with_mark(if self.note.on_top {
            MenuMark::Check
        } else {
            MenuMark::None
        }));
        items.push(MenuItem::Separator);
        items.push(MenuItem::action("new_note", i18n::tr("New note")).with_shortcut("Ctrl+N"));
        items.push(MenuItem::action("notes_list", i18n::tr("Notes list")).with_shortcut("Ctrl+H"));
        items.push(MenuItem::action("about", i18n::tr("About Sticky Notes")).with_shortcut("F1"));
        items.push(MenuItem::Separator);
        items.push(
            MenuItem::action("delete", i18n::tr("Delete note"))
                .with_shortcut("Ctrl+D")
                .with_danger(),
        );

        let _ = (pkeys, accent);
        let Some(picked) = context_menu::show_context_menu_themed(
            conn,
            screen_num,
            text,
            icons,
            &items,
            root_x,
            root_y,
            scale_clamp(self.scale),
            None,
            Some(light),
        ) else {
            return NoteAction::None;
        };

        if let Some(col) = picked.strip_prefix("colour:") {
            self.set_colour(conn, root, atoms, col, bypass_gate);
            return NoteAction::Saved;
        }
        match picked.as_str() {
            "copy_note" => {
                self.copy_note(conn, atoms, clip, false);
                NoteAction::None
            }
            "copy_note_rich" => {
                self.copy_note(conn, atoms, clip, true);
                NoteAction::None
            }
            "duplicate_note" => NoteAction::DuplicateSelf,
            "cut" => {
                if self.copy_selection(conn, atoms, clip) {
                    self.doc.delete_selection();
                    self.mark_text_dirty();
                }
                NoteAction::None
            }
            "copy" => {
                let _ = self.copy_selection(conn, atoms, clip);
                NoteAction::None
            }
            "paste" => {
                if let Some((plain, html)) =
                    x11_util::read_clipboard(conn, self.win, atoms, clip, true)
                {
                    if let Some(h) = html.filter(|s| !s.trim().is_empty()) {
                        self.doc.insert_sanitized_html(&h);
                    } else if !plain.is_empty() {
                        self.doc.insert_plain_text(&plain);
                    }
                    self.mark_text_dirty();
                }
                NoteAction::None
            }
            "paste_plain" => {
                if let Some((plain, _)) =
                    x11_util::read_clipboard(conn, self.win, atoms, clip, false)
                {
                    if !plain.is_empty() {
                        self.doc.insert_plain_text(&plain);
                        self.mark_text_dirty();
                    }
                }
                NoteAction::None
            }
            "select_all" => {
                self.doc.select_all();
                NoteAction::None
            }
            "undo" => {
                if self.doc.undo() {
                    self.mark_text_dirty();
                }
                NoteAction::None
            }
            "redo" => {
                if self.doc.redo() {
                    self.mark_text_dirty();
                }
                NoteAction::None
            }
            "on_top" => {
                self.set_on_top(conn, root, atoms, !self.note.on_top, bypass_gate);
                NoteAction::Saved
            }
            "new_note" => NoteAction::NewNoteNear,
            "notes_list" => NoteAction::ShowList,
            "about" => NoteAction::ShowAbout,
            "delete" => NoteAction::DeleteSelf,
            _ => NoteAction::None,
        }
    }

    /// Earliest instant `tick_timers` has work to do (auto-save, hint expiry, caret blink), or
    /// `None` when the note is fully idle and the main loop may sleep without a timeout.
    pub fn next_deadline(&self) -> Option<Instant> {
        let blink = self
            .focused
            .then(|| self.last_blink + Duration::from_millis(CARET_BLINK_MS));
        [self.text_save_at, self.place_save_at, self.hint_until, blink]
            .into_iter()
            .flatten()
            .min()
    }

    pub fn tick_timers(
        &mut self,
        conn: &RustConnection,
        root: Window,
        atoms: &X11Atoms,
        bypass_gate: bool,
    ) -> (bool, bool) {
        let now = Instant::now();
        let mut need_repaint = false;
        let mut did_save = false;

        if let Some(until) = self.hint_until {
            if now >= until {
                self.hint_text = None;
                self.hint_until = None;
                need_repaint = true;
            }
        }
        if let Some(at) = self.text_save_at {
            if now >= at {
                did_save = self.flush(conn, root, atoms, false, bypass_gate);
            }
        }
        if let Some(at) = self.place_save_at {
            if now >= at {
                did_save = self.flush(conn, root, atoms, false, bypass_gate);
            }
        }
        if self.focused && now.duration_since(self.last_blink) >= Duration::from_millis(CARET_BLINK_MS) {
            self.caret_visible = !self.caret_visible;
            self.last_blink = now;
            need_repaint = true;
        }
        (need_repaint, did_save)
    }

    pub fn status_json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.note.id,
            "visible": true,
            "colour": self.note.colour,
            "on_top": self.note.on_top,
            "geometry": [self.x, self.y, self.w, self.h],
            "dirty": self.dirty,
            "text_chars": self.doc.to_plain_text().chars().count(),
        })
    }

    pub fn destroy(mut self, conn: &RustConnection, cursors: &mut HiDpiCursors) {
        cursors.forget_window(self.win);
        self.surf.release(conn);
        let _ = conn.free_gc(self.gc);
        let _ = conn.destroy_window(self.win);
    }
}

fn scale_clamp(s: f32) -> f32 {
    s.clamp(0.5, 4.0)
}

fn finish_strip_close_release(
    armed: Option<StripBtn>,
    button: u8,
    close_rect: (i32, i32, i32, i32),
    px: i32,
    py: i32,
) -> bool {
    button == 1
        && armed == Some(StripBtn::Close)
        && px >= close_rect.0
        && px < close_rect.0 + close_rect.2
        && py >= close_rect.1
        && py < close_rect.1 + close_rect.3
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_close_fires_only_on_matching_mouseup() {
        let r = (240, 8, 28, 28);
        assert!(finish_strip_close_release(Some(StripBtn::Close), 1, r, 250, 18));
        // Released outside Close rect -> cancelled
        assert!(!finish_strip_close_release(Some(StripBtn::Close), 1, r, 100, 18));
        // Released on Close without arming -> ignored
        assert!(!finish_strip_close_release(None, 1, r, 250, 18));
        // Different strip button armed -> ignored
        assert!(!finish_strip_close_release(Some(StripBtn::Pin), 1, r, 250, 18));
        // Non-left button release -> ignored
        assert!(!finish_strip_close_release(Some(StripBtn::Close), 3, r, 250, 18));
    }
}
