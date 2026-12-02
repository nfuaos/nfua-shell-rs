//! HiDPI themed X11 cursor loader using `libXcursor.so.1` (`XcursorLibraryLoadImage`)
//! + XRender (`render::create_cursor`), with crisp HiDPI ARGB32 synthesized fallbacks.
//!
//! Never uses legacy 16×16 bitmap `create_glyph_cursor`.

use std::env;
use std::ffi::{c_char, c_int, c_void, CString};
use std::fs;
use std::path::Path;

use nfua_common_rs::paths::{self, XdgKind};
use x11rb::connection::Connection;
use x11rb::protocol::render::{self, ConnectionExt as RenderExt, CreatePictureAux, Pictformat};
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConnectionExt, CreateGCAux, Cursor, ImageFormat, Window,
};
use x11rb::rust_connection::RustConnection;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorKind {
    Default,
    IBeam,
    Hand,
}

impl CursorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::IBeam => "ibeam",
            Self::Hand => "hand",
        }
    }
}

#[repr(C)]
struct XcursorImage {
    version: u32,
    size: u32,
    width: u32,
    height: u32,
    xhot: u32,
    yhot: u32,
    delay: u32,
    pixels: *mut u32,
}

type LoadImageFn = unsafe extern "C" fn(*const c_char, *const c_char, c_int) -> *mut XcursorImage;
type DestroyImageFn = unsafe extern "C" fn(*mut XcursorImage);

struct LoadedCursorImg {
    width: u16,
    height: u16,
    xhot: u16,
    yhot: u16,
    /// Premultiplied ARGB32 little-endian bytes (`[B, G, R, A]` per pixel on little-endian x86_64).
    bytes: Vec<u8>,
}

pub struct CursorManager {
    ibeam: Cursor,
    hand: Cursor,
    active: CursorKind,
}

impl CursorManager {
    pub fn new(conn: &RustConnection, root: Window, scale: f32) -> Self {
        let nominal_px = resolve_cursor_size(scale);
        let theme = resolve_cursor_theme();
        let argb_fmt = find_argb32_format(conn);

        let mut ibeam: Cursor = x11rb::NONE;
        let mut hand: Cursor = x11rb::NONE;

        if let Some(fmt) = argb_fmt {
            let ibeam_img = load_xcursor_any(&["xterm", "text", "ibeam"], theme.as_deref(), nominal_px)
                .unwrap_or_else(|| synth_ibeam_cursor(nominal_px as u16));
            ibeam = upload_argb_cursor(conn, root, fmt, &ibeam_img).unwrap_or(x11rb::NONE);

            let hand_img = load_xcursor_any(&["pointer", "hand2", "hand1"], theme.as_deref(), nominal_px)
                .unwrap_or_else(|| synth_hand_cursor(nominal_px as u16));
            hand = upload_argb_cursor(conn, root, fmt, &hand_img).unwrap_or(x11rb::NONE);
        }

        Self {
            ibeam,
            hand,
            active: CursorKind::Default,
        }
    }

    pub fn active(&self) -> CursorKind {
        self.active
    }

    pub fn set_cursor(&mut self, conn: &RustConnection, win: Window, kind: CursorKind) {
        if self.active == kind {
            return;
        }
        let cid = match kind {
            CursorKind::Default => x11rb::NONE,
            CursorKind::IBeam => self.ibeam,
            CursorKind::Hand => self.hand,
        };
        let _ = conn.change_window_attributes(win, &ChangeWindowAttributesAux::new().cursor(cid));
        let _ = conn.flush();
        self.active = kind;
    }

    pub fn free(&mut self, conn: &RustConnection) {
        if self.ibeam != x11rb::NONE {
            let _ = conn.free_cursor(self.ibeam);
            self.ibeam = x11rb::NONE;
        }
        if self.hand != x11rb::NONE {
            let _ = conn.free_cursor(self.hand);
            self.hand = x11rb::NONE;
        }
    }
}

fn resolve_cursor_size(scale: f32) -> i32 {
    let min_hidpi = (24.0 * scale.max(1.0)).round() as i32;
    if let Ok(raw) = env::var("XCURSOR_SIZE") {
        if let Ok(sz) = raw.trim().parse::<i32>() {
            if sz >= min_hidpi {
                return sz.clamp(16, 128);
            }
        }
    }
    let xml = paths::xdg_base(XdgKind::Config)
        .join("xfce4")
        .join("xfconf")
        .join("xfce-perchannel-xml")
        .join("xsettings.xml");
    if let Some(sz) = parse_xsettings_xml_int(&xml, "CursorThemeSize") {
        if sz >= min_hidpi {
            return sz.clamp(16, 128);
        }
    }
    min_hidpi.clamp(24, 96)
}

fn resolve_cursor_theme() -> Option<String> {
    if let Ok(t) = env::var("XCURSOR_THEME") {
        let t = t.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    let xml = paths::xdg_base(XdgKind::Config)
        .join("xfce4")
        .join("xfconf")
        .join("xfce-perchannel-xml")
        .join("xsettings.xml");
    if let Some(t) = parse_xsettings_xml_str(&xml, "CursorThemeName") {
        if !t.is_empty() {
            return Some(t);
        }
    }
    None
}

fn parse_xsettings_xml_str(path: &Path, prop_name: &str) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let marker = format!("name=\"{prop_name}\"");
    let pos = text.find(&marker)?;
    let line = &text[pos..];
    let end = line.find('\n').unwrap_or(line.len());
    let snippet = &line[..end];
    let vpos = snippet.find("value=\"")?;
    let rest = &snippet[vpos + 7..];
    let qend = rest.find('"')?;
    Some(rest[..qend].to_string())
}

fn parse_xsettings_xml_int(path: &Path, prop_name: &str) -> Option<i32> {
    parse_xsettings_xml_str(path, prop_name)?.parse::<i32>().ok()
}

fn load_xcursor_any(names: &[&str], theme: Option<&str>, size: i32) -> Option<LoadedCursorImg> {
    let lib_name = CString::new("libXcursor.so.1").ok()?;
    let handle: *mut c_void = unsafe { libc::dlopen(lib_name.as_ptr(), libc::RTLD_LAZY) };
    if handle.is_null() {
        return None;
    }

    let sym_load = CString::new("XcursorLibraryLoadImage").ok()?;
    let sym_free = CString::new("XcursorImageDestroy").ok()?;
    let load_ptr = unsafe { libc::dlsym(handle, sym_load.as_ptr()) };
    let free_ptr = unsafe { libc::dlsym(handle, sym_free.as_ptr()) };
    if load_ptr.is_null() || free_ptr.is_null() {
        unsafe {
            libc::dlclose(handle);
        }
        return None;
    }

    let load_fn: LoadImageFn = unsafe { std::mem::transmute(load_ptr) };
    let free_fn: DestroyImageFn = unsafe { std::mem::transmute(free_ptr) };

    let theme_c = theme.and_then(|t| CString::new(t).ok());
    let theme_ptrs: [*const c_char; 2] = [
        theme_c.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
        std::ptr::null(),
    ];

    let mut result = None;
    'outer: for &tp in &theme_ptrs {
        for &name in names {
            let Ok(cname) = CString::new(name) else {
                continue;
            };
            let img = unsafe { load_fn(cname.as_ptr(), tp, size) };
            if img.is_null() {
                continue;
            }
            let (w, h, xhot, yhot, pixels_ptr) = unsafe {
                (
                    (*img).width,
                    (*img).height,
                    (*img).xhot,
                    (*img).yhot,
                    (*img).pixels,
                )
            };
            if w > 0 && h > 0 && w <= 256 && h <= 256 && !pixels_ptr.is_null() {
                let count = (w as usize) * (h as usize);
                let slice = unsafe { std::slice::from_raw_parts(pixels_ptr, count) };
                let mut bytes = Vec::with_capacity(count * 4);
                for &px in slice {
                    bytes.extend_from_slice(&px.to_ne_bytes());
                }
                result = Some(LoadedCursorImg {
                    width: w as u16,
                    height: h as u16,
                    xhot: (xhot.min(w - 1)) as u16,
                    yhot: (yhot.min(h - 1)) as u16,
                    bytes,
                });
                unsafe {
                    free_fn(img);
                }
                break 'outer;
            }
            unsafe {
                free_fn(img);
            }
        }
    }

    unsafe {
        libc::dlclose(handle);
    }
    result
}

fn find_argb32_format(conn: &RustConnection) -> Option<Pictformat> {
    let reply = conn.render_query_pict_formats().ok()?.reply().ok()?;
    for f in &reply.formats {
        if f.type_ == render::PictType::DIRECT
            && f.depth == 32
            && f.direct.alpha_mask == 0xff
            && f.direct.red_mask == 0xff
            && f.direct.green_mask == 0xff
            && f.direct.blue_mask == 0xff
            && f.direct.alpha_shift == 24
            && f.direct.red_shift == 16
            && f.direct.green_shift == 8
            && f.direct.blue_shift == 0
        {
            return Some(f.id);
        }
    }
    None
}

fn upload_argb_cursor(
    conn: &RustConnection,
    root: Window,
    fmt: Pictformat,
    img: &LoadedCursorImg,
) -> Option<Cursor> {
    let pixmap = conn.generate_id().ok()?;
    let gc = conn.generate_id().ok()?;
    let pic = conn.generate_id().ok()?;
    let cid = conn.generate_id().ok()?;

    conn.create_pixmap(32, pixmap, root, img.width, img.height)
        .ok()?;
    conn.create_gc(gc, pixmap, &CreateGCAux::new()).ok()?;
    conn.put_image(
        ImageFormat::Z_PIXMAP,
        pixmap,
        gc,
        img.width,
        img.height,
        0,
        0,
        0,
        32,
        &img.bytes,
    )
    .ok()?;
    conn.render_create_picture(pic, pixmap, fmt, &CreatePictureAux::new())
        .ok()?;
    conn.render_create_cursor(cid, pic, img.xhot, img.yhot).ok()?;

    let _ = conn.render_free_picture(pic);
    let _ = conn.free_gc(gc);
    let _ = conn.free_pixmap(pixmap);
    let _ = conn.flush();
    Some(cid)
}

/// Crisp HiDPI ARGB32 I-beam cursor fallback (black core with crisp white halo).
fn synth_ibeam_cursor(size: u16) -> LoadedCursorImg {
    let s = size.clamp(24, 64) as usize;
    let mut px = vec![0u32; s * s];
    let cx = s / 2;
    let top = s / 6;
    let bot = s - s / 6 - 1;
    let serif = (s / 6).max(3);
    let stem = (s / 24).max(1);

    let set = |buf: &mut [u32], x: usize, y: usize, val: u32| {
        if x < s && y < s {
            buf[y * s + x] = val;
        }
    };

    let white: u32 = 0xffff_ffff;
    let black: u32 = 0xff10_1010;

    // White outline halo
    for y in top.saturating_sub(1)..=(bot + 1).min(s - 1) {
        for dx in 0..=(stem + 1) {
            set(&mut px, cx.saturating_sub(dx), y, white);
            set(&mut px, cx + dx, y, white);
        }
    }
    for &sy in &[top, bot] {
        for dy in 0..=(stem + 1) {
            for x in cx.saturating_sub(serif + 1)..=(cx + serif + 1).min(s - 1) {
                set(&mut px, x, sy.saturating_sub(dy), white);
                set(&mut px, x, sy + dy, white);
            }
        }
    }
    // Crisp black core
    for y in top..=bot {
        for dx in 0..stem {
            set(&mut px, cx.saturating_sub(dx), y, black);
            set(&mut px, cx + dx, y, black);
        }
    }
    for &sy in &[top, bot] {
        for dy in 0..stem {
            for x in cx.saturating_sub(serif)..=(cx + serif).min(s - 1) {
                set(&mut px, x, sy.saturating_sub(dy), black);
                set(&mut px, x, sy + dy, black);
            }
        }
    }

    let mut bytes = Vec::with_capacity(s * s * 4);
    for p in px {
        bytes.extend_from_slice(&p.to_ne_bytes());
    }
    LoadedCursorImg {
        width: s as u16,
        height: s as u16,
        xhot: cx as u16,
        yhot: (s / 2) as u16,
        bytes,
    }
}

/// Crisp HiDPI ARGB32 pointing-hand cursor fallback for `Ctrl+hover` links.
fn synth_hand_cursor(size: u16) -> LoadedCursorImg {
    let s = size.clamp(24, 64) as usize;
    let mut px = vec![0u32; s * s];
    let white: u32 = 0xffff_ffff;
    let black: u32 = 0xff10_1010;
    let fx = s / 3;
    let fw = (s / 8).max(2);
    let palm_top = s / 2;
    let palm_bot = (s * 5) / 6;
    let palm_r = (s * 3) / 4;

    let fill = |buf: &mut [u32], x0: usize, y0: usize, x1: usize, y1: usize, col: u32| {
        for y in y0..=y1.min(s - 1) {
            for x in x0..=x1.min(s - 1) {
                buf[y * s + x] = col;
            }
        }
    };

    // Index finger + palm with black border and crisp white interior
    fill(&mut px, fx.saturating_sub(1), 2, fx + fw + 1, palm_top, black);
    fill(&mut px, fx, 3, fx + fw, palm_top, white);
    fill(
        &mut px,
        fx.saturating_sub(fw),
        palm_top.saturating_sub(1),
        palm_r + 1,
        palm_bot + 1,
        black,
    );
    fill(
        &mut px,
        fx.saturating_sub(fw - 1),
        palm_top,
        palm_r,
        palm_bot,
        white,
    );

    let mut bytes = Vec::with_capacity(s * s * 4);
    for p in px {
        bytes.extend_from_slice(&p.to_ne_bytes());
    }
    LoadedCursorImg {
        width: s as u16,
        height: s as u16,
        xhot: (fx + fw / 2) as u16,
        yhot: 2,
        bytes,
    }
}
