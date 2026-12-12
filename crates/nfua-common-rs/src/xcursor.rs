//! Native HiDPI desktop-themed Xcursor manager (zero legacy 16x16 core cursors).
//!
//! - [`CursorKind::Arrow`] resets the window cursor to `x11rb::NONE` so the window
//!   inherits the desktop's exact HiDPI themed arrow cursor.
//! - All other kinds load themed HiDPI Xcursors via `dlopen("libXcursor.so.1")`
//!   (`XcursorLibraryLoadImage`), resolving theme & size from `XCURSOR_THEME`,
//!   `XCURSOR_SIZE`, `_XSETTINGS_SETTINGS`, `RESOURCE_MANAGER`, and defaulting to
//!   `(24.0 * scale).round()` (`48px` at 200% HiDPI), then upload premultiplied ARGB32
//!   pixels via XRender `create_cursor`.
//! - If `libXcursor.so.1` or a cursor name is unavailable, synthesizes a crisp HiDPI
//!   ARGB32 fallback cursor in pure Rust (`Blank` is always a 1x1 transparent cursor).
//! - Lazily caches X11 cursor IDs per [`CursorKind`] and tracks `current` to skip
//!   redundant `change_window_attributes` requests.

use std::collections::HashMap;
use std::env;
use std::ffi::CString;
use std::fs;

use x11rb::connection::Connection;
use x11rb::protocol::render::{self, Animcursorelt, CreatePictureAux, PictType};
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ConnectionExt, CreateGCAux, ImageFormat, Window,
};

use crate::paths::{self, XdgKind};

/// Logical desktop cursor shapes supported by [`CursorManager`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CursorKind {
    /// Inherit native desktop HiDPI arrow (`x11rb::NONE`).
    Arrow,
    /// Text selection I-beam (`xterm` / `text`).
    Text,
    /// Link / clickable hand (`pointer` / `hand2`).
    Pointer,
    /// Open grab hand (`grab` / `openhand`).
    Grab,
    /// Closed grabbing hand (`grabbing` / `closedhand`).
    Grabbing,
    /// Precision crosshair (`crosshair`).
    Crosshair,
    /// Horizontal resize (`ew-resize` / `sb_h_double_arrow`).
    ResizeEW,
    /// Vertical resize (`ns-resize` / `sb_v_double_arrow`).
    ResizeNS,
    /// Diagonal NW-SE resize (`nwse-resize` / `size_fdiag`).
    ResizeNWSE,
    /// Diagonal NE-SW resize (`nesw-resize` / `size_bdiag`).
    ResizeNESW,
    /// Busy / wait cursor (`wait` / `watch`).
    Wait,
    /// Arrow + spinning ring cursor for background app startup (`progress` / `left_ptr_watch`).
    Progress,
    /// Invisible 1x1 transparent cursor.
    Blank,
}

impl CursorKind {
    fn xcursor_names(self) -> &'static [&'static str] {
        match self {
            Self::Arrow => &["default", "left_ptr"],
            Self::Text => &["xterm", "text", "ibeam"],
            Self::Pointer => &["pointer", "hand2", "hand1"],
            Self::Grab => &["grab", "openhand", "hand1"],
            Self::Grabbing => &["grabbing", "closedhand", "fleur"],
            Self::Crosshair => &["crosshair", "tcross", "cross"],
            Self::ResizeEW => &["ew-resize", "sb_h_double_arrow", "size_hor", "col-resize"],
            Self::ResizeNS => &["ns-resize", "sb_v_double_arrow", "size_ver", "row-resize"],
            Self::ResizeNWSE => &[
                "nwse-resize",
                "size_fdiag",
                "top_left_corner",
                "bd_double_arrow",
            ],
            Self::ResizeNESW => &[
                "nesw-resize",
                "size_bdiag",
                "top_right_corner",
                "fd_double_arrow",
            ],
            Self::Wait => &["wait", "watch", "left_ptr_watch"],
            Self::Progress => &["progress", "left_ptr_watch", "half-busy", "wait", "watch"],
            Self::Blank => &[],
        }
    }
}

#[repr(C)]
struct XcursorImageRaw {
    version: u32,
    size: u32,
    width: u32,
    height: u32,
    xhot: u32,
    yhot: u32,
    delay: u32,
    pixels: *const u32,
}

#[repr(C)]
struct XcursorImagesRaw {
    nimage: libc::c_int,
    images: *mut *mut XcursorImageRaw,
    name: *mut libc::c_char,
}

type AnimFrame = (u16, u16, u16, u16, u32, Vec<u8>);

struct XcursorLib {
    handle: *mut libc::c_void,
    load_image: unsafe extern "C" fn(
        *const libc::c_char,
        *const libc::c_char,
        libc::c_int,
    ) -> *mut XcursorImageRaw,
    destroy_image: unsafe extern "C" fn(*mut XcursorImageRaw),
    load_images: Option<
        unsafe extern "C" fn(
            *const libc::c_char,
            *const libc::c_char,
            libc::c_int,
        ) -> *mut XcursorImagesRaw,
    >,
    destroy_images: Option<unsafe extern "C" fn(*mut XcursorImagesRaw)>,
}

impl XcursorLib {
    fn open() -> Option<Self> {
        unsafe {
            let h = libc::dlopen(c"libXcursor.so.1".as_ptr(), libc::RTLD_LAZY);
            if h.is_null() {
                return None;
            }
            let load_sym = libc::dlsym(h, c"XcursorLibraryLoadImage".as_ptr());
            let destroy_sym = libc::dlsym(h, c"XcursorImageDestroy".as_ptr());
            if load_sym.is_null() || destroy_sym.is_null() {
                libc::dlclose(h);
                return None;
            }
            let load_imgs_sym = libc::dlsym(h, c"XcursorLibraryLoadImages".as_ptr());
            let destroy_imgs_sym = libc::dlsym(h, c"XcursorImagesDestroy".as_ptr());
            let (load_images, destroy_images) =
                if !load_imgs_sym.is_null() && !destroy_imgs_sym.is_null() {
                    (
                        Some(std::mem::transmute::<
                            *mut libc::c_void,
                            unsafe extern "C" fn(
                                *const libc::c_char,
                                *const libc::c_char,
                                libc::c_int,
                            ) -> *mut XcursorImagesRaw,
                        >(load_imgs_sym)),
                        Some(std::mem::transmute::<
                            *mut libc::c_void,
                            unsafe extern "C" fn(*mut XcursorImagesRaw),
                        >(destroy_imgs_sym)),
                    )
                } else {
                    (None, None)
                };
            Some(Self {
                handle: h,
                load_image: std::mem::transmute::<
                    *mut libc::c_void,
                    unsafe extern "C" fn(
                        *const libc::c_char,
                        *const libc::c_char,
                        libc::c_int,
                    ) -> *mut XcursorImageRaw,
                >(load_sym),
                destroy_image: std::mem::transmute::<
                    *mut libc::c_void,
                    unsafe extern "C" fn(*mut XcursorImageRaw),
                >(destroy_sym),
                load_images,
                destroy_images,
            })
        }
    }

    fn load_anim(
        &self,
        names: &[&str],
        theme: Option<&str>,
        size: i32,
    ) -> Option<Vec<AnimFrame>> {
        let (load_fn, destroy_fn) = (self.load_images?, self.destroy_images?);
        let c_theme = theme.and_then(|t| CString::new(t).ok());
        unsafe {
            let mut imgs_ptr: *mut XcursorImagesRaw = std::ptr::null_mut();
            'outer: for try_theme in [true, false] {
                if try_theme && c_theme.is_none() {
                    continue;
                }
                let t_ptr = if try_theme {
                    c_theme.as_ref().map_or(std::ptr::null(), |c| c.as_ptr())
                } else {
                    std::ptr::null()
                };
                for &name in names {
                    let Ok(c_name) = CString::new(name) else {
                        continue;
                    };
                    let p = load_fn(c_name.as_ptr(), t_ptr, size);
                    if !p.is_null() {
                        imgs_ptr = p;
                        break 'outer;
                    }
                }
            }
            if imgs_ptr.is_null() {
                return None;
            }
            let imgs = &*imgs_ptr;
            let count = (imgs.nimage.max(0) as usize).min(120);
            let mut out = Vec::with_capacity(count);
            if count > 0 && !imgs.images.is_null() {
                let ptrs = std::slice::from_raw_parts(imgs.images, count);
                for &ip in ptrs {
                    if ip.is_null() {
                        continue;
                    }
                    let img = &*ip;
                    let w = img.width;
                    let h = img.height;
                    if w > 0 && h > 0 && w <= 512 && h <= 512 && !img.pixels.is_null() {
                        let xhot = img.xhot.min(w.saturating_sub(1)) as u16;
                        let yhot = img.yhot.min(h.saturating_sub(1)) as u16;
                        let delay = if img.delay == 0 { 50 } else { img.delay.clamp(16, 2000) };
                        let n = (w as usize) * (h as usize);
                        let px_u32 = std::slice::from_raw_parts(img.pixels, n);
                        let mut bytes = Vec::with_capacity(n * 4);
                        for &p in px_u32 {
                            bytes.extend_from_slice(&p.to_le_bytes());
                        }
                        out.push((w as u16, h as u16, xhot, yhot, delay, bytes));
                    }
                }
            }
            destroy_fn(imgs_ptr);
            if out.is_empty() { None } else { Some(out) }
        }
    }

    fn load(
        &self,
        names: &[&str],
        theme: Option<&str>,
        size: i32,
    ) -> Option<(u16, u16, u16, u16, Vec<u8>)> {
        let c_theme = theme.and_then(|t| CString::new(t).ok());
        unsafe {
            let mut img_ptr: *mut XcursorImageRaw = std::ptr::null_mut();
            'outer: for try_theme in [true, false] {
                if try_theme && c_theme.is_none() {
                    continue;
                }
                let t_ptr = if try_theme {
                    c_theme.as_ref().map_or(std::ptr::null(), |c| c.as_ptr())
                } else {
                    std::ptr::null()
                };
                for &name in names {
                    let Ok(c_name) = CString::new(name) else {
                        continue;
                    };
                    let p = (self.load_image)(c_name.as_ptr(), t_ptr, size);
                    if !p.is_null() {
                        img_ptr = p;
                        break 'outer;
                    }
                }
            }
            if img_ptr.is_null() {
                return None;
            }
            let img = &*img_ptr;
            let w = img.width;
            let h = img.height;
            let out = if w > 0 && h > 0 && w <= 512 && h <= 512 && !img.pixels.is_null() {
                let xhot = img.xhot.min(w.saturating_sub(1)) as u16;
                let yhot = img.yhot.min(h.saturating_sub(1)) as u16;
                let count = (w as usize) * (h as usize);
                let px_u32 = std::slice::from_raw_parts(img.pixels, count);
                let mut bytes = Vec::with_capacity(count * 4);
                for &p in px_u32 {
                    bytes.extend_from_slice(&p.to_le_bytes());
                }
                Some((w as u16, h as u16, xhot, yhot, bytes))
            } else {
                None
            };
            (self.destroy_image)(img_ptr);
            out
        }
    }
}

impl Drop for XcursorLib {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                libc::dlclose(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

/// Native HiDPI desktop-themed Xcursor manager with lazy caching and redundant-call skipping.
pub struct CursorManager {
    root: Window,
    theme: Option<String>,
    size_px: i32,
    argb32_fmt: Option<u32>,
    lib: Option<XcursorLib>,
    cache: HashMap<CursorKind, u32>,
    current: CursorKind,
    current_win: Option<Window>,
}

impl CursorManager {
    /// Initialize a `CursorManager` for `screen_num` at `scale` (defaulting to
    /// `(24.0 * scale).round()` = `48px` at 200% HiDPI when not explicitly configured).
    pub fn new<C: Connection>(conn: &C, screen_num: usize, scale: f32) -> Self {
        let root = conn.setup().roots[screen_num].root;
        let (theme, size_px) = detect_cursor_theme_and_size(conn, screen_num, scale);
        let argb32_fmt = find_argb32_pictformat(conn);
        let lib = XcursorLib::open();
        Self {
            root,
            theme,
            size_px,
            argb32_fmt,
            lib,
            cache: HashMap::new(),
            current: CursorKind::Arrow,
            current_win: None,
        }
    }

    /// Currently active cursor kind.
    pub fn current(&self) -> CursorKind {
        self.current
    }

    /// Target HiDPI cursor size in pixels.
    pub fn size_px(&self) -> u32 {
        self.size_px.max(1) as u32
    }

    /// Resolved desktop cursor theme name, if configured.
    pub fn theme(&self) -> Option<&str> {
        self.theme.as_deref()
    }

    /// Number of X11 cursor IDs currently uploaded and cached.
    pub fn cached_count(&self) -> usize {
        self.cache.len()
    }

    /// Ensure the X11 cursor ID for `kind` is loaded and cached (`Arrow` returns `x11rb::NONE`).
    pub fn cursor_id<C: Connection>(&mut self, conn: &C, kind: CursorKind) -> u32 {
        if kind == CursorKind::Arrow {
            return x11rb::NONE;
        }
        if let Some(&cid) = self.cache.get(&kind) {
            return cid;
        }
        let Some(fmt) = self.argb32_fmt else {
            return x11rb::NONE;
        };
        if matches!(kind, CursorKind::Progress | CursorKind::Wait) {
            if let Some(frames) = self
                .lib
                .as_ref()
                .and_then(|l| l.load_anim(kind.xcursor_names(), self.theme.as_deref(), self.size_px))
            {
                if frames.len() > 1 {
                    let mut elts = Vec::with_capacity(frames.len());
                    let mut child_ids = Vec::with_capacity(frames.len());
                    for (w, h, xhot, yhot, delay, bytes) in &frames {
                        if let Some(fid) = upload_argb32_cursor(conn, self.root, fmt, *w, *h, *xhot, *yhot, bytes) {
                            child_ids.push(fid);
                            elts.push(Animcursorelt { cursor: fid, delay: *delay });
                        }
                    }
                    if elts.len() > 1 {
                        if let Ok(anim_id) = conn.generate_id() {
                            // Checked: an ID is cached only once the server made the cursor.
                            if render::create_anim_cursor(conn, anim_id, &elts).ok().is_some_and(|c| c.check().is_ok()) {
                                for fid in child_ids {
                                    let _ = conn.free_cursor(fid);
                                }
                                let _ = conn.flush();
                                self.cache.insert(kind, anim_id);
                                return anim_id;
                            }
                        }
                    }
                    for fid in child_ids {
                        let _ = conn.free_cursor(fid);
                    }
                }
            }
        }
        let loaded = if kind == CursorKind::Blank {
            Some((1u16, 1u16, 0u16, 0u16, vec![0u8, 0, 0, 0]))
        } else {
            self.lib
                .as_ref()
                .and_then(|l| l.load(kind.xcursor_names(), self.theme.as_deref(), self.size_px))
                .or_else(|| Some(synthesize_fallback_cursor(kind, self.size_px as u32)))
        };
        let Some((w, h, xhot, yhot, bytes)) = loaded else {
            return x11rb::NONE;
        };
        if let Some(cid) = upload_argb32_cursor(conn, self.root, fmt, w, h, xhot, yhot, &bytes) {
            self.cache.insert(kind, cid);
            cid
        } else {
            x11rb::NONE
        }
    }

    /// Give the root window a real arrow, so a bare X server never shows its built-in cross.
    ///
    /// [`CursorKind::Arrow`] everywhere else means "inherit from the root"; this is what they inherit.
    /// Uses the themed HiDPI arrow, or the core font arrow when no cursor theme can be loaded.
    pub fn set_root_arrow<C: Connection>(&self, conn: &C) {
        let themed = || {
            let names = CursorKind::Arrow.xcursor_names();
            let (w, h, xhot, yhot, px) = self.lib.as_ref()?.load(names, self.theme.as_deref(), self.size_px)?;
            upload_argb32_cursor(conn, self.root, self.argb32_fmt?, w, h, xhot, yhot, &px)
        };
        /// `XC_left_ptr` in the core cursor font; the following glyph is its mask.
        const LEFT_PTR: u16 = 68;
        let core = || {
            let (font, id) = (conn.generate_id().ok()?, conn.generate_id().ok()?);
            conn.open_font(font, b"cursor").ok()?;
            let max = u16::MAX;
            conn.create_glyph_cursor(id, font, font, LEFT_PTR, LEFT_PTR + 1, 0, 0, 0, max, max, max).ok()?;
            let _ = conn.close_font(font);
            Some(id)
        };
        if let Some(id) = themed().or_else(core) {
            let _ = conn.change_window_attributes(self.root, &ChangeWindowAttributesAux::new().cursor(id));
            let _ = conn.free_cursor(id); // the root keeps its own reference
        }
    }

    /// Set the root window cursor to `kind` (restoring the themed arrow for [`CursorKind::Arrow`]).
    ///
    /// Every window whose own cursor is `x11rb::NONE` (Desktop, Taskbar, window frames, etc.)
    /// immediately inherits this cursor — ideal for OS-wide `AppStarting` (`CursorKind::Progress`).
    pub fn set_root_cursor<C: Connection>(&mut self, conn: &C, kind: CursorKind) {
        if kind == CursorKind::Arrow {
            self.set_root_arrow(conn);
            let _ = conn.flush();
            return;
        }
        let cid = self.cursor_id(conn, kind);
        if cid != x11rb::NONE {
            let _ = conn.change_window_attributes(self.root, &ChangeWindowAttributesAux::new().cursor(cid));
            let _ = conn.flush();
        }
    }

    /// Set the cursor of `win` to `kind`, skipping redundant X11 requests when unchanged.
    pub fn set<C: Connection>(&mut self, conn: &C, win: Window, kind: CursorKind) {
        if self.current == kind && self.current_win == Some(win) {
            return;
        }
        let cid = self.cursor_id(conn, kind);
        self.current = kind;
        self.current_win = Some(win);
        let _ = conn.change_window_attributes(win, &ChangeWindowAttributesAux::new().cursor(cid));
    }

    /// Another manager (another scale) has set the cursor of `win` since: the next [`Self::set`]
    /// for it must not be skipped as unchanged.
    pub fn forget(&mut self, win: Window) {
        if self.current_win == Some(win) {
            self.current_win = None;
        }
    }

    /// Free all cached X11 cursor resources on the server and reset state.
    pub fn release<C: Connection>(&mut self, conn: &C) {
        for (_, cid) in self.cache.drain() {
            if cid != x11rb::NONE {
                let _ = conn.free_cursor(cid);
            }
        }
        self.current = CursorKind::Arrow;
        self.current_win = None;
        let _ = conn.flush();
    }
}

fn read_resource_manager_cursor<C: Connection>(conn: &C, root: Window) -> (Option<String>, Option<i32>) {
    let Ok(cookie) = conn.get_property(
        false,
        root,
        AtomEnum::RESOURCE_MANAGER,
        AtomEnum::STRING,
        0,
        65536,
    ) else {
        return (None, None);
    };
    let Ok(rep) = cookie.reply() else {
        return (None, None);
    };
    let text = String::from_utf8_lossy(&rep.value);
    let mut theme = None;
    let mut size = None;
    for line in text.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if key.eq_ignore_ascii_case("Xcursor.theme") && !val.is_empty() {
            theme = Some(val.to_string());
        } else if key.eq_ignore_ascii_case("Xcursor.size") {
            if let Ok(sz) = val.parse::<i32>() {
                if (16..=256).contains(&sz) {
                    size = Some(sz);
                }
            }
        }
    }
    (theme, size)
}

fn read_xsettings_prop_cursor<C: Connection>(
    conn: &C,
    screen_num: usize,
) -> (Option<String>, Option<i32>) {
    let sel_name = format!("_XSETTINGS_S{screen_num}");
    let Ok(sel_r) = conn.intern_atom(false, sel_name.as_bytes()).map(|c| c.reply()) else {
        return (None, None);
    };
    let Ok(sel_r) = sel_r else {
        return (None, None);
    };
    let Ok(Ok(own_r)) = conn.get_selection_owner(sel_r.atom).map(|c| c.reply()) else {
        return (None, None);
    };
    if own_r.owner == 0 {
        return (None, None);
    }
    let Ok(Ok(prop_r)) = conn
        .intern_atom(false, b"_XSETTINGS_SETTINGS")
        .map(|c| c.reply())
    else {
        return (None, None);
    };
    let Ok(Ok(rep)) = conn
        .get_property(false, own_r.owner, prop_r.atom, prop_r.atom, 0, 16384)
        .map(|c| c.reply())
    else {
        return (None, None);
    };
    let data = &rep.value;
    if data.len() < 12 {
        return (None, None);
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
    let mut theme = None;
    let mut size = None;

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
                if pos + 4 > data.len() {
                    break;
                }
                let val = read_i32(pos);
                pos += 4;
                if name == "Gtk/CursorThemeSize" && (16..=256).contains(&val) {
                    size = Some(val);
                }
            }
            1 => {
                if pos + 4 > data.len() {
                    break;
                }
                let slen = read_i32(pos).max(0) as usize;
                pos += 4;
                if pos + slen > data.len() {
                    break;
                }
                if name == "Gtk/CursorThemeName" && slen > 0 {
                    let s = String::from_utf8_lossy(&data[pos..pos + slen])
                        .trim_end_matches('\0')
                        .trim()
                        .to_string();
                    if !s.is_empty() {
                        theme = Some(s);
                    }
                }
                pos += (slen + 3) & !3;
            }
            2 => pos += 8,
            _ => break,
        }
    }
    (theme, size)
}

fn read_xsettings_xml_cursor() -> (Option<String>, Option<i32>) {
    let p = paths::xdg_base(XdgKind::Config).join("xfce4/xfconf/xfce-perchannel-xml/xsettings.xml");
    let Ok(raw) = fs::read_to_string(p) else {
        return (None, None);
    };
    let extract = |prop: &str| -> Option<String> {
        let needle = format!("name=\"{prop}\"");
        let idx = raw.find(&needle)?;
        let tail = &raw[idx..];
        let v_idx = tail.find("value=\"")?;
        let rest = &tail[v_idx + 7..];
        let end = rest.find('"')?;
        let v = rest[..end].trim();
        if v.is_empty() {
            None
        } else {
            Some(v.to_string())
        }
    };
    let theme = extract("CursorThemeName");
    let size = extract("CursorThemeSize")
        .and_then(|s| s.parse::<i32>().ok())
        .filter(|&sz| (16..=256).contains(&sz));
    (theme, size)
}

fn detect_cursor_theme_and_size<C: Connection>(
    conn: &C,
    screen_num: usize,
    scale: f32,
) -> (Option<String>, i32) {
    let root = conn.setup().roots[screen_num].root;
    let env_theme = env::var("XCURSOR_THEME")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let env_size = env::var("XCURSOR_SIZE")
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
        .filter(|&sz| (16..=256).contains(&sz));

    let (rm_theme, rm_size) = read_resource_manager_cursor(conn, root);
    let (xs_theme, xs_size) = read_xsettings_prop_cursor(conn, screen_num);
    let (xml_theme, xml_size) = read_xsettings_xml_cursor();

    let theme = env_theme.or(xs_theme).or(rm_theme).or(xml_theme);
    let default_size = (24.0 * scale.max(1.0)).round().clamp(24.0, 128.0) as i32;
    let size = env_size
        .or(xs_size)
        .or(rm_size)
        .or(xml_size)
        .unwrap_or(default_size);
    (theme, size)
}

fn find_argb32_pictformat<C: Connection>(conn: &C) -> Option<u32> {
    let rep = render::query_pict_formats(conn).ok()?.reply().ok()?;
    for f in &rep.formats {
        if f.type_ == PictType::DIRECT
            && f.depth == 32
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

#[allow(clippy::too_many_arguments)]
fn upload_argb32_cursor<C: Connection>(
    conn: &C,
    root: Window,
    argb32_fmt: u32,
    w: u16,
    h: u16,
    xhot: u16,
    yhot: u16,
    bgra_bytes: &[u8],
) -> Option<u32> {
    let pixmap = conn.generate_id().ok()?;
    let gc = conn.generate_id().ok()?;
    let pic = conn.generate_id().ok()?;
    let cursor_id = conn.generate_id().ok()?;

    conn.create_pixmap(32, pixmap, root, w, h).ok()?;
    conn.create_gc(gc, pixmap, &CreateGCAux::new().graphics_exposures(0))
        .ok()?;
    let put_ok = conn
        .put_image(
            ImageFormat::Z_PIXMAP,
            pixmap,
            gc,
            w,
            h,
            0,
            0,
            0,
            32,
            bgra_bytes,
        )
        .is_ok();
    let pic_ok = put_ok
        && render::create_picture(conn, pic, pixmap, argb32_fmt, &CreatePictureAux::new()).is_ok();
    // Checked (one round trip per cursor kind and scale, made once): a cursor the server refused
    // (an asynchronous error after the request was queued) must never be cached and handed out.
    let cur_ok = pic_ok
        && render::create_cursor(conn, cursor_id, pic, xhot, yhot).ok().is_some_and(|c| c.check().is_ok());

    if pic_ok {
        let _ = render::free_picture(conn, pic);
    }
    let _ = conn.free_gc(gc);
    let _ = conn.free_pixmap(pixmap);
    let _ = conn.flush();

    if cur_ok {
        Some(cursor_id)
    } else {
        None
    }
}

/// Pure-Rust HiDPI ARGB32 fallback cursor synthesizer (used only if `libXcursor.so.1`
/// is missing or does not provide a requested cursor name).
fn synthesize_fallback_cursor(kind: CursorKind, size: u32) -> (u16, u16, u16, u16, Vec<u8>) {
    if kind == CursorKind::Blank {
        return (1, 1, 0, 0, vec![0, 0, 0, 0]);
    }
    let s = size.clamp(24, 96);
    let si = s as i32;
    let mid = si / 2;
    let stroke = (s / 16).max(2) as i32;
    let mut bgra = vec![0u8; (s * s * 4) as usize];

    let mut plot = |x: i32, y: i32, r: u8, g: u8, b: u8, a: u8| {
        if x >= 0 && y >= 0 && x < si && y < si {
            let off = ((y as u32) * s + (x as u32)) as usize * 4;
            bgra[off] = b;
            bgra[off + 1] = g;
            bgra[off + 2] = r;
            bgra[off + 3] = a;
        }
    };

    let mut draw_line = |x0: i32, y0: i32, x1: i32, y1: i32, radius: i32, col: (u8, u8, u8)| {
        let steps = (x1 - x0).abs().max((y1 - y0).abs()).max(1);
        for i in 0..=steps {
            let x = x0 + (x1 - x0) * i / steps;
            let y = y0 + (y1 - y0) * i / steps;
            for dy in -radius..=radius {
                for dx in -radius..=radius {
                    plot(x + dx, y + dy, col.0, col.1, col.2, 255);
                }
            }
        }
    };

    let m = si / 5;
    let outer = stroke / 2 + 1;
    let inner = (stroke / 2).max(1);
    let white = (255, 255, 255);
    let black = (20, 20, 20);

    match kind {
        CursorKind::Text => {
            let cap = si / 5;
            for &(rad, col) in &[(outer, white), (inner, black)] {
                draw_line(mid, m, mid, si - m, rad, col);
                draw_line(mid - cap, m, mid + cap, m, rad, col);
                draw_line(mid - cap, si - m, mid + cap, si - m, rad, col);
            }
        }
        CursorKind::ResizeEW => {
            let ah = si / 6;
            for &(rad, col) in &[(outer, white), (inner, black)] {
                draw_line(m, mid, si - m, mid, rad, col);
                draw_line(m, mid, m + ah, mid - ah, rad, col);
                draw_line(m, mid, m + ah, mid + ah, rad, col);
                draw_line(si - m, mid, si - m - ah, mid - ah, rad, col);
                draw_line(si - m, mid, si - m - ah, mid + ah, rad, col);
            }
        }
        CursorKind::ResizeNS => {
            let ah = si / 6;
            for &(rad, col) in &[(outer, white), (inner, black)] {
                draw_line(mid, m, mid, si - m, rad, col);
                draw_line(mid, m, mid - ah, m + ah, rad, col);
                draw_line(mid, m, mid + ah, m + ah, rad, col);
                draw_line(mid, si - m, mid - ah, si - m - ah, rad, col);
                draw_line(mid, si - m, mid + ah, si - m - ah, rad, col);
            }
        }
        CursorKind::ResizeNWSE => {
            let ah = si / 6;
            for &(rad, col) in &[(outer, white), (inner, black)] {
                draw_line(m, m, si - m, si - m, rad, col);
                draw_line(m, m, m + ah, m, rad, col);
                draw_line(m, m, m, m + ah, rad, col);
                draw_line(si - m, si - m, si - m - ah, si - m, rad, col);
                draw_line(si - m, si - m, si - m, si - m - ah, rad, col);
            }
        }
        CursorKind::ResizeNESW => {
            let ah = si / 6;
            for &(rad, col) in &[(outer, white), (inner, black)] {
                draw_line(si - m, m, m, si - m, rad, col);
                draw_line(si - m, m, si - m - ah, m, rad, col);
                draw_line(si - m, m, si - m, m + ah, rad, col);
                draw_line(m, si - m, m + ah, si - m, rad, col);
                draw_line(m, si - m, m, si - m - ah, rad, col);
            }
        }
        CursorKind::Wait | CursorKind::Progress => {
            // Crisp ring
            let r_out = (si / 3) as f32;
            let r_in = (si / 5) as f32;
            for y in 0..si {
                for x in 0..si {
                    let dx = (x - mid) as f32;
                    let dy = (y - mid) as f32;
                    let d = (dx * dx + dy * dy).sqrt();
                    if d >= r_in - 1.5 && d <= r_out + 1.5 {
                        let col = if d >= r_in && d <= r_out { black } else { white };
                        plot(x, y, col.0, col.1, col.2, 255);
                    }
                }
            }
        }
        CursorKind::Crosshair
        | CursorKind::Pointer
        | CursorKind::Grab
        | CursorKind::Grabbing
        | CursorKind::Arrow
        | CursorKind::Blank => {
            for &(rad, col) in &[(outer, white), (inner, black)] {
                draw_line(m, mid, si - m, mid, rad, col);
                draw_line(mid, m, mid, si - m, rad, col);
            }
        }
    }

    (s as u16, s as u16, mid as u16, mid as u16, bgra)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fallback_cursor_dimensions_and_blank() {
        let (bw, bh, bx, by, bpx) = synthesize_fallback_cursor(CursorKind::Blank, 48);
        assert_eq!((bw, bh, bx, by), (1, 1, 0, 0));
        assert_eq!(bpx, vec![0, 0, 0, 0]);

        let (tw, th, tx, ty, tpx) = synthesize_fallback_cursor(CursorKind::Text, 48);
        assert_eq!((tw, th, tx, ty), (48, 48, 24, 24));
        assert_eq!(tpx.len(), 48 * 48 * 4);
        assert!(tpx.as_chunks::<4>().0.iter().any(|px| px[3] == 255));
    }

    #[test]
    fn test_cursor_kind_names_non_empty() {
        for kind in [
            CursorKind::Arrow,
            CursorKind::Text,
            CursorKind::Pointer,
            CursorKind::Grab,
            CursorKind::Grabbing,
            CursorKind::Crosshair,
            CursorKind::ResizeEW,
            CursorKind::ResizeNS,
            CursorKind::ResizeNWSE,
            CursorKind::ResizeNESW,
            CursorKind::Wait,
        ] {
            assert!(!kind.xcursor_names().is_empty());
        }
        assert!(CursorKind::Blank.xcursor_names().is_empty());
    }
}
