//! 1:1 Font Viewer window (single font or TTC collection waterfall preview + Install).

use crate::fontdb::{self, Conflict, Decision, Face, FontInfo};
use crate::fontface::{FaceRenderer, LATIN_SAMPLE};
use crate::text_input::TextField;
use crate::theme_pal::{
    calc_scrollbar, draw_glyph_down, draw_scrollbar, smooth_describe, Palette, Rect, ScrollbarGeom,
};
use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::context_menu::{show_context_menu_with_expose, MenuItem, MenuMark};
use nfua_common_rs::dialogs::{self, ConfirmOpts};
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::shm_surface::{
    ShmSurface, XK_DOWN, XK_END, XK_ESCAPE, XK_HOME, XK_RETURN, XK_UP,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::window_geom::{self, ZeroFlickerWindow};
use nfua_common_rs::xcursor::CursorKind;
use serde_json::{json, Value};
use std::path::PathBuf;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, Window};
use x11rb::rust_connection::RustConnection;

pub const SIZES: &[u32] = &[12, 18, 24, 36, 48, 60, 72];
pub const PANGRAM: &str = "The quick brown fox jumps over the lazy dog. 1234567890";
pub const ALPHABET: &[&str] = &[
    "abcdefghijklmnopqrstuvwxyz",
    "ABCDEFGHIJKLMNOPQRSTUVWXYZ",
    "1234567890.:,; ' \" (!?) +-*/=",
];

const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;

#[derive(Debug, Clone)]
enum SheetLine {
    UiText {
        text: String,
        logical_px: f32,
        dim: bool,
        gap_px: i32,
        height_px: i32,
        ascent_px: i32,
    },
    Rule {
        gap_px: i32,
        height_px: i32,
    },
    SampleText {
        text: String,
        phys_px: u32,
        gap_px: i32,
        height_px: i32,
        ascent_px: i32,
    },
    Waterfall {
        pt_label: String,
        text: String,
        phys_px: u32,
        gap_px: i32,
        height_px: i32,
        ascent_px: i32,
    },
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ViewerLayout {
    pub install_btn: Rect,
    pub face_combo: Option<Rect>,
    pub preview_field: Rect,
    pub sheet_rect: Rect,
}

pub struct FontViewerWin {
    pub win: ZeroFlickerWindow,
    pub surf: ShmSurface,
    pub width: u32,
    pub height: u32,
    pub path: PathBuf,
    pub faces: Vec<Face>,
    pub face_idx: usize,
    pub info: FontInfo,
    pub where_text: String,
    pub state_label: String,
    pub install_enabled: bool,
    pub installs: usize,
    pub preview_input: TextField,
    pub scroll_y: i32,
    pub content_h: i32,
    pub hover_pos: (i32, i32),
    pub sb_drag_offset: Option<i32>,
    pub last_sb: Option<ScrollbarGeom>,
    pub layout: ViewerLayout,
    pub closed: bool,
    lines: Vec<SheetLine>,
    lines_dirty: bool,
}

impl FontViewerWin {
    pub fn open(
        conn: &RustConnection,
        screen_num: usize,
        path: PathBuf,
        req_index: i32,
        scale: f32,
        offset_n: usize,
        parent_pos: Option<(i32, i32)>,
        event_mask: x11rb::protocol::xproto::EventMask,
    ) -> Result<Self, String> {
        let px = |v: f32| (v * scale).round().max(1.0) as u32;
        let def_w = px(760.0);
        let def_h = px(640.0);
        let min_w = px(440.0);
        let min_h = px(320.0);
        let (bx, by) = parent_pos.unwrap_or((160, 120));
        let off = (40.0 * scale + offset_n as f32 * 24.0 * scale).round() as i32;
        let (x, y, w, h) = window_geom::clamp_to_workarea(
            conn,
            screen_num,
            bx + off,
            by + off,
            def_w,
            def_h,
            min_w,
            min_h,
        );
        let win = window_geom::create_zero_flicker_window(
            conn, screen_num, x, y, w, h, min_w, min_h, None, event_mask,
        )?;
        window_geom::set_wm_class(conn, win.window, "nfua-fontmgr", "nfua-fontmgr");

        let faces = fontdb::scan_file(&path);
        let face_idx = faces
            .iter()
            .position(|f| f.index == req_index)
            .unwrap_or(0);
        let surf = ShmSurface::new(conn);

        let mut viewer = Self {
            win,
            surf,
            width: w,
            height: h,
            path,
            faces,
            face_idx,
            info: FontInfo::default(),
            where_text: String::new(),
            state_label: String::new(),
            install_enabled: false,
            installs: 0,
            preview_input: TextField::new("Preview text...", true),
            scroll_y: 0,
            content_h: 0,
            hover_pos: (-1, -1),
            sb_drag_offset: None,
            last_sb: None,
            layout: ViewerLayout::default(),
            closed: false,
            lines: Vec::new(),
            lines_dirty: true,
        };
        viewer.choose_face(conn, face_idx);
        Ok(viewer)
    }

    pub fn current_face(&self) -> Option<&Face> {
        self.faces.get(self.face_idx)
    }

    pub fn window_id(&self) -> Window {
        self.win.window
    }

    pub fn choose_face(&mut self, conn: &RustConnection, idx: usize) {
        self.face_idx = idx;
        if let Some(f) = self.faces.get(idx) {
            self.info = fontdb::font_info(&self.path.to_string_lossy(), f.index);
            window_geom::set_window_title(conn, self.win.window, &f.name());
        } else {
            self.info = FontInfo::default();
            let bn = self
                .path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("Font Viewer");
            window_geom::set_window_title(conn, self.win.window, bn);
        }
        self.update_state();
        self.lines_dirty = true;
    }

    pub fn update_state(&mut self) {
        let Some(_face) = self.current_face() else {
            self.where_text.clear();
            self.install_enabled = false;
            self.state_label.clear();
            self.lines_dirty = true;
            return;
        };
        let path_str = self.path.to_string_lossy().into_owned();
        let plans = fontdb::plan_install(&[self.path.clone()], None);
        let pl = plans.first();
        let real = fontdb::resolve_realpath(&self.path)
            .to_string_lossy()
            .into_owned();

        if fontdb::is_user_file(&self.path)
            || pl.is_some_and(|p| p.conflict == Some(Conflict::SelfFile))
        {
            if fontdb::is_user_file(&self.path) {
                self.where_text = format!("Installed in your fonts: {path_str}");
            } else {
                let owners = fontdb::owners(std::slice::from_ref(&path_str));
                let pk = owners.get(&path_str).and_then(|v| v.as_deref());
                let pk_part = pk.map(|p| format!(" (package {p})")).unwrap_or_default();
                self.where_text = format!("Installed system font{pk_part}: {path_str}");
            }
            self.install_enabled = false;
            self.state_label = "Installed".into();
        } else if let Some(c) = pl.and_then(|p| p.conflict.as_ref()) {
            let where_word = if *c == Conflict::User {
                "your fonts"
            } else {
                "system font"
            };
            self.where_text = format!(
                "A font of this name is installed already ({where_word}). File: {real}"
            );
            self.install_enabled = true;
            self.state_label = "Same name installed".into();
        } else {
            self.where_text = format!("Not installed. File: {real}");
            self.install_enabled = true;
            self.state_label = "Not installed".into();
        }
        self.lines_dirty = true;
    }

    pub fn mark_dirty(&mut self) {
        self.lines_dirty = true;
    }

    fn pt_px(pt: u32, scale: f32) -> u32 {
        ((pt as f32 * 96.0 / 72.0 * scale).round().max(1.0)) as u32
    }

    fn rebuild_lines(&mut self, text_eng: &mut TextEngine, faces: &mut FaceRenderer, scale: f32) {
        let px = |v: f32| (v * scale).round() as i32;
        let (ui_asc, _, ui_lh) = text_eng.line_metrics(12.0, scale, FontRole::UiRegular);
        let (big_asc, _, big_lh) = text_eng.line_metrics(15.0, scale, FontRole::UiRegular);

        let mut out = Vec::new();
        let Some(face) = self.current_face().cloned() else {
            out.push(SheetLine::UiText {
                text: "This file is not a font this PC can read.".into(),
                logical_px: 15.0,
                dim: false,
                gap_px: 0,
                height_px: big_lh,
                ascent_px: big_asc,
            });
            out.push(SheetLine::UiText {
                text: self.path.to_string_lossy().into_owned(),
                logical_px: 12.0,
                dim: true,
                gap_px: px(6.0),
                height_px: ui_lh,
                ascent_px: ui_asc,
            });
            self.lines = out;
            self.recalc_content_height(scale);
            self.lines_dirty = false;
            return;
        };

        let path_str = self.path.to_string_lossy().into_owned();
        out.push(SheetLine::UiText {
            text: format!("Font name: {}", face.name()),
            logical_px: 15.0,
            dim: false,
            gap_px: 0,
            height_px: big_lh,
            ascent_px: big_asc,
        });
        let ver = if !self.info.version.is_empty() {
            self.info.version.clone()
        } else {
            let fv = face.version_text();
            if fv.is_empty() {
                "unknown".to_string()
            } else {
                fv
            }
        };
        out.push(SheetLine::UiText {
            text: format!("Version: {ver}"),
            logical_px: 12.0,
            dim: false,
            gap_px: px(6.0),
            height_px: ui_lh,
            ascent_px: ui_asc,
        });
        out.push(SheetLine::UiText {
            text: fontdb::kind_text(&self.info, &path_str),
            logical_px: 12.0,
            dim: false,
            gap_px: px(2.0),
            height_px: ui_lh,
            ascent_px: ui_asc,
        });
        if !self.info.copyright.is_empty() {
            let c = self.info.copyright.replace(['\r', '\n'], " ");
            out.push(SheetLine::UiText {
                text: c,
                logical_px: 12.0,
                dim: true,
                gap_px: px(2.0),
                height_px: ui_lh,
                ascent_px: ui_asc,
            });
        }
        out.push(SheetLine::UiText {
            text: self.where_text.clone(),
            logical_px: 12.0,
            dim: true,
            gap_px: px(2.0),
            height_px: ui_lh,
            ascent_px: ui_asc,
        });
        let is_smooth = faces.mode() == nfua_common_rs::text::TextMode::Smooth;
        out.push(SheetLine::UiText {
            text: smooth_describe(is_smooth).to_string(),
            logical_px: 12.0,
            dim: true,
            gap_px: px(2.0),
            height_px: ui_lh,
            ascent_px: ui_asc,
        });

        out.push(SheetLine::Rule {
            gap_px: px(10.0),
            height_px: px(1.0).max(1),
        });

        let sample_18 = Self::pt_px(18, scale);
        let met18 = faces.metrics(&face.file, face.index, sample_18);
        let latin = faces.sample_for(&face.file, face.index, 3) == LATIN_SAMPLE;
        let own_alpha = if latin {
            String::new()
        } else {
            faces.sample_for(&face.file, face.index, 40)
        };
        let alpha_rows: Vec<String> = if latin {
            ALPHABET.iter().map(|s| (*s).to_string()).collect()
        } else {
            vec![own_alpha.clone(), "1234567890".to_string()]
        };
        for (i, row) in alpha_rows.into_iter().enumerate() {
            out.push(SheetLine::SampleText {
                text: row,
                phys_px: sample_18,
                gap_px: if i == 0 { px(10.0) } else { px(2.0) },
                height_px: met18.height,
                ascent_px: met18.ascent,
            });
        }

        out.push(SheetLine::Rule {
            gap_px: px(12.0),
            height_px: px(1.0).max(1),
        });

        let custom = self.preview_input.text.trim();
        let sentence = if !custom.is_empty() {
            custom.to_string()
        } else if latin {
            PANGRAM.to_string()
        } else {
            format!("{own_alpha} 1234567890")
        };

        for &pt in SIZES {
            let sz = Self::pt_px(pt, scale);
            let m = faces.metrics(&face.file, face.index, sz);
            out.push(SheetLine::Waterfall {
                pt_label: format!("{pt}"),
                text: sentence.clone(),
                phys_px: sz,
                gap_px: px(8.0),
                height_px: m.height,
                ascent_px: m.ascent,
            });
        }

        self.lines = out;
        self.recalc_content_height(scale);
        self.lines_dirty = false;
    }

    fn recalc_content_height(&mut self, scale: f32) {
        let px = |v: f32| (v * scale).round() as i32;
        let mut h = px(16.0);
        for ln in &self.lines {
            match ln {
                SheetLine::UiText {
                    gap_px, height_px, ..
                }
                | SheetLine::Rule { gap_px, height_px }
                | SheetLine::SampleText {
                    gap_px, height_px, ..
                }
                | SheetLine::Waterfall {
                    gap_px, height_px, ..
                } => {
                    h += gap_px + height_px;
                }
            }
        }
        self.content_h = h + px(24.0);
    }

    pub fn render(
        &mut self,
        conn: &RustConnection,
        text_eng: &mut TextEngine,
        faces: &mut FaceRenderer,
        pal: &Palette,
        scale: f32,
        present: bool,
    ) {
        let w = self.width.max(1);
        let h = self.height.max(1);
        self.surf.ensure_size(conn, w, h);
        if self.lines_dirty {
            self.rebuild_lines(text_eng, faces, scale);
        }

        let px = |v: f32| (v * scale).round() as i32;
        let bdr = scale.round().max(1.0) as i32;
        let bar_h = px(38.0);

        self.surf.clear(pal.doc_bg);

        // Top toolbar
        let bar_rect = Rect::new(0, 0, w as i32, bar_h);
        self.surf
            .fill_rect(bar_rect.x, bar_rect.y, bar_rect.w, bar_rect.h, pal.cmdbar);
        self.surf
            .fill_rect(0, bar_h - bdr, w as i32, bdr, pal.cmdbar_line);

        let btn_h = px(26.0);
        let btn_y = (bar_h - btn_h) / 2;
        let btn_w = px(75.0);
        let print_btn = Rect::new(px(8.0), btn_y, btn_w, btn_h);
        let install_btn = Rect::new(print_btn.x + print_btn.w + px(6.0), btn_y, btn_w, btn_h);

        let (hx, hy) = self.hover_pos;
        draw_push_button(
            &mut self.surf,
            text_eng,
            pal,
            print_btn,
            "Print",
            false,
            false,
            scale,
        );
        draw_push_button(
            &mut self.surf,
            text_eng,
            pal,
            install_btn,
            "Install",
            self.install_enabled,
            self.install_enabled && install_btn.contains(hx, hy),
            scale,
        );

        let mut next_x = install_btn.x + install_btn.w + px(12.0);
        let face_combo = if self.faces.len() > 1 {
            let cw = px(180.0);
            let cr = Rect::new(next_x, btn_y, cw, btn_h);
            let hov = cr.contains(hx, hy);
            self.surf.fill_rect(cr.x, cr.y, cr.w, cr.h, pal.cp_field);
            self.surf.stroke_rect(
                cr.x,
                cr.y,
                cr.w,
                cr.h,
                bdr,
                if hov {
                    pal.cp_field_hover
                } else {
                    pal.cp_field_border
                },
            );
            let label = self
                .current_face()
                .map(Face::name)
                .unwrap_or_default();
            let arrow_w = px(18.0);
            let elided = text_eng.elide_right(
                &label,
                cr.w - px(10.0) - arrow_w,
                12.0,
                scale,
                FontRole::UiRegular,
            );
            let (asc, desc, _) = text_eng.line_metrics(12.0, scale, FontRole::UiRegular);
            let bw = self.surf.width();
            let bh = self.surf.height();
            text_eng.draw_line_bgra(
                self.surf.pixels_mut(),
                bw,
                bh,
                cr.x + px(6.0),
                cr.y + (cr.h + asc - desc) / 2,
                cr.x + cr.w - arrow_w,
                &elided,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.cp_bar_text,
            );
            draw_glyph_down(
                &mut self.surf,
                Rect::new(cr.x + cr.w - arrow_w, cr.y + (cr.h - px(12.0)) / 2, px(12.0), px(12.0)),
                pal.cp_glyph,
            );
            next_x = cr.x + cr.w + px(10.0);
            Some(cr)
        } else {
            None
        };

        // Right-aligned state label
        let state_w = if self.state_label.is_empty() {
            0
        } else {
            text_eng.measure_width(&self.state_label, 12.0, scale, FontRole::UiRegular)
        };
        let state_x = w as i32 - px(12.0) - state_w;
        if !self.state_label.is_empty() {
            let (asc, desc, _) = text_eng.line_metrics(12.0, scale, FontRole::UiRegular);
            let bw = self.surf.width();
            let bh = self.surf.height();
            text_eng.draw_line_bgra(
                self.surf.pixels_mut(),
                bw,
                bh,
                state_x,
                (bar_h + asc - desc) / 2,
                w as i32 - px(8.0),
                &self.state_label,
                12.0,
                scale,
                FontRole::UiRegular,
                pal.cp_dim,
            );
        }

        // Inline custom preview text input (only rendered if enough width, clean & unobtrusive)
        let avail_for_preview = state_x - next_x - px(16.0);
        let preview_field = if avail_for_preview >= px(120.0) {
            let pw = avail_for_preview.min(px(220.0));
            let pr = Rect::new(state_x - px(14.0) - pw, btn_y, pw, btn_h);
            self.preview_input.draw(
                &mut self.surf,
                text_eng,
                pal,
                pr,
                scale,
                pr.contains(hx, hy),
            );
            pr
        } else {
            Rect::default()
        };

        // Document Sheet
        let sheet_rect = Rect::new(0, bar_h, w as i32, (h as i32 - bar_h).max(1));
        self.layout = ViewerLayout {
            install_btn,
            face_combo,
            preview_field,
            sheet_rect,
        };

        let sb = calc_scrollbar(sheet_rect, self.content_h, self.scroll_y, scale);
        self.last_sb = sb;
        let max_scroll = sb.map(|g| g.max_scroll).unwrap_or(0);
        self.scroll_y = self.scroll_y.clamp(0, max_scroll);
        let sb = calc_scrollbar(sheet_rect, self.content_h, self.scroll_y, scale);
        self.last_sb = sb;

        let right_edge = sb
            .map(|g| g.track.x)
            .unwrap_or(sheet_rect.x + sheet_rect.w);
        let margin_x = px(20.0);
        let mut y = sheet_rect.y + px(16.0) - self.scroll_y;
        let bw = self.surf.width();
        let bh = self.surf.height();
        let face_file_idx = self.current_face().map(|f| (f.file.clone(), f.index));

        for ln in &self.lines {
            match ln {
                SheetLine::UiText {
                    text,
                    logical_px,
                    dim,
                    gap_px,
                    height_px,
                    ascent_px,
                } => {
                    y += gap_px;
                    if y + height_px >= sheet_rect.y && y < sheet_rect.y + sheet_rect.h {
                        let elided = text_eng.elide_right(
                            text,
                            (right_edge - 2 * margin_x).max(20),
                            *logical_px,
                            scale,
                            FontRole::UiRegular,
                        );
                        let col = if *dim { pal.doc_dim } else { pal.doc_text };
                        text_eng.draw_line_bgra(
                            self.surf.pixels_mut(),
                            bw,
                            bh,
                            margin_x,
                            y + ascent_px,
                            right_edge - margin_x,
                            &elided,
                            *logical_px,
                            scale,
                            FontRole::UiRegular,
                            col,
                        );
                    }
                    y += height_px;
                }
                SheetLine::Rule { gap_px, height_px } => {
                    y += gap_px;
                    if y + height_px >= sheet_rect.y && y < sheet_rect.y + sheet_rect.h {
                        self.surf.fill_rect(
                            margin_x,
                            y,
                            (right_edge - 2 * margin_x).max(1),
                            (*height_px).max(1),
                            pal.doc_rule,
                        );
                    }
                    y += height_px;
                }
                SheetLine::SampleText {
                    text,
                    phys_px,
                    gap_px,
                    height_px,
                    ascent_px,
                } => {
                    y += gap_px;
                    if y + height_px >= sheet_rect.y && y < sheet_rect.y + sheet_rect.h {
                        if let Some((ref fpath, fidx)) = face_file_idx {
                            faces.draw_line_bgra(
                                self.surf.pixels_mut(),
                                bw,
                                bh,
                                fpath,
                                fidx,
                                margin_x,
                                y + ascent_px,
                                margin_x,
                                right_edge,
                                sheet_rect.y,
                                sheet_rect.y + sheet_rect.h,
                                text,
                                *phys_px,
                                pal.doc_text,
                                255,
                            );
                        }
                    }
                    y += height_px;
                }
                SheetLine::Waterfall {
                    pt_label,
                    text,
                    phys_px,
                    gap_px,
                    height_px,
                    ascent_px,
                } => {
                    y += gap_px;
                    if y + height_px >= sheet_rect.y && y < sheet_rect.y + sheet_rect.h {
                        let base = y + ascent_px;
                        if base >= sheet_rect.y && base - px(14.0) < sheet_rect.y + sheet_rect.h {
                            text_eng.draw_line_bgra(
                                self.surf.pixels_mut(),
                                bw,
                                bh,
                                margin_x,
                                base,
                                margin_x + px(34.0),
                                pt_label,
                                12.0,
                                scale,
                                FontRole::UiRegular,
                                pal.doc_dim,
                            );
                        }
                        if let Some((ref fpath, fidx)) = face_file_idx {
                            faces.draw_line_bgra(
                                self.surf.pixels_mut(),
                                bw,
                                bh,
                                fpath,
                                fidx,
                                margin_x + px(36.0),
                                base,
                                margin_x + px(36.0),
                                right_edge,
                                sheet_rect.y,
                                sheet_rect.y + sheet_rect.h,
                                text,
                                *phys_px,
                                pal.doc_text,
                                255,
                            );
                        }
                    }
                    y += height_px;
                }
            }
        }

        // Re-draw toolbar on top so scrolled sheet text never bleeds into toolbar
        if self.scroll_y > 0 {
            self.surf
                .fill_rect(bar_rect.x, bar_rect.y, bar_rect.w, bar_rect.h, pal.cmdbar);
            self.surf
                .fill_rect(0, bar_h - bdr, w as i32, bdr, pal.cmdbar_line);
            draw_push_button(
                &mut self.surf,
                text_eng,
                pal,
                print_btn,
                "Print",
                false,
                false,
                scale,
            );
            draw_push_button(
                &mut self.surf,
                text_eng,
                pal,
                install_btn,
                "Install",
                self.install_enabled,
                self.install_enabled && install_btn.contains(hx, hy),
                scale,
            );
            if let Some(cr) = face_combo {
                let hov = cr.contains(hx, hy);
                self.surf.fill_rect(cr.x, cr.y, cr.w, cr.h, pal.cp_field);
                self.surf.stroke_rect(
                    cr.x,
                    cr.y,
                    cr.w,
                    cr.h,
                    bdr,
                    if hov {
                        pal.cp_field_hover
                    } else {
                        pal.cp_field_border
                    },
                );
                let label = self.current_face().map(Face::name).unwrap_or_default();
                let arrow_w = px(18.0);
                let elided = text_eng.elide_right(
                    &label,
                    cr.w - px(10.0) - arrow_w,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                );
                let (asc, desc, _) = text_eng.line_metrics(12.0, scale, FontRole::UiRegular);
                text_eng.draw_line_bgra(
                    self.surf.pixels_mut(),
                    bw,
                    bh,
                    cr.x + px(6.0),
                    cr.y + (cr.h + asc - desc) / 2,
                    cr.x + cr.w - arrow_w,
                    &elided,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.cp_bar_text,
                );
                draw_glyph_down(
                    &mut self.surf,
                    Rect::new(cr.x + cr.w - arrow_w, cr.y + (cr.h - px(12.0)) / 2, px(12.0), px(12.0)),
                    pal.cp_glyph,
                );
            }
            if !self.state_label.is_empty() {
                let (asc, desc, _) = text_eng.line_metrics(12.0, scale, FontRole::UiRegular);
                text_eng.draw_line_bgra(
                    self.surf.pixels_mut(),
                    bw,
                    bh,
                    state_x,
                    (bar_h + asc - desc) / 2,
                    w as i32 - px(8.0),
                    &self.state_label,
                    12.0,
                    scale,
                    FontRole::UiRegular,
                    pal.cp_dim,
                );
            }
            if preview_field.w > 0 {
                self.preview_input.draw(
                    &mut self.surf,
                    text_eng,
                    pal,
                    preview_field,
                    scale,
                    preview_field.contains(hx, hy),
                );
            }
        }

        if let Some(sb_geom) = sb {
            let sb_hov = sb_geom.thumb.contains(hx, hy) || self.sb_drag_offset.is_some();
            draw_scrollbar(&mut self.surf, sb_geom, pal, sb_hov);
        }

        if present {
            let _ = self
                .surf
                .present(conn, self.win.window, self.win.gc, self.win.depth);
        }
    }

    pub fn cursor_at(&self, px: i32, py: i32) -> CursorKind {
        if self.layout.preview_field.w > 0 && self.layout.preview_field.contains(px, py) {
            return CursorKind::Text;
        }
        if (self.install_enabled && self.layout.install_btn.contains(px, py))
            || self
                .layout
                .face_combo
                .is_some_and(|r| r.contains(px, py))
        {
            return CursorKind::Pointer;
        }
        CursorKind::Arrow
    }

    pub fn scroll_by(&mut self, delta: i32) {
        let max_s = self.last_sb.map(|g| g.max_scroll).unwrap_or(0);
        self.scroll_y = (self.scroll_y + delta).clamp(0, max_s);
    }

    /// Handle left button press. Returns `(dirty, installed_something)`.
    #[allow(clippy::too_many_arguments)]
    pub fn handle_button_press(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        x: i32,
        y: i32,
        root_x: i32,
        root_y: i32,
        double_click: bool,
        text_eng: &mut TextEngine,
        icons: &mut IconLoader,
        pal: &Palette,
        scale: f32,
    ) -> (bool, bool) {
        // Scrollbar check
        if let Some(sb) = self.last_sb {
            if sb.thumb.contains(x, y) {
                self.sb_drag_offset = Some(y - sb.thumb.y);
                return (true, false);
            }
            if sb.track.contains(x, y) {
                let page = (self.layout.sheet_rect.h - 40).max(60);
                if y < sb.thumb.y {
                    self.scroll_by(-page);
                } else {
                    self.scroll_by(page);
                }
                return (true, false);
            }
        }

        // Custom preview input
        if self.layout.preview_field.w > 0 && self.layout.preview_field.contains(x, y) {
            let changed = self.preview_input.handle_click(
                self.layout.preview_field,
                x,
                y,
                text_eng,
                scale,
                double_click,
            );
            if changed {
                self.lines_dirty = true;
            }
            return (true, false);
        } else if self.preview_input.focused {
            self.preview_input.focused = false;
        }

        // Install button
        if self.install_enabled && self.layout.install_btn.contains(x, y) {
            let installed = self.run_install(conn, screen_num, text_eng, pal, scale);
            return (true, installed);
        }

        // Face combo dropdown
        if let Some(cr) = self.layout.face_combo {
            if cr.contains(x, y) {
                let items: Vec<MenuItem> = self
                    .faces
                    .iter()
                    .enumerate()
                    .map(|(i, f)| {
                        let it = MenuItem::action(format!("face:{i}"), f.name());
                        if i == self.face_idx {
                            it.with_mark(MenuMark::Radio)
                        } else {
                            it
                        }
                    })
                    .collect();
                let anchor_x = root_x - x + cr.x;
                let anchor_y = root_y - y + cr.y + cr.h;
                let win_id = self.win.window;
                let win_gc = self.win.gc;
                let win_depth = self.win.depth;
                let surf_ref = &self.surf;
                let mut repaint = || {
                    let _ = surf_ref.present(conn, win_id, win_gc, win_depth);
                };
                if let Some(picked) = show_context_menu_with_expose(
                    conn,
                    screen_num,
                    text_eng,
                    icons,
                    &items,
                    anchor_x,
                    anchor_y,
                    scale,
                    None,
                    Some(pal.light),
                    Some(&mut repaint),
                ) {
                    if let Some(idx_s) = picked.strip_prefix("face:") {
                        if let Ok(idx) = idx_s.parse::<usize>() {
                            self.choose_face(conn, idx);
                        }
                    }
                }
                return (true, false);
            }
        }

        (true, false)
    }

    pub fn handle_motion(&mut self, x: i32, y: i32) -> bool {
        self.hover_pos = (x, y);
        if let Some(off) = self.sb_drag_offset {
            if let Some(sb) = self.last_sb {
                let avail = (sb.track.h - sb.thumb.h).max(1);
                let rel = (y - off - sb.track.y).clamp(0, avail);
                self.scroll_y = ((rel as f64 / avail as f64) * sb.max_scroll as f64).round() as i32;
                return true;
            }
        }
        true
    }

    pub fn handle_button_release(&mut self) {
        self.sb_drag_offset = None;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn handle_key(
        &mut self,
        keysym: u32,
        shift: bool,
        ctrl: bool,
        conn: &RustConnection,
        clip: &mut ClipboardManager,
        scale: f32,
    ) -> bool {
        if self.preview_input.focused {
            if keysym == XK_ESCAPE || keysym == XK_RETURN {
                self.preview_input.focused = false;
                return true;
            }
            let changed = self
                .preview_input
                .handle_key(keysym, shift, ctrl, conn, self.win.window, clip);
            if changed {
                self.lines_dirty = true;
            }
            return true;
        }
        if keysym == XK_ESCAPE || (ctrl && crate::text_input::keysym_ascii_lower(keysym) == Some('w'))
        {
            self.closed = true;
            return false;
        }
        let step = (40.0 * scale).round() as i32;
        let page = (self.layout.sheet_rect.h - step).max(step);
        match keysym {
            XK_UP => {
                self.scroll_by(-step);
                true
            }
            XK_DOWN => {
                self.scroll_by(step);
                true
            }
            XK_PAGE_UP => {
                self.scroll_by(-page);
                true
            }
            XK_PAGE_DOWN => {
                self.scroll_by(page);
                true
            }
            XK_HOME => {
                self.scroll_y = 0;
                true
            }
            XK_END => {
                self.scroll_y = self.last_sb.map(|g| g.max_scroll).unwrap_or(0);
                true
            }
            _ => false,
        }
    }

    pub fn run_install(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        text_eng: &mut TextEngine,
        pal: &Palette,
        scale: f32,
    ) -> bool {
        let mut plans = fontdb::plan_install(&[self.path.clone()], None);
        if plans.is_empty() {
            return false;
        }
        let win_id = self.win.window;
        let win_gc = self.win.gc;
        let win_depth = self.win.depth;
        let surf_ref = &self.surf;
        let mut repaint = || {
            let _ = surf_ref.present(conn, win_id, win_gc, win_depth);
        };

        if let Some(pl) = plans.first_mut() {
            match pl.conflict {
                Some(Conflict::User) => {
                    let body = format!(
                        "The font \u{201c}{}\u{201d} is already installed. Do you want to replace it?\n\nYour copy in your own font folder is moved to the Recycle Bin.",
                        pl.name
                    );
                    let ok = dialogs::show_confirm_dialog(
                        conn,
                        screen_num,
                        win_id,
                        text_eng,
                        scale,
                        pal.light,
                        &ConfirmOpts {
                            title: "Font Already Installed",
                            heading: "Replace existing font?",
                            body: &body,
                            confirm_label: "Yes",
                            cancel_label: "No",
                            danger: false,
                        },
                        &mut repaint,
                    );
                    if !ok {
                        return false;
                    }
                    pl.decision = Some(Decision::Replace);
                }
                Some(Conflict::System) => {
                    let sys_paths: Vec<String> = pl
                        .existing
                        .iter()
                        .filter(|f| !f.user)
                        .map(|f| f.file.clone())
                        .collect();
                    let pkgs = fontdb::owners(&sys_paths);
                    let mut pnames: Vec<String> = pkgs
                        .values()
                        .filter_map(|v| v.clone())
                        .collect();
                    pnames.sort();
                    pnames.dedup();
                    let where_s = if pnames.is_empty() {
                        "a system font".to_string()
                    } else {
                        format!("a system font from the package \u{201c}{}\u{201d}", pnames.join(", "))
                    };
                    let body = format!(
                        "The font \u{201c}{}\u{201d} is already installed as {where_s}. Do you want to install your own copy as well?\n\nSystem fonts are not replaced; programs may use either copy.",
                        pl.name
                    );
                    let ok = dialogs::show_confirm_dialog(
                        conn,
                        screen_num,
                        win_id,
                        text_eng,
                        scale,
                        pal.light,
                        &ConfirmOpts {
                            title: "Font Already Installed",
                            heading: "Install user copy?",
                            body: &body,
                            confirm_label: "Yes",
                            cancel_label: "No",
                            danger: false,
                        },
                        &mut repaint,
                    );
                    if !ok {
                        return false;
                    }
                    pl.decision = Some(Decision::Install);
                }
                _ => {
                    pl.decision = Some(Decision::Install);
                }
            }
        }

        if let Err(e) = fontdb::install(&mut plans, true) {
            dialogs::show_confirm_dialog(
                conn,
                screen_num,
                win_id,
                text_eng,
                scale,
                pal.light,
                &ConfirmOpts {
                    title: "Install Font",
                    heading: "The font could not be installed.",
                    body: &e.0,
                    confirm_label: "OK",
                    cancel_label: "Close",
                    danger: false,
                },
                &mut repaint,
            );
            return false;
        }
        self.installs += 1;
        if let Some(pl) = plans.first() {
            if matches!(pl.result.as_deref(), Some("installed" | "replaced")) {
                self.install_enabled = false;
                self.state_label = "Installed".into();
                if let Some(ref dest) = pl.dest {
                    self.where_text = format!("Installed in your fonts: {}", dest.display());
                }
                self.lines_dirty = true;
                return true;
            }
        }
        false
    }

    pub fn status_json(&self) -> Value {
        json!({
            "file": self.path.to_string_lossy().into_owned(),
            "face": self.current_face().map(Face::name),
            "faces": self.faces.len(),
            "install_enabled": self.install_enabled,
            "state": self.state_label,
            "installs": self.installs,
            "lines": self.lines.len(),
            "visible": !self.closed,
        })
    }

    pub fn destroy(&mut self, conn: &RustConnection) {
        self.surf.release(conn);
        let _ = conn.free_gc(self.win.gc);
        let _ = conn.destroy_window(self.win.window);
        let _ = conn.flush();
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_push_button(
    surf: &mut ShmSurface,
    text_eng: &mut TextEngine,
    pal: &Palette,
    r: Rect,
    label: &str,
    enabled: bool,
    hovered: bool,
    scale: f32,
) {
    let bdr = scale.round().max(1.0) as i32;
    let (bg, border, fg) = if !enabled {
        (pal.btn_disabled_bg, pal.btn_disabled_border, pal.text_disabled)
    } else if hovered {
        (pal.btn_hover_bg, pal.btn_hover_border, pal.item_text)
    } else {
        (pal.btn_bg, pal.btn_border, pal.item_text)
    };
    surf.fill_rect(r.x, r.y, r.w, r.h, bg);
    surf.stroke_rect(r.x, r.y, r.w, r.h, bdr, border);
    let tw = text_eng.measure_width(label, 12.0, scale, FontRole::UiRegular);
    let (asc, desc, _) = text_eng.line_metrics(12.0, scale, FontRole::UiRegular);
    let bw = surf.width();
    let bh = surf.height();
    text_eng.draw_line_bgra(
        surf.pixels_mut(),
        bw,
        bh,
        r.x + (r.w - tw) / 2,
        r.y + (r.h + asc - desc) / 2,
        r.x + r.w - bdr,
        label,
        12.0,
        scale,
        FontRole::UiRegular,
        fg,
    );
}
