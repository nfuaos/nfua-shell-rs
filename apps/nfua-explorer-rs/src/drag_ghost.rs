//! Floating override-redirect drag ghost popup & file-drag state for NFUA File Explorer.
//!
//! Renders a crisp, compositor-off-safe 24-bit TrueColor card containing the dragged item's
//! icon + filename (single item) or accent count pill (`"3 items"`), following
//! `(root_x + 14, root_y + 14)` across windows while `XdndSource` negotiates with the
//! Taskbar (hover-to-raise) and external `XdndAware` apps.

use std::path::PathBuf;

use nfua_common_rs::icon_loader::IconPixmap;
use nfua_common_rs::shm_surface::{self, ShmSurface};
use nfua_common_rs::text::{FontRole, TextEngine};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ConfigureWindowAux, ConnectionExt, EventMask, MapState, StackMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

use crate::icons::ExplorerIcons;
use crate::render::sp;
use crate::theme_pal::ExplorerPalette;

/// Armed or active pointer drag originating from a File Explorer item row/tile.
#[derive(Debug, Clone)]
pub struct PendingFileDrag {
    /// Entry index that received `ButtonPress`.
    pub pressed_idx: usize,
    /// If `true`, collapse multi-selection to `pressed_idx` on `ButtonRelease` when drag never started.
    pub collapse_on_release: bool,
    /// If `true`, trigger slow-click inline rename on `ButtonRelease` when drag never started.
    pub rename_on_release: bool,
    /// Window-local pointer origin at `ButtonPress`.
    pub start_mx: i32,
    pub start_my: i32,
    /// Real filesystem paths carried by this drag.
    pub paths: Vec<PathBuf>,
    /// Primary item display name & icon metadata for the floating drag ghost card.
    pub primary_name: String,
    pub primary_icon: String,
    pub primary_is_image: bool,
    pub primary_path: PathBuf,
    /// Becomes `true` once pointer movement crosses the drag threshold.
    pub active: bool,
    /// Dragged out of an archive: (archive, folder inside it, members). The members are staged as
    /// real files when the drag starts, and `paths` then points at the staged copies.
    pub archive_src: Option<(PathBuf, String, Vec<String>)>,
    /// `archive_src` has been staged into `paths`.
    pub staged: bool,
}

/// Override-redirect X11 popup card following the pointer during file drag-and-drop.
pub struct FileDragGhost {
    win: Option<(Window, u32)>,
    surf: Option<ShmSurface>,
    w: i32,
    h: i32,
}

impl FileDragGhost {
    pub fn new() -> Self {
        Self {
            win: None,
            surf: None,
            w: 0,
            h: 0,
        }
    }

    pub fn window(&self) -> Option<Window> {
        self.win.map(|(w, _)| w)
    }

    /// Render and map the floating drag ghost at `(rx + 14, ry + 14)`, returning its X11 `Window`.
    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        conn: &RustConnection,
        screen_num: usize,
        depth: u8,
        text: &mut TextEngine,
        icons: &mut ExplorerIcons,
        pal: &ExplorerPalette,
        drag: &PendingFileDrag,
        rx: i32,
        ry: i32,
        scale: f32,
    ) -> Option<Window> {
        let count = drag.paths.len().max(1);
        let pad_x = sp(8, scale).max(6);
        let gap = sp(7, scale).max(5);
        let ico_px = sp(24, scale).max(16) as u32;
        let h = sp(36, scale).max(28);

        let icon: Option<IconPixmap> = if drag.primary_is_image {
            icons
                .load_thumb(&drag.primary_path, ico_px)
                .or_else(|| icons.load(&drag.primary_icon, ico_px))
        } else {
            icons.load(&drag.primary_icon, ico_px)
        }
        .or_else(|| icons.load("folder", ico_px));

        let label_font = 11.5_f32;
        let pill_font = 11.0_f32;
        let pill_pad_x = sp(8, scale).max(6);
        let pill_h = sp(22, scale).max(18);

        let (w, pill_text, pill_w, single_label) = if count > 1 {
            let pt = format!("{count} items");
            let tw = text.measure_width(&pt, pill_font, scale, FontRole::UiBold);
            let pw = tw + pill_pad_x * 2;
            let total_w = (pad_x + ico_px as i32 + gap + pw + pad_x)
                .clamp(sp(96, scale), sp(260, scale));
            (total_w, pt, pw, String::new())
        } else {
            let max_label_w = sp(200, scale);
            let elided = text.elide_right(
                &drag.primary_name,
                max_label_w,
                label_font,
                scale,
                FontRole::UiRegular,
            );
            let lw = text.measure_width(&elided, label_font, scale, FontRole::UiRegular);
            let total_w = (pad_x + ico_px as i32 + gap + lw + pad_x + sp(2, scale))
                .clamp(sp(96, scale), sp(280, scale));
            (total_w, String::new(), 0, elided)
        };

        let scr = &conn.setup().roots[screen_num];
        let x = (rx + 14).clamp(0, (i32::from(scr.width_in_pixels) - w).max(0));
        let y = (ry + 14).clamp(0, (i32::from(scr.height_in_pixels) - h).max(0));
        self.w = w;
        self.h = h;

        if self.win.is_none() {
            let Ok((win, gc)) = shm_surface::create_popup_window(
                conn,
                screen_num,
                x as i16,
                y as i16,
                w as u16,
                h as u16,
                EventMask::NO_EVENT,
            ) else {
                return None;
            };
            self.win = Some((win, gc));
            self.surf = Some(ShmSurface::new(conn));
        }

        if let Some(ref mut surf) = self.surf {
            surf.ensure_size(conn, w as u32, h as u32);
            surf.clear(pal.dialog);
            let border_t = sp(1, scale).max(1);
            surf.stroke_rect(0, 0, w, h, border_t, pal.accent);

            if let Some(ref ic) = icon {
                let ix = pad_x + ((ico_px as i32 - ic.w as i32) / 2);
                let iy = (h - ic.h as i32) / 2;
                surf.blit_icon(ix, iy, ic);
            }

            let content_x = pad_x + ico_px as i32 + gap;
            let clip_x = (w - pad_x).max(content_x);
            if count > 1 {
                let py = (h - pill_h) / 2;
                let clamped_pw = pill_w.min((clip_x - content_x).max(1));
                surf.fill_rect(content_x, py, clamped_pw, pill_h, pal.accent);
                let (asc, desc, _) = text.line_metrics(pill_font, scale, FontRole::UiBold);
                let baseline = py + (pill_h + asc - desc) / 2;
                surf.draw_text(
                    text,
                    content_x + pill_pad_x,
                    baseline,
                    content_x + clamped_pw - sp(2, scale),
                    &pill_text,
                    pill_font,
                    scale,
                    FontRole::UiBold,
                    pal.on_accent,
                );
            } else {
                let (asc, desc, _) = text.line_metrics(label_font, scale, FontRole::UiRegular);
                let baseline = (h + asc - desc) / 2;
                surf.draw_text(
                    text,
                    content_x,
                    baseline,
                    clip_x,
                    &single_label,
                    label_font,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }
        }

        if let Some((win, gc)) = self.win {
            let _ = conn.configure_window(
                win,
                &ConfigureWindowAux::new()
                    .x(x)
                    .y(y)
                    .width(w as u32)
                    .height(h as u32)
                    .stack_mode(StackMode::ABOVE),
            );
            if let Some(ref surf) = self.surf {
                let _ = surf.present(conn, win, gc, depth);
            }
            let _ = conn.map_window(win);
            if let Some(ref surf) = self.surf {
                let _ = surf.present(conn, win, gc, depth);
            }
            let _ = conn.flush();
            return Some(win);
        }
        None
    }

    /// Move the floating drag ghost smoothly to `(rx + 14, ry + 14)` and keep it above all windows.
    pub fn move_to(&self, conn: &RustConnection, screen_num: usize, rx: i32, ry: i32) {
        let Some((win, _)) = self.win else { return };
        let scr = &conn.setup().roots[screen_num];
        let x = (rx + 14).clamp(0, (i32::from(scr.width_in_pixels) - self.w).max(0));
        let y = (ry + 14).clamp(0, (i32::from(scr.height_in_pixels) - self.h).max(0));
        let _ = conn.configure_window(
            win,
            &ConfigureWindowAux::new()
                .x(x)
                .y(y)
                .stack_mode(StackMode::ABOVE),
        );
        let _ = conn.flush();
    }

    /// Unmap, destroy, and release SHM memory for the floating drag ghost immediately.
    pub fn hide(&mut self, conn: &RustConnection) {
        if let Some(mut surf) = self.surf.take() {
            surf.release(conn);
        }
        if let Some((win, gc)) = self.win.take() {
            let _ = conn.unmap_window(win);
            let _ = conn.free_gc(gc);
            let _ = conn.destroy_window(win);
            let _ = conn.flush();
        }
        self.w = 0;
        self.h = 0;
    }
}

/// Returns `true` when `self_win` (or its WM reparent frame) is the topmost viewable
/// `InputOutput` window under root coordinates `(rx, ry)`, ignoring `ghost_win`.
///
/// Correctly returns `false` both when the pointer is outside Explorer's bounds AND when
/// an external app (e.g. raised by hovering the NFUA Taskbar) is stacked above Explorer.
pub fn topmost_is_self(
    conn: &RustConnection,
    root: Window,
    self_win: Window,
    ghost_win: Option<Window>,
    rx: i32,
    ry: i32,
) -> bool {
    let mut toplevel = self_win;
    for _ in 0..8 {
        let Ok(Ok(tree)) = conn.query_tree(toplevel).map(|c| c.reply()) else {
            break;
        };
        if tree.parent == root || tree.parent == 0 {
            break;
        }
        toplevel = tree.parent;
    }

    let Ok(Ok(root_tree)) = conn.query_tree(root).map(|c| c.reply()) else {
        return false;
    };

    for &child in root_tree.children.iter().rev() {
        if Some(child) == ghost_win {
            continue;
        }
        let Ok(Ok(attrs)) = conn.get_window_attributes(child).map(|c| c.reply()) else {
            continue;
        };
        if attrs.map_state != MapState::VIEWABLE || attrs.class == WindowClass::INPUT_ONLY {
            continue;
        }
        let Ok(Ok(geom)) = conn.get_geometry(child).map(|c| c.reply()) else {
            continue;
        };
        let cx = i32::from(geom.x);
        let cy = i32::from(geom.y);
        let cw = i32::from(geom.width);
        let ch = i32::from(geom.height);
        if rx >= cx && rx < cx + cw && ry >= cy && ry < cy + ch {
            return child == toplevel;
        }
    }
    false
}
