//! Reusable X11 MIT-SHM 24-bit TrueColor surface, compositor-off popup hygiene,
//! premultiplied icon/thumbnail downscaling, physical X11 keycode resolution
//! (layout-independent US + Ukrainian shortcuts), and strict HiDPI scale detection.

use crate::text::{FontRole, TextEngine};
use std::collections::HashMap;
use std::env;
use x11rb::connection::Connection;
use x11rb::protocol::shm;
use x11rb::protocol::xproto::{
    self, BackPixmap, ConnectionExt, CreateWindowAux, EventMask, Gravity, ImageFormat, Window,
    WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

/// Canonical outer-square cyan-blue for the 3×3 NFUA emblem (`#38bdf8`, matching `nfua-emblem.svg`).
pub const NFUA_LOGO_BLUE: (u8, u8, u8) = (0x38, 0xbd, 0xf8);
/// Canonical center-square gold-yellow for the 3×3 NFUA emblem (`#ffd700`, matching `nfua-emblem.svg`).
pub const NFUA_LOGO_YELLOW: (u8, u8, u8) = (0xff, 0xd7, 0x00);

// ---------------------------------------------------------------------------
// Strict HiDPI scale detection following FONT-AND-X11-GUIDE.md
// ---------------------------------------------------------------------------

/// Detect display scale factor following the exact NFUA OS priority order:
/// 1. `NFUA_SCALE_FACTOR` -> `NFUA_SCALE`
/// 2. `QT_SCREEN_SCALE_FACTORS` (`"2"` or `"HDMI-0=2;DP-0=1"`) -> `QT_SCALE_FACTOR`
/// 3. `GDK_SCALE` * `GDK_DPI_SCALE` (when explicit non-1.0 or `GDK_DPI_SCALE` is set; a bare
///    `GDK_SCALE=1` never masks XSETTINGS fractional `/Xft/DPI` like 125%/150%/175%!)
/// 4. XSETTINGS `/Gdk/WindowScalingFactor` * (normalized `/Xft/DPI` / `96.0`)
///    where `/Xft/DPI > 1000.0` is divided by `1024.0`.
/// 5. X11 root `RESOURCE_MANAGER` `Xft.dpi` (when explicitly non-96 DPI, e.g. `120` = 1.25x,
///    `144` = 1.5x, `168` = 1.75x, `192` = 2.0x).
/// 6. `~/.config/nfua/shell/scale.json` (`scale` number, e.g. `1.25`, `1.5`, `1.75`, `2.0`)
/// Never trusts bogus RandR EDID physical mm.
pub fn detect_scale_strict(conn: Option<&RustConnection>, screen_num: usize) -> f32 {
    if let Ok(v) = env::var("NFUA_SCALE_FACTOR") {
        if let Some(s) = parse_positive_scale(&v) {
            return s;
        }
    }
    if let Ok(v) = env::var("NFUA_SCALE") {
        if let Some(s) = parse_positive_scale(&v) {
            return s;
        }
    }
    if let Ok(v) = env::var("QT_SCREEN_SCALE_FACTORS") {
        if let Some(s) = parse_qt_screen_factors(&v) {
            return s;
        }
    }
    if let Ok(v) = env::var("QT_SCALE_FACTOR") {
        if let Some(s) = parse_positive_scale(&v) {
            return s;
        }
    }
    let gdk_scale = env::var("GDK_SCALE")
        .ok()
        .and_then(|v| parse_positive_scale(&v));
    let gdk_dpi = env::var("GDK_DPI_SCALE")
        .ok()
        .and_then(|v| parse_positive_scale(&v));
    if let Some(gs) = gdk_scale {
        let combined = (gs * gdk_dpi.unwrap_or(1.0)).clamp(0.5, 4.0);
        // Only short-circuit when GDK explicitly requests a non-1.0 scale or sets GDK_DPI_SCALE;
        // a bare GDK_SCALE=1 (common on Xfce) must still allow fractional XSETTINGS /Xft/DPI!
        if gdk_dpi.is_some() || (combined - 1.0).abs() > 0.01 {
            return combined;
        }
    } else if let Some(gd) = gdk_dpi {
        if (gd - 1.0).abs() > 0.01 {
            return gd.clamp(0.5, 4.0);
        }
    }

    if let Some(c) = conn {
        if let Some((win_scale, xft_dpi)) = read_xsettings_scale(c, screen_num) {
            let norm_dpi = normalize_xft_dpi(xft_dpi);
            let combined = win_scale * (norm_dpi / 96.0);
            if combined.is_finite() && combined > 0.25 {
                return combined.clamp(0.5, 4.0);
            }
        }
        if let Some(s) = read_resource_manager_scale(c, screen_num) {
            return s;
        }
    }

    if let Some(s) = read_shell_scale_json() {
        return s;
    }
    1.0
}

/// Parse `Xft.dpi` from an X11 `RESOURCE_MANAGER` string, returning a scale factor when
/// explicitly non-96 DPI (e.g. `120` -> `1.25`, `144` -> `1.5`, `168` -> `1.75`, `192` -> `2.0`).
fn parse_resource_manager_xft_scale(text: &str) -> Option<f32> {
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('!') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.trim().eq_ignore_ascii_case("Xft.dpi") {
                if let Ok(raw) = v.trim().parse::<f32>() {
                    let dpi = normalize_xft_dpi(raw);
                    if dpi.is_finite() && (48.0..=480.0).contains(&dpi) && (dpi - 96.0).abs() > 1.0 {
                        return Some((dpi / 96.0).clamp(0.5, 4.0));
                    }
                }
            }
        }
    }
    None
}

fn read_resource_manager_scale(conn: &RustConnection, screen_num: usize) -> Option<f32> {
    let root = conn.setup().roots.get(screen_num)?.root;
    let rep = conn
        .get_property(
            false,
            root,
            xproto::AtomEnum::RESOURCE_MANAGER,
            xproto::AtomEnum::STRING,
            0,
            16384,
        )
        .ok()?
        .reply()
        .ok()?;
    let text = String::from_utf8_lossy(&rep.value);
    parse_resource_manager_xft_scale(&text)
}

/// Read configured scale from `~/.config/nfua/shell/scale.json` (`{"scale": 1.25}`).
fn read_shell_scale_json() -> Option<f32> {
    let p = crate::paths::shell_file("scale.json");
    let map = crate::config::read(&p);
    let raw = map.get("scale")?;
    let val = raw
        .as_f64()
        .map(|f| f as f32)
        .or_else(|| raw.as_str().and_then(parse_positive_scale))?;
    if val.is_finite() && (0.5..=4.0).contains(&val) {
        Some(val)
    } else {
        None
    }
}

/// Normalize XSETTINGS `/Xft/DPI` (1024ths of a DPI, e.g. `98304` -> `96.0`).
pub fn normalize_xft_dpi(raw: f32) -> f32 {
    if !raw.is_finite() || raw <= 0.0 {
        96.0
    } else if raw > 1000.0 {
        raw / 1024.0
    } else {
        raw
    }
}

fn parse_positive_scale(s: &str) -> Option<f32> {
    let v: f32 = s.trim().parse().ok()?;
    if v.is_finite() && (0.5..=4.0).contains(&v) {
        Some(v)
    } else {
        None
    }
}

fn parse_qt_screen_factors(raw: &str) -> Option<f32> {
    for part in raw.split(';') {
        let val = part.split_once('=').map(|(_, r)| r).unwrap_or(part).trim();
        if let Some(s) = parse_positive_scale(val) {
            return Some(s);
        }
    }
    None
}

fn read_xsettings_scale(conn: &RustConnection, screen_num: usize) -> Option<(f32, f32)> {
    let sel_name = format!("_XSETTINGS_S{screen_num}");
    let sel_atom = conn.intern_atom(false, sel_name.as_bytes()).ok()?.reply().ok()?.atom;
    let owner = conn.get_selection_owner(sel_atom).ok()?.reply().ok()?.owner;
    if owner == 0 {
        return None;
    }
    let prop_atom = conn.intern_atom(false, b"_XSETTINGS_SETTINGS").ok()?.reply().ok()?.atom;
    let reply = conn
        .get_property(false, owner, prop_atom, prop_atom, 0, 16384)
        .ok()?
        .reply()
        .ok()?;
    let data = &reply.value;
    if data.len() < 12 {
        return None;
    }
    let le = data[0] == 0;
    let read_u16 = |off: usize| -> u16 {
        if le {
            u16::from_le_bytes([data[off], data[off + 1]])
        } else {
            u16::from_be_bytes([data[off], data[off + 1]])
        }
    };
    let read_i32 = |off: usize| -> i32 {
        if le {
            i32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
        } else {
            i32::from_be_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
        }
    };
    let count = read_i32(8).max(0) as usize;
    let mut pos = 12usize;
    let mut win_scale = 1.0f32;
    let mut xft_dpi = 96.0f32;
    let mut found = false;

    for _ in 0..count {
        if pos + 4 > data.len() {
            break;
        }
        let kind = data[pos];
        let name_len = read_u16(pos + 2) as usize;
        pos += 4;
        if pos + name_len > data.len() {
            break;
        }
        let name = String::from_utf8_lossy(&data[pos..pos + name_len]).into_owned();
        pos += (name_len + 3) & !3;
        pos += 4; // last-change-serial
        if pos > data.len() {
            break;
        }
        match kind {
            0 => {
                // Integer
                if pos + 4 > data.len() {
                    break;
                }
                let val = read_i32(pos);
                pos += 4;
                if name == "Gdk/WindowScalingFactor" && val > 0 {
                    win_scale = val as f32;
                    found = true;
                } else if name == "Xft/DPI" && val > 0 {
                    xft_dpi = val as f32;
                    found = true;
                }
            }
            1 => {
                // String
                if pos + 4 > data.len() {
                    break;
                }
                let slen = read_i32(pos).max(0) as usize;
                pos += 4 + ((slen + 3) & !3);
            }
            2 => {
                // Color (4 x u16)
                pos += 8;
            }
            _ => break,
        }
    }
    if found {
        Some((win_scale, xft_dpi))
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Physical X11 Keycode Resolver (XKB group 0 — US + Ukrainian layout safe!)
// ---------------------------------------------------------------------------

/// Maps X11 keysyms (group 0, base/unshifted layout) to physical X11 keycodes so
/// hotkeys and navigation work identically on US and Ukrainian layouts.
#[derive(Debug, Clone)]
pub struct PhysicalKeys {
    sym_to_code: HashMap<u32, u8>,
    code_to_sym: [u32; 256],
    code_to_shift: [u32; 256],
}

impl Default for PhysicalKeys {
    fn default() -> Self {
        Self {
            sym_to_code: HashMap::new(),
            code_to_sym: [0; 256],
            code_to_shift: [0; 256],
        }
    }
}

impl PhysicalKeys {
    pub fn from_connection(conn: &RustConnection) -> Self {
        let min_kc = conn.setup().min_keycode;
        let max_kc = conn.setup().max_keycode;
        let count = max_kc.saturating_sub(min_kc).saturating_add(1);
        let mut sym_to_code = HashMap::new();
        let mut code_to_sym = [0u32; 256];
        let mut code_to_shift = [0u32; 256];
        if let Ok(cookie) = conn.get_keyboard_mapping(min_kc, count) {
            if let Ok(rep) = cookie.reply() {
                let per = rep.keysyms_per_keycode as usize;
                if per > 0 {
                    for i in 0..count as usize {
                        let kc = min_kc + i as u8;
                        // Column 0 = base group-0 keysym (layout-independent physical key!)
                        let base_idx = i * per;
                        if let Some(&sym) = rep.keysyms.get(base_idx) {
                            if sym != 0 {
                                code_to_sym[kc as usize] = sym;
                                sym_to_code.entry(sym).or_insert(kc);
                            }
                        }
                        // Column 1 = shifted group-0 keysym
                        if per > 1 {
                            if let Some(&sym1) = rep.keysyms.get(base_idx + 1) {
                                if sym1 != 0 {
                                    code_to_shift[kc as usize] = sym1;
                                    sym_to_code.entry(sym1).or_insert(kc);
                                }
                            }
                        }
                    }
                }
            }
        }
        Self {
            sym_to_code,
            code_to_sym,
            code_to_shift,
        }
    }

    pub fn code_for_keysym(&self, keysym: u32) -> Option<u8> {
        self.sym_to_code.get(&keysym).copied()
    }

    pub fn is_keycode(&self, detail: u8, keysym: u32) -> bool {
        self.sym_to_code.get(&keysym).copied() == Some(detail)
    }

    pub fn group0_keysym(&self, detail: u8) -> u32 {
        self.code_to_sym[detail as usize]
    }

    pub fn shifted_keysym(&self, detail: u8, shift: bool) -> u32 {
        if shift {
            let s = self.code_to_shift[detail as usize];
            if s != 0 {
                return s;
            }
        }
        self.code_to_sym[detail as usize]
    }
}

// Standard X11 keysyms (group 0)
pub const XK_TAB: u32 = 0xff09;
pub const XK_RETURN: u32 = 0xff0d;
pub const XK_ESCAPE: u32 = 0xff1b;
pub const XK_DELETE: u32 = 0xffff;
pub const XK_HOME: u32 = 0xff50;
pub const XK_LEFT: u32 = 0xff51;
pub const XK_UP: u32 = 0xff52;
pub const XK_RIGHT: u32 = 0xff53;
pub const XK_DOWN: u32 = 0xff54;
pub const XK_END: u32 = 0xff57;
pub const XK_SPACE: u32 = 0x0020;
pub const XK_ALT_L: u32 = 0xffe9;
pub const XK_ALT_R: u32 = 0xffea;
pub const XK_SUPER_L: u32 = 0xffeb;
pub const XK_SUPER_R: u32 = 0xffec;

// ---------------------------------------------------------------------------
// Compositor-off 24-bit TrueColor Popup Window helper
// ---------------------------------------------------------------------------

/// Create an override-redirect, non-focus-stealing, compositor-off-safe X11 popup window
/// matching the screen root visual (`background_pixmap = None`, `bit_gravity = NorthWest`).
pub fn create_popup_window(
    conn: &RustConnection,
    screen_num: usize,
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    event_mask: EventMask,
) -> Result<(Window, u32), String> {
    let screen = &conn.setup().roots[screen_num];
    let win = conn.generate_id().map_err(|e| format!("generate_id: {e}"))?;
    let gc = conn.generate_id().map_err(|e| format!("generate_id gc: {e}"))?;

    let aux = CreateWindowAux::new()
        .background_pixmap(BackPixmap::NONE)
        .bit_gravity(Gravity::NORTH_WEST)
        .override_redirect(1)
        .save_under(1)
        .event_mask(event_mask);

    conn.create_window(
        screen.root_depth,
        win,
        screen.root,
        x,
        y,
        width.max(1),
        height.max(1),
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &aux,
    )
    .map_err(|e| format!("create_window: {e}"))?;

    conn.create_gc(gc, win, &xproto::CreateGCAux::new().graphics_exposures(0))
        .map_err(|e| format!("create_gc: {e}"))?;

    Ok((win, gc))
}

// ---------------------------------------------------------------------------
// X11 MIT-SHM Backbuffer (releases SHM segment immediately on `release()` / Drop)
// ---------------------------------------------------------------------------

struct ShmBacking {
    ptr: *mut u8,
    len: usize,
    seg: u32,
}

/// Reusable BGRA32 X11 MIT-SHM surface with transparent `PutImage` fallback.
///
/// Call `release(conn)` when unmapping/hiding a popup so idle resident daemons
/// return the entire pixel buffer to the OS immediately.
pub struct ShmSurface {
    width: u32,
    height: u32,
    shm_available: bool,
    shm_verified: bool,
    shm: Option<ShmBacking>,
    fallback_buf: Vec<u8>,
}

impl ShmSurface {
    pub fn new(conn: &RustConnection) -> Self {
        let shm_available = shm::query_version(conn)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();
        Self {
            width: 0,
            height: 0,
            shm_available,
            shm_verified: false,
            shm: None,
            fallback_buf: Vec::new(),
        }
    }

    /// Allocate a pure in-memory BGRA32 offscreen surface without an X11 connection.
    pub fn new_offscreen(width: u32, height: u32) -> Self {
        let w = width.max(1);
        let h = height.max(1);
        let len = (w as usize) * (h as usize) * 4;
        Self {
            width: w,
            height: h,
            shm_available: false,
            shm_verified: false,
            shm: None,
            fallback_buf: vec![0u8; len],
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn is_allocated(&self) -> bool {
        self.shm.is_some() || !self.fallback_buf.is_empty()
    }

    pub fn uses_shm(&self) -> bool {
        self.shm.is_some()
    }

    /// Ensure the pixel buffer is allocated for `(width, height)`.
    pub fn ensure_size(&mut self, conn: &RustConnection, width: u32, height: u32) {
        let w = width.max(1);
        let h = height.max(1);
        if self.width == w && self.height == h && self.is_allocated() {
            return;
        }
        self.release(conn);
        let len = (w as usize) * (h as usize) * 4;

        if self.shm_available {
            if let Some(backing) = Self::alloc_shm(conn, len, !self.shm_verified) {
                self.shm_verified = true;
                self.shm = Some(backing);
                self.width = w;
                self.height = h;
                return;
            }
            // Fall back cleanly if shmget/attach is refused in a restricted container
            self.shm_available = false;
        }
        self.fallback_buf = vec![0u8; len];
        self.width = w;
        self.height = h;
    }

    fn alloc_shm(conn: &RustConnection, len: usize, verify_sync: bool) -> Option<ShmBacking> {
        // SAFETY: SysV `shmget`, `shmat`, and immediate `IPC_RMID` so kernel reclaims
        // the segment automatically even if the process is SIGKILLed.
        let shmid = unsafe {
            libc::shmget(
                libc::IPC_PRIVATE,
                len,
                libc::IPC_CREAT | 0o600,
            )
        };
        if shmid < 0 {
            return None;
        }
        let ptr = unsafe { libc::shmat(shmid, std::ptr::null(), 0) };
        // Mark for immediate kernel destruction once all attachments detach.
        unsafe {
            libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut());
        }
        if ptr == usize::MAX as *mut libc::c_void || ptr.is_null() {
            return None;
        }
        let Ok(seg) = conn.generate_id() else {
            unsafe {
                libc::shmdt(ptr);
            }
            return None;
        };
        if shm::attach(conn, seg, shmid as u32, false).is_err() {
            unsafe {
                libc::shmdt(ptr);
            }
            return None;
        }
        if verify_sync && conn.sync().is_err() {
            let _ = shm::detach(conn, seg);
            unsafe {
                libc::shmdt(ptr);
            }
            return None;
        }
        Some(ShmBacking {
            ptr: ptr.cast::<u8>(),
            len,
            seg,
        })
    }

    /// Release all backing pixel memory (detaches MIT-SHM + `shmdt` + frees fallback buffer).
    pub fn release(&mut self, conn: &RustConnection) {
        if let Some(b) = self.shm.take() {
            let _ = shm::detach(conn, b.seg);
            let _ = conn.flush();
            unsafe {
                libc::shmdt(b.ptr.cast());
            }
        }
        if !self.fallback_buf.is_empty() {
            self.fallback_buf = Vec::new();
        }
        self.width = 0;
        self.height = 0;
    }

    pub fn pixels_mut(&mut self) -> &mut [u8] {
        if let Some(ref b) = self.shm {
            // SAFETY: Attached SysV SHM segment of `b.len` bytes owned exclusively by `self`.
            unsafe { std::slice::from_raw_parts_mut(b.ptr, b.len) }
        } else {
            &mut self.fallback_buf
        }
    }

    pub fn pixels(&self) -> &[u8] {
        if let Some(ref b) = self.shm {
            unsafe { std::slice::from_raw_parts(b.ptr, b.len) }
        } else {
            &self.fallback_buf
        }
    }

    /// Present only a dirty sub-rectangle `(rx, ry, rw, rh)` of the backbuffer to `window` via
    /// `ShmPutImage` (non-blocking flush, ideal for high-rate X11 `Expose` repaints while dragging
    /// windows on uncomposited X11 — sends only the tiny uncovered strip instead of the full 4K frame).
    pub fn present_rect(
        &self,
        conn: &RustConnection,
        window: Window,
        gc: u32,
        depth: u8,
        rx: i32,
        ry: i32,
        rw: i32,
        rh: i32,
    ) -> Result<(), String> {
        if self.width == 0 || self.height == 0 || rw <= 0 || rh <= 0 {
            return Ok(());
        }
        let x0 = rx.clamp(0, self.width as i32);
        let y0 = ry.clamp(0, self.height as i32);
        let x1 = (rx + rw).clamp(0, self.width as i32);
        let y1 = (ry + rh).clamp(0, self.height as i32);
        let w = x1 - x0;
        let h = y1 - y0;
        if w <= 0 || h <= 0 {
            return Ok(());
        }
        if let Some(ref b) = self.shm {
            shm::put_image(
                conn,
                window,
                gc,
                self.width as u16,
                self.height as u16,
                x0 as u16,
                y0 as u16,
                w as u16,
                h as u16,
                x0 as i16,
                y0 as i16,
                depth,
                ImageFormat::Z_PIXMAP.into(),
                false,
                b.seg,
                0,
            )
            .map_err(|e| format!("shm::put_image(rect): {e}"))?;
            return Ok(());
        }
        self.present(conn, window, gc, depth)
    }

    /// Present the entire backbuffer to `window` via `ShmPutImage` (or `PutImage` fallback).
    pub fn present(&self, conn: &RustConnection, window: Window, gc: u32, depth: u8) -> Result<(), String> {
        if self.width == 0 || self.height == 0 {
            return Ok(());
        }
        if let Some(ref b) = self.shm {
            shm::put_image(
                conn,
                window,
                gc,
                self.width as u16,
                self.height as u16,
                0,
                0,
                self.width as u16,
                self.height as u16,
                0,
                0,
                depth,
                ImageFormat::Z_PIXMAP.into(),
                false,
                b.seg,
                0,
            )
            .map_err(|e| format!("shm::put_image: {e}"))?;
            // Sync barrier: guarantees Xorg has finished reading `b.seg` before the caller
            // can clear/mutate the SHM buffer for the next frame (eliminates uncomposited flicker!).
            conn.sync().map_err(|e| format!("shm sync: {e}"))?;
            return Ok(());
        } else {
            // Chunked PutImage fallback so huge 4K buffers never exceed X11 max_request_len
            let row_bytes = (self.width as usize) * 4;
            let max_chunk_rows = (196_608 / row_bytes.max(1)).max(1);
            let mut y = 0usize;
            let h = self.height as usize;
            while y < h {
                let rows = max_chunk_rows.min(h - y);
                let start = y * row_bytes;
                let end = (y + rows) * row_bytes;
                conn.put_image(
                    ImageFormat::Z_PIXMAP,
                    window,
                    gc,
                    self.width as u16,
                    rows as u16,
                    0,
                    y as i16,
                    0,
                    depth,
                    &self.fallback_buf[start..end],
                )
                .map_err(|e| format!("put_image: {e}"))?;
                y += rows;
            }
        }
        conn.flush().map_err(|e| format!("flush: {e}"))
    }

    // -----------------------------------------------------------------------
    // Crisp 24-bit BGRA32 drawing helpers
    // -----------------------------------------------------------------------

    pub fn clear(&mut self, rgb: (u8, u8, u8)) {
        let (r, g, b) = rgb;
        let pat = [b, g, r, 255u8];
        let buf = self.pixels_mut();
        if buf.len() < 4 {
            return;
        }
        // Exponential doubling memcpy fill (very fast on large 4K surfaces)
        buf[0..4].copy_from_slice(&pat);
        let mut filled = 4usize;
        while filled < buf.len() {
            let take = filled.min(buf.len() - filled);
            buf.copy_within(0..take, filled);
            filled += take;
        }
    }

    pub fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: (u8, u8, u8)) {
        let bw = self.width as i32;
        let bh = self.height as i32;
        let x0 = x.max(0).min(bw);
        let y0 = y.max(0).min(bh);
        let x1 = (x + w).max(0).min(bw);
        let y1 = (y + h).max(0).min(bh);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let (r, g, b) = rgb;
        let pat = [b, g, r, 255u8];
        let stride = self.width as usize;
        let row_bytes = (x1 - x0) as usize * 4;
        let buf = self.pixels_mut();
        // Fill first row via exponential doubling, then copy_within to subsequent rows
        let first_off = ((y0 as usize) * stride + x0 as usize) * 4;
        buf[first_off..first_off + 4].copy_from_slice(&pat);
        let mut filled = 4usize;
        while filled < row_bytes {
            let take = filled.min(row_bytes - filled);
            buf.copy_within(first_off..first_off + take, first_off + filled);
            filled += take;
        }
        for py in (y0 + 1)..y1 {
            let dst_off = ((py as usize) * stride + x0 as usize) * 4;
            buf.copy_within(first_off..first_off + row_bytes, dst_off);
        }
    }

    pub fn stroke_rect(&mut self, x: i32, y: i32, w: i32, h: i32, thickness: i32, rgb: (u8, u8, u8)) {
        let t = thickness.max(1);
        self.fill_rect(x, y, w, t, rgb);
        self.fill_rect(x, y + h - t, w, t, rgb);
        self.fill_rect(x, y, t, h, rgb);
        self.fill_rect(x + w - t, y, t, h, rgb);
    }

    /// Canonical NFUA 3x3 emblem (Rule #1: strict 90-degree sharp corners, zero rounding,
    /// zero squircle wrapper — 8 cyan `#38bdf8` outer squares + 1 gold `#ffd700` center square).
    /// Always fits strictly inside `(x, y, size_px, size_px)` including 100% scale (`18..=22px`).
    pub fn draw_nfua_logo_3x3(&mut self, x: i32, y: i32, size_px: i32) {
        if size_px < 5 {
            return;
        }
        let gap = (size_px / 14).max(1);
        let sq = ((size_px - 2 * gap) / 3).max(1);
        let total = sq * 3 + gap * 2;
        let x0 = x + (size_px - total) / 2;
        let y0 = y + (size_px - total) / 2;
        for r in 0..3 {
            for c in 0..3 {
                let col = if r == 1 && c == 1 {
                    NFUA_LOGO_YELLOW
                } else {
                    NFUA_LOGO_BLUE
                };
                self.fill_rect(x0 + c * (sq + gap), y0 + r * (sq + gap), sq, sq, col);
            }
        }
    }

    /// Encode the current BGRA backbuffer to an RGBA PNG on disk (for `--shot` / visual tests).
    pub fn save_png(&self, path: &std::path::Path) -> Result<(), String> {
        let w = self.width;
        let h = self.height;
        if w == 0 || h == 0 {
            return Err("empty surface".into());
        }
        let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
        let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().map_err(|e| e.to_string())?;
        let src = self.pixels();
        let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
        for (s, d) in src.chunks_exact(4).zip(rgba.chunks_exact_mut(4)) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = 255;
        }
        writer.write_image_data(&rgba).map_err(|e| e.to_string())
    }

    /// Blit a decoded premultiplied RGBA `IconPixmap` onto the BGRA backbuffer.
    pub fn blit_icon(&mut self, dx: i32, dy: i32, ic: &crate::icon_loader::IconPixmap) {
        let bw = self.width;
        let bh = self.height;
        crate::icon_loader::blit_rgba_to_bgra(self.pixels_mut(), bw, bh, dx, dy, ic);
    }

    /// Alpha-blend a solid rectangle onto the opaque BGRA backbuffer.
    pub fn blend_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: (u8, u8, u8), alpha: u8) {
        if alpha == 0 {
            return;
        }
        if alpha == 255 {
            self.fill_rect(x, y, w, h, rgb);
            return;
        }
        let bw = self.width as i32;
        let bh = self.height as i32;
        let x0 = x.max(0).min(bw);
        let y0 = y.max(0).min(bh);
        let x1 = (x + w).max(0).min(bw);
        let y1 = (y + h).max(0).min(bh);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let au = alpha as u32;
        let inv = 255 - au;
        let sb = rgb.2 as u32 * au;
        let sg = rgb.1 as u32 * au;
        let sr = rgb.0 as u32 * au;
        let stride = self.width as usize;
        let buf = self.pixels_mut();
        for py in y0..y1 {
            let row_off = (py as usize) * stride;
            for px in x0..x1 {
                let off = (row_off + px as usize) * 4;
                buf[off] = ((sb + buf[off] as u32 * inv + 127) / 255) as u8;
                buf[off + 1] = ((sg + buf[off + 1] as u32 * inv + 127) / 255) as u8;
                buf[off + 2] = ((sr + buf[off + 2] as u32 * inv + 127) / 255) as u8;
                buf[off + 3] = 255;
            }
        }
    }

    /// Darken the entire surface by multiplying RGB by `keep_num / 255` (fast overlay dim).
    pub fn dim_all(&mut self, keep_num: u32) {
        let buf = self.pixels_mut();
        for px in buf.chunks_exact_mut(4) {
            px[0] = ((px[0] as u32 * keep_num) / 255) as u8;
            px[1] = ((px[1] as u32 * keep_num) / 255) as u8;
            px[2] = ((px[2] as u32 * keep_num) / 255) as u8;
            px[3] = 255;
        }
    }

    /// Draw a crisp diagonal X mark inside `(x, y, w, h)` (e.g. tile close button).
    pub fn draw_x_mark(&mut self, x: i32, y: i32, w: i32, h: i32, pad: i32, stroke: i32, rgb: (u8, u8, u8)) {
        let x0 = x + pad;
        let y0 = y + pad;
        let len = (w.min(h) - 2 * pad).max(2);
        let half = (stroke / 2).max(0);
        for i in 0..len {
            self.fill_rect(x0 + i - half, y0 + i - half, stroke.max(1), stroke.max(1), rgb);
            self.fill_rect(x0 + (len - 1 - i) - half, y0 + i - half, stroke.max(1), stroke.max(1), rgb);
        }
    }

    /// Blit a BGRA/ARGB source image scaled cleanly into `(dst_x, dst_y, dst_w, dst_h)` using
    /// premultiplied area-average / bilinear sampling (with 1px clamped edge guard so edges
    /// never fringe or bleed).
    #[allow(clippy::too_many_arguments)]
    pub fn blit_bgra_scaled(
        &mut self,
        src_bgra: &[u8],
        src_w: u32,
        src_h: u32,
        dst_x: i32,
        dst_y: i32,
        dst_w: u32,
        dst_h: u32,
        has_alpha: bool,
    ) {
        if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
            return;
        }
        let bw = self.width as i32;
        let bh = self.height as i32;
        let stride = self.width as usize;
        let buf = self.pixels_mut();

        // Ultra-fast 1:1 row memcpy when XRender already scaled thumbnail to exact tile size!
        if src_w == dst_w && src_h == dst_h && !has_alpha {
            let src_stride = (src_w as usize) * 4;
            let copy_x0 = dst_x.max(0);
            let copy_x1 = (dst_x + dst_w as i32).min(bw);
            if copy_x0 < copy_x1 {
                let sx_off = (copy_x0 - dst_x) as usize * 4;
                let row_bytes = (copy_x1 - copy_x0) as usize * 4;
                for dy in 0..dst_h as i32 {
                    let py = dst_y + dy;
                    if py < 0 || py >= bh {
                        continue;
                    }
                    let s_start = (dy as usize) * src_stride + sx_off;
                    let d_start = ((py as usize) * stride + copy_x0 as usize) * 4;
                    if s_start + row_bytes <= src_bgra.len() && d_start + row_bytes <= buf.len() {
                        buf[d_start..d_start + row_bytes]
                            .copy_from_slice(&src_bgra[s_start..s_start + row_bytes]);
                    }
                }
            }
            return;
        }

        let sx_scale = src_w as f32 / dst_w as f32;
        let sy_scale = src_h as f32 / dst_h as f32;

        for dy in 0..dst_h as i32 {
            let py = dst_y + dy;
            if py < 0 || py >= bh {
                continue;
            }
            let sy0 = ((dy as f32) * sy_scale).floor() as u32;
            let sy1 = (((dy + 1) as f32) * sy_scale).ceil().max(sy0 as f32 + 1.0) as u32;
            let sy1 = sy1.min(src_h);
            let row_off = (py as usize) * stride;

            for dx in 0..dst_w as i32 {
                let px = dst_x + dx;
                if px < 0 || px >= bw {
                    continue;
                }
                let sx0 = ((dx as f32) * sx_scale).floor() as u32;
                let sx1 = (((dx + 1) as f32) * sx_scale).ceil().max(sx0 as f32 + 1.0) as u32;
                let sx1 = sx1.min(src_w);

                // Premultiplied box filter (crisp downscale without aliasing)
                let mut acc_b = 0u64;
                let mut acc_g = 0u64;
                let mut acc_r = 0u64;
                let mut acc_a = 0u64;
                let mut cnt = 0u64;

                let step_y = ((sy1 - sy0) / 4).max(1);
                let step_x = ((sx1 - sx0) / 4).max(1);
                let mut sy = sy0;
                while sy < sy1 {
                    let srow = (sy as usize) * (src_w as usize);
                    let mut sx = sx0;
                    while sx < sx1 {
                        let off = (srow + sx as usize) * 4;
                        if off + 3 < src_bgra.len() {
                            let b = src_bgra[off] as u64;
                            let g = src_bgra[off + 1] as u64;
                            let r = src_bgra[off + 2] as u64;
                            let a = if has_alpha { src_bgra[off + 3] as u64 } else { 255 };
                            acc_b += b * a;
                            acc_g += g * a;
                            acc_r += r * a;
                            acc_a += a;
                            cnt += 1;
                        }
                        sx += step_x;
                    }
                    sy += step_y;
                }
                if cnt == 0 {
                    continue;
                }
                let avg_a = (acc_a / cnt).min(255) as u8;
                if avg_a == 0 {
                    continue;
                }
                let (sb, sg, sr) = if acc_a > 0 {
                    (
                        (acc_b / acc_a).min(255) as u8,
                        (acc_g / acc_a).min(255) as u8,
                        (acc_r / acc_a).min(255) as u8,
                    )
                } else {
                    (0, 0, 0)
                };
                let doff = (row_off + px as usize) * 4;
                if !has_alpha || avg_a == 255 {
                    buf[doff] = sb;
                    buf[doff + 1] = sg;
                    buf[doff + 2] = sr;
                    buf[doff + 3] = 255;
                } else {
                    let au = avg_a as u32;
                    let inv = 255 - au;
                    buf[doff] = ((sb as u32 * au + buf[doff] as u32 * inv + 127) / 255) as u8;
                    buf[doff + 1] =
                        ((sg as u32 * au + buf[doff + 1] as u32 * inv + 127) / 255) as u8;
                    buf[doff + 2] =
                        ((sr as u32 * au + buf[doff + 2] as u32 * inv + 127) / 255) as u8;
                    buf[doff + 3] = 255;
                }
            }
        }
    }

    /// Draw a single line of text via `TextEngine` directly onto this surface.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_text(
        &mut self,
        engine: &mut TextEngine,
        origin_x: i32,
        baseline_y: i32,
        clip_max_x: i32,
        text: &str,
        logical_px: f32,
        scale: f32,
        role: FontRole,
        color_rgb: (u8, u8, u8),
    ) -> i32 {
        let w = self.width;
        let h = self.height;
        let buf = self.pixels_mut();
        engine.draw_line_bgra(
            buf, w, h, origin_x, baseline_y, clip_max_x, text, logical_px, scale, role, color_rgb,
        )
    }
}

impl Drop for ShmSurface {
    fn drop(&mut self) {
        if let Some(b) = self.shm.take() {
            // Note: X server cleans up ShmSeg when connection closes; detach local mapping here.
            unsafe {
                libc::shmdt(b.ptr.cast());
            }
        }
    }
}

/// Configure glibc malloc so multi-MB capture/render buffers use dedicated `mmap`
/// mappings and return straight to the kernel when freed (prevents 500+ MB heap pinning).
pub fn configure_glibc_allocator() {
    #[cfg(target_env = "gnu")]
    unsafe {
        extern "C" {
            fn mallopt(param: libc::c_int, value: libc::c_int) -> libc::c_int;
        }
        const M_TRIM_THRESHOLD: libc::c_int = -1;
        const M_MMAP_THRESHOLD: libc::c_int = -3;
        const M_ARENA_MAX: libc::c_int = -8;
        let _ = mallopt(M_MMAP_THRESHOLD, 1024 * 1024); // 1 MB
        let _ = mallopt(M_TRIM_THRESHOLD, 2 * 1024 * 1024); // 2 MB
        let _ = mallopt(M_ARENA_MAX, 2);
    }
}

/// Return freed heap pages to the kernel immediately (`malloc_trim(0)`).
pub fn trim_heap() {
    #[cfg(target_env = "gnu")]
    unsafe {
        extern "C" {
            fn malloc_trim(pad: libc::size_t) -> libc::c_int;
        }
        let _ = malloc_trim(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_xft_dpi() {
        assert!((normalize_xft_dpi(98304.0) - 96.0).abs() < 1e-3);
        assert!((normalize_xft_dpi(196608.0) - 192.0).abs() < 1e-3);
        assert!((normalize_xft_dpi(96.0) - 96.0).abs() < 1e-3);
        assert!((normalize_xft_dpi(0.0) - 96.0).abs() < 1e-3);
    }

    #[test]
    fn test_parse_qt_screen_factors() {
        assert_eq!(parse_qt_screen_factors("2"), Some(2.0));
        assert_eq!(parse_qt_screen_factors("HDMI-0=2;DP-0=1"), Some(2.0));
        assert_eq!(parse_qt_screen_factors("DP-1=1.5"), Some(1.5));
        assert_eq!(parse_qt_screen_factors(""), None);
    }

    #[test]
    fn test_parse_resource_manager_xft_scale() {
        assert_eq!(parse_resource_manager_xft_scale("Xft.dpi:\t120\n"), Some(1.25));
        assert_eq!(parse_resource_manager_xft_scale("Xft.dpi: 144\n"), Some(1.5));
        assert_eq!(parse_resource_manager_xft_scale("Xft.dpi: 168\n"), Some(1.75));
        assert_eq!(parse_resource_manager_xft_scale("Xft.dpi: 192\n"), Some(2.0));
        // Default 96 DPI should return None so scale.json fallback can still apply
        assert_eq!(parse_resource_manager_xft_scale("Xft.dpi: 96\n"), None);
        assert_eq!(parse_resource_manager_xft_scale("! Xft.dpi: 144\n"), None);
    }

    #[test]
    fn test_draw_nfua_logo_3x3_never_overflows_and_uses_sharp_corners() {
        let sentinel = (11, 22, 33);
        let px = |surf: &ShmSurface, x: i32, y: i32| -> (u8, u8, u8) {
            let idx = ((y as usize) * (surf.width() as usize) + (x as usize)) * 4;
            let buf = surf.pixels();
            (buf[idx + 2], buf[idx + 1], buf[idx])
        };

        for size_px in [18, 22, 28, 48] {
            let mut surf = ShmSurface::new_offscreen(100, 100);
            surf.clear(sentinel);
            let ox = 20;
            let oy = 20;
            surf.draw_nfua_logo_3x3(ox, oy, size_px);

            let mut blue_count = 0usize;
            let mut yellow_count = 0usize;
            for py in 0..100 {
                for px_i in 0..100 {
                    let c = px(&surf, px_i, py);
                    let inside = px_i >= ox
                        && px_i < ox + size_px
                        && py >= oy
                        && py < oy + size_px;
                    if !inside {
                        assert_eq!(
                            c, sentinel,
                            "logo size={size_px} overflowed at ({px_i},{py})"
                        );
                    } else if c == NFUA_LOGO_BLUE {
                        blue_count += 1;
                    } else if c == NFUA_LOGO_YELLOW {
                        yellow_count += 1;
                    } else {
                        assert_eq!(
                            c, sentinel,
                            "logo size={size_px} has anti-aliased/unexpected pixel {c:?} at ({px_i},{py})"
                        );
                    }
                }
            }
            // Exact 8:1 outer-blue to center-yellow area ratio proves strict 90-degree sharp squares
            assert!(yellow_count > 0, "size={size_px} missing center yellow square");
            assert_eq!(
                blue_count,
                yellow_count * 8,
                "size={size_px} expected 8x blue area vs yellow"
            );
        }
    }

    #[test]
    fn test_shm_present_sync_60_frames_zero_corruption() {
        use std::path::Path;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let mut xvfb = None;
        let mut disp = String::new();
        for d in 150..195 {
            if !Path::new(&format!("/tmp/.X{d}-lock")).exists()
                && !Path::new(&format!("/tmp/.X11-unix/X{d}")).exists()
            {
                if let Ok(mut ch) = Command::new("Xvfb")
                    .args([&format!(":{d}"), "-screen", "0", "800x600x24", "-noreset"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    let dl = Instant::now() + Duration::from_secs(3);
                    let mut ok = false;
                    while Instant::now() < dl {
                        if Path::new(&format!("/tmp/.X11-unix/X{d}")).exists() {
                            ok = true;
                            break;
                        }
                        if ch.try_wait().ok().flatten().is_some() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(15));
                    }
                    if ok {
                        disp = format!(":{d}");
                        xvfb = Some(ch);
                        break;
                    }
                    let _ = ch.kill();
                    let _ = ch.wait();
                }
            }
        }
        let Some(mut ch) = xvfb else {
            return;
        };

        let res = std::panic::catch_unwind(|| {
            let (conn, screen_num) = RustConnection::connect(Some(&disp)).unwrap();
            let depth = conn.setup().roots[screen_num].root_depth;
            let (win, gc) = create_popup_window(
                &conn,
                screen_num,
                0,
                0,
                320,
                240,
                EventMask::EXPOSURE,
            )
            .unwrap();
            conn.map_window(win).unwrap();
            conn.sync().unwrap();

            let mut surf = ShmSurface::new(&conn);
            surf.ensure_size(&conn, 320, 240);
            for frame in 0u8..60 {
                // Deliberately flash white first then overwrite with target color:
                // if present() raced with next frame's clear(), Xorg would read white!
                surf.clear((255, 255, 255));
                let target = (20 + frame, 80, 180 - frame);
                surf.fill_rect(0, 0, 320, 240, target);
                surf.present(&conn, win, gc, depth).unwrap();
            }
            // Immediately mutate SHM after last present() and verify the window STILL holds frame 59!
            surf.clear((255, 255, 255));
            let img = conn
                .get_image(ImageFormat::Z_PIXMAP, win, 160, 120, 1, 1, !0u32)
                .unwrap()
                .reply()
                .unwrap();
            let (b, g, r) = (img.data[0], img.data[1], img.data[2]);
            assert_eq!(
                (r, g, b),
                (20 + 59, 80, 180 - 59),
                "SHM present raced with subsequent clear()!"
            );
            surf.release(&conn);
        });

        unsafe {
            libc::kill(ch.id() as libc::pid_t, libc::SIGTERM);
        }
        let _ = ch.wait();
        if let Err(e) = res {
            std::panic::resume_unwind(e);
        }
    }
}
