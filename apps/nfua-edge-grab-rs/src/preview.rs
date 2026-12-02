//! Vertical-maximize snap preview overlay: 4 override-redirect border strips
//! rendered via `nfua_common_rs::shm_surface::ShmSurface` (`#9ec9f0` outline).
//!
//! - Uses 4 thin InputOutput windows named `"edge-grab-preview"` matching the
//!   exact contract tested by `multimon.sh`, `snaptest.sh`, and `pressgrab.sh`.
//! - Works identically with xfwm4 compositor OFF (zero interior occlusion, zero flicker).
//! - Allocates MIT-SHM backbuffers only while shown and releases them immediately on hide.

use nfua_common_rs::shm_surface::{create_popup_window, ShmSurface};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt, EventMask, PropMode, StackMode, Window,
};
use x11rb::rust_connection::RustConnection;

/// Exact NFUA vertical-maximize outline color (`#9ec9f0`, light blue).
pub const PREVIEW_COLOR_RGB: (u8, u8, u8) = (0x9e, 0xc9, 0xf0);

struct PreviewBar {
    win: Window,
    gc: u32,
    surface: ShmSurface,
}

pub struct SnapPreview {
    bars: [PreviewBar; 4],
    depth: u8,
    shown: bool,
    last_rect: Option<(i32, i32, i32, i32, i32)>,
}

impl SnapPreview {
    pub fn create(conn: &RustConnection, screen_num: usize) -> Result<Self, String> {
        let depth = conn.setup().roots[screen_num].root_depth;
        let mut vec = Vec::with_capacity(4);
        for _ in 0..4 {
            let (win, gc) =
                create_popup_window(conn, screen_num, 0, 0, 1, 1, EventMask::EXPOSURE)?;
            let _ = conn.change_property(
                PropMode::REPLACE,
                win,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                8,
                b"edge-grab-preview".len() as u32,
                b"edge-grab-preview",
            );
            let cls = b"edge-grab-preview\0edge-grab-preview\0";
            let _ = conn.change_property(
                PropMode::REPLACE,
                win,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                8,
                cls.len() as u32,
                cls,
            );
            vec.push(PreviewBar {
                win,
                gc,
                surface: ShmSurface::new(conn),
            });
        }
        let bars: [PreviewBar; 4] = vec
            .try_into()
            .map_err(|_| "failed to construct 4 preview bars".to_string())?;
        Ok(Self {
            bars,
            depth,
            shown: false,
            last_rect: None,
        })
    }

    pub fn is_shown(&self) -> bool {
        self.shown
    }

    pub fn owns_window(&self, w: Window) -> bool {
        self.bars.iter().any(|b| b.win == w)
    }

    pub fn show(&mut self, conn: &RustConnection, x: i32, y: i32, w: i32, h: i32, outline: i32) {
        let t = outline.max(1);
        let w = w.max(1);
        let h = h.max(1);
        let key = (x, y, w, h, t);
        if self.shown && self.last_rect == Some(key) {
            return;
        }
        let rects = [
            (x, y, w, t),
            (x, y + h - t, w, t),
            (x, y, t, h),
            (x + w - t, y, t, h),
        ];
        for (bar, &(rx, ry, rw, rh)) in self.bars.iter_mut().zip(rects.iter()) {
            let rw = rw.max(1);
            let rh = rh.max(1);
            let _ = conn.configure_window(
                bar.win,
                &ConfigureWindowAux::new()
                    .x(rx)
                    .y(ry)
                    .width(rw as u32)
                    .height(rh as u32)
                    .stack_mode(StackMode::ABOVE),
            );
            bar.surface.ensure_size(conn, rw as u32, rh as u32);
            bar.surface.clear(PREVIEW_COLOR_RGB);
            let _ = conn.map_window(bar.win);
            let _ = bar.surface.present(conn, bar.win, bar.gc, self.depth);
        }
        self.shown = true;
        self.last_rect = Some(key);
        let _ = conn.flush();
    }

    pub fn handle_expose(&self, conn: &RustConnection, win: Window) -> bool {
        if !self.shown {
            return false;
        }
        for bar in &self.bars {
            if bar.win == win {
                let _ = bar.surface.present(conn, bar.win, bar.gc, self.depth);
                return true;
            }
        }
        false
    }

    pub fn hide(&mut self, conn: &RustConnection) {
        if !self.shown {
            return;
        }
        for bar in &mut self.bars {
            let _ = conn.unmap_window(bar.win);
            bar.surface.release(conn);
        }
        self.shown = false;
        self.last_rect = None;
        let _ = conn.flush();
    }

    pub fn destroy(&mut self, conn: &RustConnection) {
        for bar in &mut self.bars {
            bar.surface.release(conn);
            let _ = conn.free_gc(bar.gc);
            let _ = conn.destroy_window(bar.win);
        }
        self.shown = false;
        self.last_rect = None;
    }
}
