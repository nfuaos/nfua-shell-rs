//! Idle park: a still desktop gives its 33 MB 4K backbuffer back to the OS.
//!
//! After [`park_after`] without any work, the composed frame goes into a server-side X `Pixmap`
//! that becomes the window's background, and the MIT-SHM surface is released. The X server then
//! repaints every exposure by itself (windows dragged over the desktop wake nothing here), and the
//! daemon's RSS drops by a whole frame. The first event that needs drawing reads the frame back
//! into a fresh surface, byte for byte as it was, and frees the pixmap again.
//!
//! Anything that fails (no memory for the pixmap, a lost reply) leaves or puts the surface back:
//! parking is an optimisation, never a requirement. `NFUA_DESKTOP_PARK_MS=0` turns it off.

use std::time::Duration;

use nfua_common_rs::shm_surface::{self, ShmSurface};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    BackPixmap, ChangeWindowAttributesAux, ConnectionExt, ImageFormat, Pixmap, Window,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

/// Quiet time before a still desktop parks its backbuffer.
pub const DEFAULT_PARK_AFTER: Duration = Duration::from_secs(3);

/// Rows per `GetImage` reply when reading the frame back: 128 rows of a 4K frame are ~2 MB,
/// above glibc's 1 MB mmap threshold, so every reply buffer is unmapped the moment it is copied.
const READBACK_ROWS: u32 = 128;

/// The park delay: `NFUA_DESKTOP_PARK_MS` (0 = never park) or [`DEFAULT_PARK_AFTER`].
pub fn park_after() -> Option<Duration> {
    parse_park_ms(std::env::var("NFUA_DESKTOP_PARK_MS").ok().as_deref())
}

fn parse_park_ms(v: Option<&str>) -> Option<Duration> {
    match v.map(str::trim).filter(|s| !s.is_empty()) {
        None => Some(DEFAULT_PARK_AFTER),
        Some(s) => match s.parse::<u64>() {
            Ok(0) => None,
            Ok(ms) => Some(Duration::from_millis(ms.max(250))),
            Err(_) => Some(DEFAULT_PARK_AFTER),
        },
    }
}

/// The parked frame: a server-side pixmap of the window's size.
pub struct IdlePark {
    pixmap: Option<(Pixmap, u32, u32)>,
    parks: u64,
}

impl IdlePark {
    pub fn new() -> Self {
        Self { pixmap: None, parks: 0 }
    }

    pub fn is_parked(&self) -> bool {
        self.pixmap.is_some()
    }

    /// How many times the frame was parked since start.
    pub fn parks(&self) -> u64 {
        self.parks
    }

    /// Move the composed frame into a background pixmap of `win` and release `surface`.
    /// `false`: nothing changed, the surface is still there.
    pub fn park(
        &mut self,
        conn: &RustConnection,
        win: Window,
        gc: u32,
        depth: u8,
        surface: &mut ShmSurface,
    ) -> bool {
        if self.pixmap.is_some() || !surface.is_allocated() {
            return false;
        }
        let (w, h) = (surface.width(), surface.height());
        if w == 0 || h == 0 || w > u16::MAX as u32 || h > u16::MAX as u32 {
            return false;
        }
        let Ok(pm) = conn.generate_id() else {
            return false;
        };
        let created = conn
            .create_pixmap(depth, pm, win, w as u16, h as u16)
            .map(|c| c.check().is_ok())
            .unwrap_or(false);
        if !created {
            return false;
        }
        // `present` waits until the server has read the whole frame (ShmPutImage + sync).
        let copied = surface.present(conn, pm, gc, depth).is_ok() && conn.sync().is_ok();
        let set_bg = copied
            && conn
                .change_window_attributes(win, &ChangeWindowAttributesAux::new().background_pixmap(pm))
                .map(|c| c.check().is_ok())
                .unwrap_or(false);
        if !set_bg {
            let _ = conn.free_pixmap(pm);
            let _ = conn.flush();
            return false;
        }
        surface.release(conn);
        shm_surface::trim_heap();
        self.pixmap = Some((pm, w, h));
        self.parks += 1;
        true
    }

    /// Bring the parked frame back into `surface` and free the pixmap. `false`: the frame could not
    /// be read back; the surface is allocated anyway and the caller must repaint it whole.
    pub fn unpark(&mut self, conn: &RustConnection, win: Window, surface: &mut ShmSurface) -> bool {
        let Some((pm, w, h)) = self.pixmap.take() else {
            return true;
        };
        surface.ensure_size(conn, w, h);
        let ok = read_back(conn, pm, w, h, surface.pixels_mut());
        let _ = conn.change_window_attributes(
            win,
            &ChangeWindowAttributesAux::new().background_pixmap(BackPixmap::NONE),
        );
        let _ = conn.free_pixmap(pm);
        let _ = conn.flush();
        shm_surface::trim_heap();
        ok
    }
}

impl Default for IdlePark {
    fn default() -> Self {
        Self::new()
    }
}

/// Read `pm` (`w × h`) into the BGRA buffer `dst`, band by band.
fn read_back(conn: &RustConnection, pm: Pixmap, w: u32, h: u32, dst: &mut [u8]) -> bool {
    let row_bytes = w as usize * 4;
    if dst.len() < row_bytes * h as usize {
        return false;
    }
    let mut y = 0u32;
    while y < h {
        let rows = READBACK_ROWS.min(h - y);
        let Ok(reply) = conn
            .get_image(ImageFormat::Z_PIXMAP, pm, 0, y as i16, w as u16, rows as u16, !0)
            .map_err(|_| ())
            .and_then(|c| c.reply().map_err(|_| ()))
        else {
            return false;
        };
        let start = y as usize * row_bytes;
        if !copy_band(&reply.data, &mut dst[start..start + rows as usize * row_bytes], row_bytes) {
            return false;
        }
        y += rows;
    }
    true
}

/// Copy one `GetImage` band (32 bits per pixel, unpadded 4K rows) into `dst`. The X server does not
/// keep the alpha byte of a depth-24 drawable: every desktop pixel is opaque, so it becomes 255.
fn copy_band(src: &[u8], dst: &mut [u8], row_bytes: usize) -> bool {
    if src.len() != dst.len() || row_bytes == 0 || !dst.len().is_multiple_of(row_bytes) {
        return false;
    }
    for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0.iter()) {
        d[..3].copy_from_slice(&s[..3]);
        d[3] = 255;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn park_delay_defaults_to_three_seconds_and_zero_turns_it_off() {
        assert_eq!(parse_park_ms(None), Some(DEFAULT_PARK_AFTER));
        assert_eq!(parse_park_ms(Some("")), Some(DEFAULT_PARK_AFTER));
        assert_eq!(parse_park_ms(Some("0")), None);
        assert_eq!(parse_park_ms(Some(" 1500 ")), Some(Duration::from_millis(1500)));
        // Never a busy park/unpark loop.
        assert_eq!(parse_park_ms(Some("5")), Some(Duration::from_millis(250)));
        assert_eq!(parse_park_ms(Some("soon")), Some(DEFAULT_PARK_AFTER));
    }

    #[test]
    fn readback_band_keeps_colour_and_makes_alpha_opaque() {
        // What GetImage returns for a depth-24 pixmap: BGR + an undefined pad byte.
        let src = [10u8, 20, 30, 0, 40, 50, 60, 0x7f, 1, 2, 3, 255, 4, 5, 6, 9];
        let mut dst = [0u8; 16];
        assert!(copy_band(&src, &mut dst, 8));
        assert_eq!(dst, [10, 20, 30, 255, 40, 50, 60, 255, 1, 2, 3, 255, 4, 5, 6, 255]);
    }

    #[test]
    fn readback_band_refuses_a_short_or_padded_reply() {
        let mut dst = [0u8; 16];
        assert!(!copy_band(&[0u8; 12], &mut dst, 8), "short reply");
        assert!(!copy_band(&[0u8; 20], &mut dst, 8), "padded rows");
        assert_eq!(dst, [0u8; 16], "nothing half-written");
    }

    #[test]
    fn a_fresh_park_is_not_parked() {
        let p = IdlePark::default();
        assert!(!p.is_parked());
        assert_eq!(p.parks(), 0);
    }
}
