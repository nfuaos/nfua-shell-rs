//! Floating X11 Drag Ghost Popup for `nfua-desktop-rs`.
//!
//! Renders an elevated, rounded, compositor-off-safe (`X11 SHAPE` bounding mask + empty
//! `SK::INPUT` click-through mask) `C6 — Titanium Neon` card carrying the actual dragged
//! desktop icon bitmap, multi-item accent count pill, and contextual action micro-pill
//! (`Open in app` / `Copy` / `Move` / `Move to Trash`) that smoothly follows `(root_x, root_y)`
//! across the Desktop, the NFUA Taskbar, and every external application window.

use std::path::PathBuf;

use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::modern_ui::{
    fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::shm_surface::{create_popup_window, ShmSurface};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme::ThemeTarget;
use x11rb::connection::Connection;
use x11rb::protocol::shape::{self, SK, SO};
use x11rb::protocol::xproto::{
    AtomEnum, ClipOrdering, ConfigureWindowAux, ConnectionExt, EventMask, PropMode, Rectangle,
    StackMode, Window,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::icons::{
    blit_icon_centered_alpha, draw_fallback_glyph, draw_shortcut_arrow, load_desktop_icon,
};

/// Contextual micro-pill shown under the dragged icon bitmap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GhostBadge {
    None,
    /// Hovering an external `XdndAware` window (or Taskbar) that accepts the drop.
    OpenInApp,
    /// Hovering an external `XdndAware` window that has not accepted yet.
    Copy,
    /// Hovering a Desktop folder or Home icon to move files into.
    Move,
    /// Hovering the Recycle Bin / Trash icon.
    Trash,
}

impl GhostBadge {
    pub fn label(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::OpenInApp => Some(i18n::tr("Open in app")),
            Self::Copy => Some(i18n::tr("Copy")),
            Self::Move => Some(i18n::tr("Move")),
            Self::Trash => Some(i18n::tr("Move to Recycle Bin")),
        }
    }
}

/// Snapshot of the lead dragged item + selection count needed to paint the floating card.
#[derive(Debug, Clone)]
pub struct DragGhostPayload {
    pub special_id: Option<String>,
    pub is_dir: bool,
    pub is_launcher: bool,
    pub launcher_icon: Option<String>,
    pub launcher_is_link: bool,
    pub path: Option<PathBuf>,
    pub arrow: bool,
    pub count: usize,
    pub icon_size_lpx: i32,
    pub explorer_icons: Option<PathBuf>,
    pub folder_style: String,
    pub trash_full: bool,
    pub thumbnails: bool,
    pub shortcut_arrow: bool,
}

/// Compute screen-clamped `(x, y)` for the floating drag ghost offset from `(root_x, root_y)`.
///
/// Places the ghost to the bottom-right of the pointer by default, flipping cleanly above
/// or left of the pointer near the screen edges (e.g. when hovering the bottom Taskbar) so
/// the ghost stays visible without obstructing the pointer or the hovered taskbar button.
pub fn compute_ghost_pos(
    root_x: i32,
    root_y: i32,
    ghost_w: i32,
    ghost_h: i32,
    scr_w: i32,
    scr_h: i32,
    scale: f32,
) -> (i32, i32) {
    let off = (14.0 * scale.max(1.0)).round() as i32;
    let mut gx = root_x + off;
    let mut gy = root_y + off;
    if gx + ghost_w > scr_w {
        gx = (root_x - off - ghost_w).max(0);
    }
    if gy + ghost_h > scr_h {
        gy = (root_y - off - ghost_h).max(0);
    }
    gx = gx.clamp(0, (scr_w - ghost_w).max(0));
    gy = gy.clamp(0, (scr_h - ghost_h).max(0));
    (gx, gy)
}

/// Apply an X11 SHAPE rounded-corner bounding mask so compositor-off X11 shows zero square corners.
fn apply_rounded_bounding_mask(
    conn: &RustConnection,
    win: Window,
    w: i32,
    h: i32,
    radius_px: i32,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = radius_px.clamp(0, (w / 2).min(h / 2));
    if r <= 0 {
        let full = [Rectangle {
            x: 0,
            y: 0,
            width: w as u16,
            height: h as u16,
        }];
        let _ = shape::rectangles(
            conn,
            SO::SET,
            SK::BOUNDING,
            ClipOrdering::YX_BANDED,
            win,
            0,
            0,
            &full,
        );
        return;
    }
    let mut rects: Vec<Rectangle> = Vec::with_capacity((r as usize) * 2 + 1);
    let rf = r as f32;
    for row in 0..r {
        let dy = rf - (row as f32 + 0.5);
        let dx = (rf - (rf * rf - dy * dy).max(0.0).sqrt()).floor() as i32;
        let rw = (w - 2 * dx).max(1);
        rects.push(Rectangle {
            x: dx as i16,
            y: row as i16,
            width: rw as u16,
            height: 1,
        });
    }
    if h > 2 * r {
        rects.push(Rectangle {
            x: 0,
            y: r as i16,
            width: w as u16,
            height: (h - 2 * r) as u16,
        });
    }
    for i in 0..r {
        let row = h - r + i;
        let dy = i as f32 + 0.5;
        let dx = (rf - (rf * rf - dy * dy).max(0.0).sqrt()).floor() as i32;
        let rw = (w - 2 * dx).max(1);
        rects.push(Rectangle {
            x: dx as i16,
            y: row as i16,
            width: rw as u16,
            height: 1,
        });
    }
    let _ = shape::rectangles(
        conn,
        SO::SET,
        SK::BOUNDING,
        ClipOrdering::YX_BANDED,
        win,
        0,
        0,
        &rects,
    );
}

/// Override-redirect floating drag ghost popup window backed by MIT-SHM.
pub struct DragGhostPopup {
    win: Option<Window>,
    gc: u32,
    visible: bool,
    surface: ShmSurface,
    payload: Option<DragGhostPayload>,
    badge: GhostBadge,
    cur_w: u32,
    cur_h: u32,
    last_root_x: i32,
    last_root_y: i32,
    last_win_x: i32,
    last_win_y: i32,
}

impl DragGhostPopup {
    pub fn new(conn: &RustConnection) -> Self {
        Self {
            win: None,
            gc: 0,
            visible: false,
            surface: ShmSurface::new(conn),
            payload: None,
            badge: GhostBadge::None,
            cur_w: 0,
            cur_h: 0,
            last_root_x: 0,
            last_root_y: 0,
            last_win_x: i32::MIN,
            last_win_y: i32::MIN,
        }
    }

    pub fn window(&self) -> Option<Window> {
        self.win
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// Begin displaying the floating drag ghost card for `payload` at `(root_x, root_y)`.
    #[allow(clippy::too_many_arguments)]
    pub fn begin(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        depth: u8,
        scr_w: i32,
        scr_h: i32,
        scale: f32,
        root_x: i32,
        root_y: i32,
        payload: DragGhostPayload,
        icon_loader: &mut IconLoader,
        text_engine: Option<&mut TextEngine>,
        shell_text_mode: TextMode,
    ) {
        self.payload = Some(payload);
        self.badge = GhostBadge::None;
        self.last_root_x = root_x;
        self.last_root_y = root_y;
        self.render_and_sync(
            conn,
            screen_num,
            depth,
            scr_w,
            scr_h,
            scale,
            root_x,
            root_y,
            icon_loader,
            text_engine,
            shell_text_mode,
        );
    }

    /// Move the floating drag ghost smoothly to follow `(root_x, root_y)` (only re-renders
    /// SHM pixels when `badge` changes; otherwise issues a single fast `configure_window`).
    #[allow(clippy::too_many_arguments)]
    pub fn update_motion(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        depth: u8,
        scr_w: i32,
        scr_h: i32,
        scale: f32,
        root_x: i32,
        root_y: i32,
        badge: GhostBadge,
        icon_loader: &mut IconLoader,
        text_engine: Option<&mut TextEngine>,
        shell_text_mode: TextMode,
    ) {
        if !self.visible {
            return;
        }
        self.last_root_x = root_x;
        self.last_root_y = root_y;
        if badge != self.badge {
            self.badge = badge;
            self.render_and_sync(
                conn,
                screen_num,
                depth,
                scr_w,
                scr_h,
                scale,
                root_x,
                root_y,
                icon_loader,
                text_engine,
                shell_text_mode,
            );
            return;
        }
        let Some(win) = self.win else {
            return;
        };
        let (gx, gy) = compute_ghost_pos(
            root_x,
            root_y,
            self.cur_w as i32,
            self.cur_h as i32,
            scr_w,
            scr_h,
            scale,
        );
        if gx != self.last_win_x || gy != self.last_win_y {
            self.last_win_x = gx;
            self.last_win_y = gy;
            let _ = conn.configure_window(
                win,
                &ConfigureWindowAux::new()
                    .x(gx)
                    .y(gy)
                    .stack_mode(StackMode::ABOVE),
            );
            let _ = conn.flush();
        }
    }

    /// Repaint the micro-pill badge immediately when `XdndStatus` arrives without pointer motion.
    #[allow(clippy::too_many_arguments)]
    pub fn update_badge(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        depth: u8,
        scr_w: i32,
        scr_h: i32,
        scale: f32,
        badge: GhostBadge,
        icon_loader: &mut IconLoader,
        text_engine: Option<&mut TextEngine>,
        shell_text_mode: TextMode,
    ) {
        if !self.visible || badge == self.badge {
            return;
        }
        self.badge = badge;
        let rx = self.last_root_x;
        let ry = self.last_root_y;
        self.render_and_sync(
            conn,
            screen_num,
            depth,
            scr_w,
            scr_h,
            scale,
            rx,
            ry,
            icon_loader,
            text_engine,
            shell_text_mode,
        );
    }

    /// Keep the floating drag ghost above newly raised windows (e.g. after Taskbar hover-to-raise).
    pub fn raise(&self, conn: &RustConnection) {
        if self.visible {
            if let Some(win) = self.win {
                let _ = conn.configure_window(
                    win,
                    &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                );
                let _ = conn.flush();
            }
        }
    }

    /// Re-present cached pixels on X11 `Expose`.
    pub fn present_if_visible(&self, conn: &RustConnection, depth: u8) {
        if self.visible {
            if let Some(win) = self.win {
                let _ = self.surface.present(conn, win, self.gc, depth);
                let _ = conn.flush();
            }
        }
    }

    /// Hide the popup immediately and release its SHM pixel memory back to the OS.
    pub fn hide(&mut self, conn: &RustConnection) {
        if self.visible {
            if let Some(win) = self.win {
                let _ = conn.unmap_window(win);
            }
            self.visible = false;
        }
        self.payload = None;
        self.badge = GhostBadge::None;
        self.last_win_x = i32::MIN;
        self.last_win_y = i32::MIN;
        self.surface.release(conn);
        let _ = conn.flush();
    }

    /// Destroy the X11 popup window and GC on clean shutdown.
    pub fn destroy(&mut self, conn: &RustConnection) {
        self.hide(conn);
        if let Some(win) = self.win.take() {
            let _ = conn.free_gc(self.gc);
            let _ = conn.destroy_window(win);
            self.gc = 0;
            let _ = conn.flush();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_and_sync(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        depth: u8,
        scr_w: i32,
        scr_h: i32,
        scale: f32,
        root_x: i32,
        root_y: i32,
        icon_loader: &mut IconLoader,
        mut text_engine: Option<&mut TextEngine>,
        shell_text_mode: TextMode,
    ) {
        let Some(payload) = self.payload.clone() else {
            return;
        };
        let scale = scale.clamp(0.5, 4.0);
        let tok = ModernTokens::current(ThemeTarget::Shell);
        let icon_lpx = payload.icon_size_lpx.clamp(36, 64);
        let icon_px = (icon_lpx as f32 * scale).round() as i32;
        let pad = (10.0 * scale).round() as i32;
        let border_w = (1.5 * scale).round().max(1.0) as i32;
        let badge_lpx = 10.5f32;
        let count_lpx = 10.5f32;

        if let Some(eng) = text_engine.as_deref_mut() {
            eng.set_mode(shell_text_mode);
        }

        // Measure micro-pill badge if active
        let badge_label = self.badge.label();
        let (pill_w, pill_h, pill_gap, pill_text_w, pill_asc, pill_desc) =
            if let Some(label) = badge_label {
                let (tw, asc, desc, lh) = if let Some(eng) = text_engine.as_deref_mut() {
                    let tw = eng.measure_width(label, badge_lpx, scale, FontRole::UiBold);
                    let (a, d, lh) = eng.line_metrics(badge_lpx, scale, FontRole::UiBold);
                    (tw, a, d, lh)
                } else {
                    let est_w = ((label.len() as f32) * 6.5 * scale).round() as i32;
                    let est_h = (13.0 * scale).round() as i32;
                    (est_w, (10.0 * scale).round() as i32, (3.0 * scale).round() as i32, est_h)
                };
                let p_pad_x = (8.0 * scale).round() as i32;
                let p_pad_y = (3.0 * scale).round() as i32;
                let ph = (lh + p_pad_y * 2).max((20.0 * scale).round() as i32);
                let pw = (tw + p_pad_x * 2).max((48.0 * scale).round() as i32);
                let gap = (6.0 * scale).round() as i32;
                (pw, ph, gap, tw, asc, desc)
            } else {
                (0, 0, 0, 0, 0, 0)
            };

        let base_w = icon_px + pad * 2;
        let w = if badge_label.is_some() {
            base_w.max(pill_w + pad * 2)
        } else {
            base_w
        };
        let h = if badge_label.is_some() {
            pad + icon_px + pill_gap + pill_h + pad
        } else {
            pad + icon_px + pad
        };
        let card_r = ModernTokens::radius_px(tok.r_card, w, h, scale);
        let (gx, gy) = compute_ghost_pos(root_x, root_y, w, h, scr_w, scr_h, scale);

        let mut created = false;
        if self.win.is_none() {
            match create_popup_window(
                conn,
                screen_num,
                gx as i16,
                gy as i16,
                w as u16,
                h as u16,
                EventMask::EXPOSURE,
            ) {
                Ok((win, gc)) => {
                    // Mark as EWMH DnD popup and make 100% click-through via empty SK::INPUT
                    if let (Ok(Ok(wm_type)), Ok(Ok(dnd_type))) = (
                        conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE").map(|c| c.reply()),
                        conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_DND").map(|c| c.reply()),
                    ) {
                        let _ = conn.change_property32(
                            PropMode::REPLACE,
                            win,
                            wm_type.atom,
                            AtomEnum::ATOM,
                            &[dnd_type.atom],
                        );
                    }
                    let _ = shape::rectangles(
                        conn,
                        SO::SET,
                        SK::INPUT,
                        ClipOrdering::UNSORTED,
                        win,
                        0,
                        0,
                        &[],
                    );
                    self.win = Some(win);
                    self.gc = gc;
                    created = true;
                }
                Err(_) => return,
            }
        }
        let Some(win) = self.win else {
            return;
        };

        self.surface.ensure_size(conn, w as u32, h as u32);
        self.surface.clear(tok.card);

        // Subtle recessed icon backdrop tile inside the C6 Titanium Neon card
        let tile_pad = (3.0 * scale).round() as i32;
        let ix = (w - icon_px) / 2;
        let iy = pad;
        let tile_bg = if tok.is_light {
            mix_rgb(tok.card, tok.card2, 0.9)
        } else {
            mix_rgb(tok.card, tok.card2, 0.75)
        };
        let tile_r = ModernTokens::radius_px(8, icon_px + tile_pad * 2, icon_px + tile_pad * 2, scale);
        fill_rounded_rect(
            &mut self.surface,
            ix - tile_pad,
            iy - tile_pad,
            icon_px + tile_pad * 2,
            icon_px + tile_pad * 2,
            tile_r,
            tile_bg,
        );

        // Render the ACTUAL dragged icon bitmap (with shortcut arrow if present)
        if let Some(pix) = load_desktop_icon(
            icon_loader,
            payload.explorer_icons.as_deref(),
            &payload.folder_style,
            payload.trash_full,
            payload.thumbnails,
            payload.special_id.as_deref(),
            payload.is_dir,
            payload.launcher_icon.as_deref(),
            payload.launcher_is_link,
            payload.path.as_deref(),
            icon_px as u32,
        ) {
            blit_icon_centered_alpha(&mut self.surface, ix, iy, icon_px, pix, 255);
        } else {
            draw_fallback_glyph(
                &mut self.surface,
                payload.special_id.as_deref(),
                payload.is_dir,
                payload.is_launcher,
                ix,
                iy,
                icon_px,
            );
        }
        if payload.arrow && payload.shortcut_arrow {
            draw_shortcut_arrow(&mut self.surface, ix, iy, icon_px, 255);
        }

        // Crisp top specular hairline on dark C6 Titanium Neon card
        if !tok.is_light && w > card_r * 2 + 4 {
            let spec = mix_rgb(tok.card, (255, 255, 255), 0.14);
            let spec_h = (1.0 * scale).round().max(1.0) as i32;
            self.surface
                .fill_rect(card_r, border_w, w - card_r * 2, spec_h, spec);
        }

        // Accent pill count badge in top-right corner when dragging multiple items
        if payload.count > 1 {
            let count_txt = payload.count.to_string();
            let (ctw, casc, cdesc, clh) = if let Some(eng) = text_engine.as_deref_mut() {
                let tw = eng.measure_width(&count_txt, count_lpx, scale, FontRole::UiBold);
                let (a, d, lh) = eng.line_metrics(count_lpx, scale, FontRole::UiBold);
                (tw, a, d, lh)
            } else {
                let est_w = ((count_txt.len() as f32) * 7.0 * scale).round() as i32;
                let est_h = (13.0 * scale).round() as i32;
                (est_w, (10.0 * scale).round() as i32, (3.0 * scale).round() as i32, est_h)
            };
            let ch = (clh + (4.0 * scale).round() as i32).max((19.0 * scale).round() as i32);
            let cw = (ctw + (10.0 * scale).round() as i32).max(ch);
            let inset = (4.0 * scale).round() as i32;
            let cx = (w - cw - inset).max(inset);
            let cy = inset;
            let ring = (2.0 * scale).round().max(1.0) as i32;
            fill_rounded_rect(
                &mut self.surface,
                cx - ring,
                cy - ring,
                cw + ring * 2,
                ch + ring * 2,
                (ch + ring * 2) / 2,
                tok.card,
            );
            fill_rounded_rect(&mut self.surface, cx, cy, cw, ch, ch / 2, tok.accent);
            if let Some(eng) = text_engine.as_deref_mut() {
                let tx = cx + (cw - ctw) / 2;
                let ty = cy + (ch + casc - cdesc) / 2;
                self.surface.draw_text(
                    eng,
                    tx,
                    ty,
                    cx + cw,
                    &count_txt,
                    count_lpx,
                    scale,
                    FontRole::UiBold,
                    tok.accent_ink,
                );
            }
        }

        // Contextual micro-pill at bottom ("Open in app" / "Copy" / "Move" / "Move to Recycle Bin")
        if let Some(label) = badge_label {
            let px = (w - pill_w) / 2;
            let py = pad + icon_px + pill_gap;
            let pr = pill_h / 2;
            let (bg, fg, stroke) = match self.badge {
                GhostBadge::OpenInApp => (tok.accent, tok.accent_ink, None),
                GhostBadge::Move => (tok.accent_soft, tok.text, Some(tok.accent)),
                GhostBadge::Copy => (tok.card2, tok.text, Some(tok.border_strong)),
                GhostBadge::Trash => (tok.danger, (255, 255, 255), None),
                GhostBadge::None => (tok.card2, tok.text, None),
            };
            fill_rounded_rect(&mut self.surface, px, py, pill_w, pill_h, pr, bg);
            if let Some(scol) = stroke {
                let st_w = (1.0 * scale).round().max(1.0) as i32;
                stroke_rounded_rect(&mut self.surface, px, py, pill_w, pill_h, pr, st_w, scol);
            }
            if let Some(eng) = text_engine {
                let tx = px + (pill_w - pill_text_w) / 2;
                let ty = py + (pill_h + pill_asc - pill_desc) / 2;
                self.surface.draw_text(
                    eng,
                    tx,
                    ty,
                    px + pill_w,
                    label,
                    badge_lpx,
                    scale,
                    FontRole::UiBold,
                    fg,
                );
            }
        }

        // Outer border (accent-highlighted when over an accepting drop target)
        let border_col = match self.badge {
            GhostBadge::OpenInApp | GhostBadge::Move => tok.accent,
            GhostBadge::Trash => tok.danger,
            GhostBadge::Copy | GhostBadge::None => tok.border_strong,
        };
        stroke_rounded_rect(&mut self.surface, 0, 0, w, h, card_r, border_w, border_col);

        let size_changed =
            created || (w as u32 != self.cur_w) || (h as u32 != self.cur_h) || !self.visible;
        let _ = conn.configure_window(
            win,
            &ConfigureWindowAux::new()
                .x(gx)
                .y(gy)
                .width(w as u32)
                .height(h as u32)
                .stack_mode(StackMode::ABOVE),
        );
        if size_changed {
            apply_rounded_bounding_mask(conn, win, w, h, card_r);
        }
        if !self.visible {
            let _ = conn.map_window(win);
            self.visible = true;
        }
        let _ = self.surface.present(conn, win, self.gc, depth);
        let _ = conn.flush();

        self.cur_w = w as u32;
        self.cur_h = h as u32;
        self.last_win_x = gx;
        self.last_win_y = gy;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compute_ghost_pos_offsets_and_flips_near_edges() {
        // Normal interior position at 200% scale: offset = 28px bottom-right
        assert_eq!(compute_ghost_pos(500, 400, 140, 140, 3840, 2160, 2.0), (528, 428));
        // Near bottom taskbar: flips cleanly above pointer instead of colliding with taskbar
        let (gx, gy) = compute_ghost_pos(1200, 2130, 140, 180, 3840, 2160, 2.0);
        assert_eq!(gx, 1228);
        assert_eq!(gy, 2130 - 28 - 180);
        // Near right edge: flips left of pointer
        let (rx, ry) = compute_ghost_pos(3800, 500, 160, 140, 3840, 2160, 2.0);
        assert_eq!(rx, 3800 - 28 - 160);
        assert_eq!(ry, 528);
    }

    #[test]
    fn test_ghost_badge_labels() {
        let _g = crate::LocaleTestGuard::set("en");
        assert_eq!(GhostBadge::None.label(), None);
        assert_eq!(GhostBadge::OpenInApp.label(), Some("Open in app"));
        assert_eq!(GhostBadge::Copy.label(), Some("Copy"));
        assert_eq!(GhostBadge::Move.label(), Some("Move"));
        assert_eq!(GhostBadge::Trash.label(), Some("Move to Recycle Bin"));
    }
}
