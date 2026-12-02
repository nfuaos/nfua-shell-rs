//! Native X11 utilities for Notepad: CLIPBOARD selection owner/reader, US+Ukrainian Cyrillic
//! keysym decoding, native HiDPI themed Xcursor loading via `libXcursor.so.1` + XRender,
//! ICCCM `WM_NORMAL_HINTS` / `_NET_FRAME_EXTENTS` geometry helpers, and Google Search launcher.

use std::env;
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::x11::Rect as ScreenRect;
use x11rb::connection::Connection;
use x11rb::protocol::render::{self, CreatePictureAux, PictType};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt, CreateGCAux, EventMask, ImageFormat,
    KeyButMask, PropMode, SelectionNotifyEvent, SelectionRequestEvent, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

pub struct X11Atoms {
    pub wm_protocols: Atom,
    pub wm_delete_window: Atom,
    pub net_wm_name: Atom,
    pub net_frame_extents: Atom,
    pub net_wm_state: Atom,
    pub net_wm_state_max_h: Atom,
    pub net_wm_state_max_v: Atom,
    pub net_wm_window_type: Atom,
    pub net_wm_window_type_dialog: Atom,
    pub clipboard: Atom,
    pub targets: Atom,
    pub utf8_string: Atom,
    pub text_plain_utf8: Atom,
    pub xfer_prop: Atom,
}

impl X11Atoms {
    pub fn intern(conn: &RustConnection) -> Result<Self, String> {
        let get = |name: &[u8]| -> Result<Atom, String> {
            conn.intern_atom(false, name)
                .map_err(|e| format!("{e}"))?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| format!("{e}"))
        };
        Ok(Self {
            wm_protocols: get(b"WM_PROTOCOLS")?,
            wm_delete_window: get(b"WM_DELETE_WINDOW")?,
            net_wm_name: get(b"_NET_WM_NAME")?,
            net_frame_extents: get(b"_NET_FRAME_EXTENTS")?,
            net_wm_state: get(b"_NET_WM_STATE")?,
            net_wm_state_max_h: get(b"_NET_WM_STATE_MAXIMIZED_HORZ")?,
            net_wm_state_max_v: get(b"_NET_WM_STATE_MAXIMIZED_VERT")?,
            net_wm_window_type: get(b"_NET_WM_WINDOW_TYPE")?,
            net_wm_window_type_dialog: get(b"_NET_WM_WINDOW_TYPE_DIALOG")?,
            clipboard: get(b"CLIPBOARD")?,
            targets: get(b"TARGETS")?,
            utf8_string: get(b"UTF8_STRING")?,
            text_plain_utf8: get(b"text/plain;charset=utf-8")?,
            xfer_prop: get(b"NFUA_NOTEPAD_CLIP")?,
        })
    }
}

// ---------------------------------------------------------------------------
// Native HiDPI Themed Xcursor loader (`libXcursor.so.1` + XRender CreateCursor)
// ---------------------------------------------------------------------------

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

fn read_resource_manager_cursor(conn: &RustConnection, root: Window) -> (Option<String>, Option<i32>) {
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

fn read_xsettings_xml_cursor() -> (Option<String>, Option<i32>) {
    let p = paths::xdg_base(XdgKind::Config)
        .join("xfce4/xfconf/xfce-perchannel-xml/xsettings.xml");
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

fn read_xsettings_prop_cursor(conn: &RustConnection, screen_num: usize) -> (Option<String>, Option<i32>) {
    let sel_name = format!("_XSETTINGS_S{screen_num}");
    let Ok(sel_c) = conn.intern_atom(false, sel_name.as_bytes()) else {
        return (None, None);
    };
    let Ok(sel_r) = sel_c.reply() else {
        return (None, None);
    };
    let Ok(own_c) = conn.get_selection_owner(sel_r.atom) else {
        return (None, None);
    };
    let Ok(own_r) = own_c.reply() else {
        return (None, None);
    };
    if own_r.owner == 0 {
        return (None, None);
    }
    let Ok(prop_c) = conn.intern_atom(false, b"_XSETTINGS_SETTINGS") else {
        return (None, None);
    };
    let Ok(prop_r) = prop_c.reply() else {
        return (None, None);
    };
    let Ok(get_c) = conn.get_property(false, own_r.owner, prop_r.atom, prop_r.atom, 0, 16384) else {
        return (None, None);
    };
    let Ok(rep) = get_c.reply() else {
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
        pos += 4; // serial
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

fn detect_cursor_theme_and_size(conn: &RustConnection, screen_num: usize, scale: f32) -> (Option<String>, i32) {
    let root = conn.setup().roots[screen_num].root;
    let env_theme = env::var("XCURSOR_THEME").ok().filter(|s| !s.trim().is_empty());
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

fn find_argb32_pictformat(conn: &RustConnection) -> Option<u32> {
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

fn load_xcursor_render_cursor(
    conn: &RustConnection,
    root: Window,
    argb32_fmt: u32,
    names: &[&str],
    theme: Option<&str>,
    size: i32,
) -> Option<(u32, u32)> {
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
        let load_image: unsafe extern "C" fn(
            *const libc::c_char,
            *const libc::c_char,
            libc::c_int,
        ) -> *mut XcursorImageRaw = std::mem::transmute(load_sym);
        let destroy_image: unsafe extern "C" fn(*mut XcursorImageRaw) =
            std::mem::transmute(destroy_sym);

        let c_theme = theme.and_then(|t| CString::new(t).ok());
        let mut img_ptr: *mut XcursorImageRaw = std::ptr::null_mut();

        // Try configured theme first, then NULL (libXcursor default theme fallback)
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
                let p = load_image(c_name.as_ptr(), t_ptr, size);
                if !p.is_null() {
                    img_ptr = p;
                    break 'outer;
                }
            }
        }

        if img_ptr.is_null() {
            libc::dlclose(h);
            return None;
        }

        let img = &*img_ptr;
        let w = img.width;
        let h_px = img.height;
        let xhot = img.xhot.min(w.saturating_sub(1)) as u16;
        let yhot = img.yhot.min(h_px.saturating_sub(1)) as u16;
        let result = if w > 0 && h_px > 0 && w <= 512 && h_px <= 512 && !img.pixels.is_null() {
            let count = (w as usize) * (h_px as usize);
            let px_u32 = std::slice::from_raw_parts(img.pixels, count);
            let mut bytes = Vec::with_capacity(count * 4);
            for &p in px_u32 {
                bytes.extend_from_slice(&p.to_le_bytes());
            }
            upload_argb32_cursor(conn, root, argb32_fmt, w as u16, h_px as u16, xhot, yhot, &bytes)
                .map(|cid| (cid, w.max(h_px)))
        } else {
            None
        };

        destroy_image(img_ptr);
        libc::dlclose(h);
        result
    }
}

#[allow(clippy::too_many_arguments)]
fn upload_argb32_cursor(
    conn: &RustConnection,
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
    conn.create_gc(gc, pixmap, &CreateGCAux::new()).ok()?;
    let put_ok = conn
        .put_image(ImageFormat::Z_PIXMAP, pixmap, gc, w, h, 0, 0, 0, 32, bgra_bytes)
        .is_ok();
    let pic_ok = put_ok
        && render::create_picture(conn, pic, pixmap, argb32_fmt, &CreatePictureAux::new()).is_ok();
    let cur_ok = pic_ok && render::create_cursor(conn, cursor_id, pic, xhot, yhot).is_ok();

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

/// HiDPI themed X11 cursor controller:
/// - Default pointer regions use `x11rb::NONE` (inherits the exact desktop themed HiDPI arrow).
/// - Text editing regions use the HiDPI themed `"xterm"` / `"text"` I-beam loaded via
///   `libXcursor.so.1` + XRender `create_cursor` (NEVER tiny black legacy core glyph cursors!).
pub struct CursorSet {
    pub ibeam: u32,
    loaded_size_px: u32,
    current_is_ibeam: Option<bool>,
}

impl CursorSet {
    pub fn new(conn: &RustConnection, screen_num: usize, scale: f32) -> Self {
        let root = conn.setup().roots[screen_num].root;
        let (theme, size) = detect_cursor_theme_and_size(conn, screen_num, scale);
        let loaded = find_argb32_pictformat(conn).and_then(|fmt| {
            load_xcursor_render_cursor(
                conn,
                root,
                fmt,
                &["xterm", "text", "ibeam"],
                theme.as_deref(),
                size,
            )
        });
        let (ibeam, loaded_size_px) = loaded.unwrap_or((x11rb::NONE, 0));
        Self {
            ibeam,
            loaded_size_px,
            current_is_ibeam: None,
        }
    }

    pub fn has_themed_ibeam(&self) -> bool {
        self.ibeam != x11rb::NONE
    }

    pub fn loaded_size_px(&self) -> u32 {
        self.loaded_size_px
    }

    pub fn set_ibeam(&mut self, conn: &RustConnection, win: Window, ibeam: bool) {
        if self.current_is_ibeam == Some(ibeam) {
            return;
        }
        self.current_is_ibeam = Some(ibeam);
        let c = if ibeam && self.ibeam != x11rb::NONE {
            self.ibeam
        } else {
            x11rb::NONE
        };
        let _ = conn.change_window_attributes(win, &ChangeWindowAttributesAux::new().cursor(c));
    }

    pub fn release(&self, conn: &RustConnection) {
        if self.ibeam != x11rb::NONE {
            let _ = conn.free_cursor(self.ibeam);
        }
    }
}

// ---------------------------------------------------------------------------
// ICCCM WM_NORMAL_HINTS, EWMH Dialog & Geometry Helpers
// ---------------------------------------------------------------------------

const US_POSITION: u32 = 1 << 0;
const US_SIZE: u32 = 1 << 1;
const P_POSITION: u32 = 1 << 2;
const P_SIZE: u32 = 1 << 3;
const P_MIN_SIZE: u32 = 1 << 4;
const P_MAX_SIZE: u32 = 1 << 5;
const P_WIN_GRAVITY: u32 = 1 << 9;
const NORTH_WEST_GRAVITY: u32 = 1;

/// Set ICCCM `WM_NORMAL_HINTS` (`WM_SIZE_HINTS`, 18 x u32) BEFORE `map_window` so XFWM4
/// maps the window immediately at the exact target position & size with ZERO ghost flash!
#[allow(clippy::too_many_arguments)]
pub fn set_wm_normal_hints(
    conn: &RustConnection,
    win: Window,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    min_w: u32,
    min_h: u32,
    max_size: Option<(u32, u32)>,
    user_pos: bool,
) {
    let mut flags = P_POSITION | P_SIZE | US_SIZE | P_MIN_SIZE | P_WIN_GRAVITY;
    if user_pos {
        flags |= US_POSITION;
    }
    let (max_w, max_h) = if let Some((mw, mh)) = max_size {
        flags |= P_MAX_SIZE;
        (mw, mh)
    } else {
        (0, 0)
    };
    let hints: [u32; 18] = [
        flags,
        x as u32,
        y as u32,
        w,
        h,
        min_w,
        min_h,
        max_w,
        max_h,
        0, // width_inc
        0, // height_inc
        0, // min_aspect.x
        0, // min_aspect.y
        0, // max_aspect.x
        0, // max_aspect.y
        0, // base_width
        0, // base_height
        NORTH_WEST_GRAVITY,
    ];
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NORMAL_HINTS,
        AtomEnum::WM_SIZE_HINTS,
        &hints,
    );
}

/// Set modal dialog EWMH/ICCCM properties (`WM_TRANSIENT_FOR`, `_NET_WM_WINDOW_TYPE_DIALOG`,
/// `WM_PROTOCOLS = WM_DELETE_WINDOW`).
pub fn set_dialog_hints(conn: &RustConnection, dialog: Window, parent: Window, atoms: &X11Atoms) {
    let _ = conn.change_property32(
        PropMode::REPLACE,
        dialog,
        AtomEnum::WM_TRANSIENT_FOR,
        AtomEnum::WINDOW,
        &[parent],
    );
    let _ = conn.change_property32(
        PropMode::REPLACE,
        dialog,
        atoms.net_wm_window_type,
        AtomEnum::ATOM,
        &[atoms.net_wm_window_type_dialog],
    );
    let _ = conn.change_property32(
        PropMode::REPLACE,
        dialog,
        atoms.wm_protocols,
        AtomEnum::ATOM,
        &[atoms.wm_delete_window],
    );
}

/// Read `_NET_FRAME_EXTENTS` `(left, right, top, bottom)` set by XFWM4 (0s if undecorated/headless).
pub fn frame_extents(conn: &RustConnection, win: Window, atoms: &X11Atoms) -> (i32, i32, i32, i32) {
    let Ok(c) = conn.get_property(false, win, atoms.net_frame_extents, AtomEnum::CARDINAL, 0, 4) else {
        return (0, 0, 0, 0);
    };
    let Ok(rep) = c.reply() else {
        return (0, 0, 0, 0);
    };
    let Some(mut vals) = rep.value32() else {
        return (0, 0, 0, 0);
    };
    let l = vals.next().unwrap_or(0) as i32;
    let r = vals.next().unwrap_or(0) as i32;
    let t = vals.next().unwrap_or(0) as i32;
    let b = vals.next().unwrap_or(0) as i32;
    (l, r, t, b)
}

/// Check if `_NET_WM_STATE` currently contains maximized horizontal or vertical flags.
pub fn is_maximized(conn: &RustConnection, win: Window, atoms: &X11Atoms) -> bool {
    let Ok(c) = conn.get_property(false, win, atoms.net_wm_state, AtomEnum::ATOM, 0, 32) else {
        return false;
    };
    let Ok(rep) = c.reply() else {
        return false;
    };
    let Some(vals) = rep.value32() else {
        return false;
    };
    for a in vals {
        if a == atoms.net_wm_state_max_h || a == atoms.net_wm_state_max_v {
            return true;
        }
    }
    false
}

/// Return outer frame top-left `(x, y)` in root pixels (`translate_coordinates` minus
/// `_NET_FRAME_EXTENTS`), preventing vertical titlebar drift across save/restore cycles!
pub fn outer_window_origin(
    conn: &RustConnection,
    win: Window,
    root: Window,
    atoms: &X11Atoms,
) -> (i32, i32) {
    let (cx, cy) = conn
        .translate_coordinates(win, root, 0, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| (r.dst_x as i32, r.dst_y as i32))
        .unwrap_or((0, 0));
    let (fl, _fr, ft, _fb) = frame_extents(conn, win, atoms);
    (cx - fl, cy - ft)
}

/// Clamp window geometry `(x, y, w, h)` in physical pixels cleanly into the monitor workarea.
pub fn clamp_window_rect(x: i32, y: i32, w: u32, h: u32, wa: ScreenRect) -> (i32, i32, u32, u32) {
    let max_w = (wa.width.max(320)) as u32;
    let max_h = (wa.height.max(240)) as u32;
    let cw = w.clamp(320, max_w);
    let ch = h.clamp(240, max_h);
    let max_x = wa.x + (wa.width - cw as i32).max(0);
    let max_y = wa.y + (wa.height - ch as i32).max(0);
    let cx = x.clamp(wa.x, max_x);
    let cy = y.clamp(wa.y, max_y);
    (cx, cy, cw, ch)
}

pub fn set_window_title(conn: &RustConnection, win: Window, atoms: &X11Atoms, title: &str) {
    let _ = conn.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        title.as_bytes(),
    );
    let _ = conn.change_property8(
        PropMode::REPLACE,
        win,
        atoms.net_wm_name,
        atoms.utf8_string,
        title.as_bytes(),
    );
}

pub fn set_wm_class(conn: &RustConnection, win: Window, instance: &str, class_name: &str) {
    nfua_common_rs::window_geom::set_wm_class(conn, win, instance, class_name);
}

// ---------------------------------------------------------------------------
// Search with Google (Ctrl+E) URL encoding & launcher
// ---------------------------------------------------------------------------

/// Build a cleanly percent-encoded Google Search URL for `selected` text
/// (trims whitespace, normalizes newlines to single spaces, caps at 2000 chars).
pub fn build_google_search_url(selected: &str) -> Option<String> {
    let trimmed = selected.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut normalized = String::with_capacity(trimmed.len().min(2048));
    let mut prev_ws = false;
    for ch in trimmed.chars().take(2000) {
        if ch == '\r' || ch == '\n' {
            if !prev_ws {
                normalized.push(' ');
                prev_ws = true;
            }
        } else {
            normalized.push(ch);
            prev_ws = ch == ' ';
        }
    }
    let clean = normalized.trim();
    if clean.is_empty() {
        return None;
    }

    let mut out = String::from("https://www.google.com/search?q=");
    for &b in clean.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    Some(out)
}

/// Open `url` detached via `xdg-open` (or record to `NFUA_TEST_BROWSER_LOG` during automated tests).
pub fn launch_google_search(url: &str) {
    if let Ok(log_path) = env::var("NFUA_TEST_BROWSER_LOG") {
        if !log_path.trim().is_empty() {
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&log_path) {
                let _ = writeln!(f, "{url}");
            }
            return;
        }
    }
    let _ = nfua_common_rs::paths::spawn_reaped(
        Command::new("xdg-open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    );
}

// ---------------------------------------------------------------------------
// X11 CLIPBOARD selection helpers
// ---------------------------------------------------------------------------

pub fn claim_clipboard(conn: &RustConnection, win: Window, atoms: &X11Atoms) {
    let _ = conn.set_selection_owner(win, atoms.clipboard, x11rb::CURRENT_TIME);
    let _ = conn.flush();
}

pub fn handle_selection_request(
    conn: &RustConnection,
    atoms: &X11Atoms,
    req: &SelectionRequestEvent,
    clip_text: &str,
) {
    let prop = if req.property == x11rb::NONE {
        req.target
    } else {
        req.property
    };

    let mut reply_prop = x11rb::NONE;
    if req.selection == atoms.clipboard {
        if req.target == atoms.targets {
            let targets = [
                atoms.targets,
                atoms.utf8_string,
                atoms.text_plain_utf8,
                Atom::from(AtomEnum::STRING),
            ];
            if conn
                .change_property32(PropMode::REPLACE, req.requestor, prop, AtomEnum::ATOM, &targets)
                .is_ok()
            {
                reply_prop = prop;
            }
        } else if req.target == atoms.utf8_string
            || req.target == atoms.text_plain_utf8
            || req.target == Atom::from(AtomEnum::STRING)
        {
            if conn
                .change_property8(
                    PropMode::REPLACE,
                    req.requestor,
                    prop,
                    req.target,
                    clip_text.as_bytes(),
                )
                .is_ok()
            {
                reply_prop = prop;
            }
        }
    }

    let notify = SelectionNotifyEvent {
        response_type: x11rb::protocol::xproto::SELECTION_NOTIFY_EVENT,
        sequence: 0,
        time: req.time,
        requestor: req.requestor,
        selection: req.selection,
        target: req.target,
        property: reply_prop,
    };
    let _ = conn.send_event(false, req.requestor, EventMask::NO_EVENT, notify);
    let _ = conn.flush();
}

/// Read text from X11 `CLIPBOARD`. If we own it ourselves, returns `own_clip` immediately.
pub fn read_clipboard(
    conn: &RustConnection,
    win: Window,
    atoms: &X11Atoms,
    own_clip: &str,
) -> Option<String> {
    if let Ok(cookie) = conn.get_selection_owner(atoms.clipboard) {
        if let Ok(rep) = cookie.reply() {
            if rep.owner == win {
                return (!own_clip.is_empty()).then(|| own_clip.to_string());
            }
            if rep.owner == x11rb::NONE {
                return None;
            }
        }
    }

    for target in [atoms.utf8_string, Atom::from(AtomEnum::STRING)] {
        let _ = conn.delete_property(win, atoms.xfer_prop);
        if conn
            .convert_selection(win, atoms.clipboard, target, atoms.xfer_prop, x11rb::CURRENT_TIME)
            .is_err()
        {
            continue;
        }
        let _ = conn.flush();
        let deadline = Instant::now() + Duration::from_millis(250);
        while Instant::now() < deadline {
            while let Ok(Some(ev)) = conn.poll_for_event() {
                if let Event::SelectionNotify(sn) = ev {
                    if sn.selection == atoms.clipboard && sn.target == target {
                        if sn.property == x11rb::NONE {
                            break;
                        }
                        if let Ok(c) = conn.get_property(
                            true,
                            win,
                            sn.property,
                            AtomEnum::ANY,
                            0,
                            4 * 1024 * 1024,
                        ) {
                            if let Ok(rep) = c.reply() {
                                if !rep.value.is_empty() {
                                    return Some(String::from_utf8_lossy(&rep.value).into_owned());
                                }
                            }
                        }
                    }
                } else if let Event::SelectionRequest(req) = ev {
                    handle_selection_request(conn, atoms, &req, own_clip);
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    None
}

pub fn clipboard_has_owner(conn: &RustConnection, win: Window, atoms: &X11Atoms, own_clip: &str) -> bool {
    if !own_clip.is_empty() {
        return true;
    }
    conn.get_selection_owner(atoms.clipboard)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some_and(|r| r.owner != x11rb::NONE && (r.owner != win || !own_clip.is_empty()))
}

// ---------------------------------------------------------------------------
// US + Ukrainian Cyrillic keysym decoding
// ---------------------------------------------------------------------------

/// Decode an X11 `KeyPress` into a printable Unicode character (supports US English,
/// Ukrainian Cyrillic XKB group 1, CapsLock, and Unicode keysyms `0x0100_0000+`).
pub fn decode_keypress_char(conn: &RustConnection, keycode: u8, state: KeyButMask) -> Option<char> {
    let min_kc = conn.setup().min_keycode;
    if keycode < min_kc {
        return None;
    }
    let rep = conn.get_keyboard_mapping(keycode, 1).ok()?.reply().ok()?;
    let syms = &rep.keysyms;
    if syms.is_empty() {
        return None;
    }
    let shift = state.contains(KeyButMask::SHIFT);
    let caps = state.contains(KeyButMask::LOCK);
    // Bits 13..14 in X11 KeyPress state encode the active XKB group (0 = US, 1 = UA)
    let group = ((u16::from(state) >> 13) & 0x3) as usize;
    let base_col = if group * 2 < syms.len() && syms[group * 2] != 0 {
        group * 2
    } else {
        0
    };
    let unshifted = syms.get(base_col).copied().unwrap_or(0);
    let shifted = syms.get(base_col + 1).copied().unwrap_or(0);
    let sym = if shift && shifted != 0 {
        shifted
    } else {
        unshifted
    };
    let ch = keysym_to_char(sym)?;
    if caps && ch.is_alphabetic() {
        if shift {
            ch.to_lowercase().next()
        } else {
            ch.to_uppercase().next()
        }
    } else {
        Some(ch)
    }
}

pub fn keysym_to_char(sym: u32) -> Option<char> {
    if (0x0020..=0x007e).contains(&sym) || (0x00a0..=0x00ff).contains(&sym) {
        return char::from_u32(sym);
    }
    if (0x0100_0000..=0x0110_ffff).contains(&sym) {
        return char::from_u32(sym - 0x0100_0000);
    }
    // Standard X11 Cyrillic keysyms (Ukrainian + Russian)
    let cyr = match sym {
        0x06a1 => 'ђ',
        0x06a2 => 'ѓ',
        0x06a3 => 'ё',
        0x06a4 => 'є',
        0x06a5 => 'ѕ',
        0x06a6 => 'і',
        0x06a7 => 'ї',
        0x06a8 => 'ј',
        0x06a9 => 'љ',
        0x06aa => 'њ',
        0x06ab => 'ћ',
        0x06ac => 'ќ',
        0x06ad => 'ґ',
        0x06ae => 'ў',
        0x06af => 'џ',
        0x06b0 => '№',
        0x06b1 => 'Ђ',
        0x06b2 => 'Ѓ',
        0x06b3 => 'Ё',
        0x06b4 => 'Є',
        0x06b5 => 'Ѕ',
        0x06b6 => 'І',
        0x06b7 => 'Ї',
        0x06b8 => 'Ј',
        0x06b9 => 'Љ',
        0x06ba => 'Њ',
        0x06bb => 'Ћ',
        0x06bc => 'Ќ',
        0x06bd => 'Ґ',
        0x06be => 'Ў',
        0x06bf => 'Џ',
        0x06c0 => 'ю',
        0x06c1 => 'а',
        0x06c2 => 'б',
        0x06c3 => 'ц',
        0x06c4 => 'д',
        0x06c5 => 'е',
        0x06c6 => 'ф',
        0x06c7 => 'г',
        0x06c8 => 'х',
        0x06c9 => 'и',
        0x06ca => 'й',
        0x06cb => 'к',
        0x06cc => 'л',
        0x06cd => 'м',
        0x06ce => 'н',
        0x06cf => 'о',
        0x06d0 => 'п',
        0x06d1 => 'я',
        0x06d2 => 'р',
        0x06d3 => 'с',
        0x06d4 => 'т',
        0x06d5 => 'у',
        0x06d6 => 'ж',
        0x06d7 => 'в',
        0x06d8 => 'ь',
        0x06d9 => 'ы',
        0x06da => 'з',
        0x06db => 'ш',
        0x06dc => 'э',
        0x06dd => 'щ',
        0x06de => 'ч',
        0x06df => 'ъ',
        0x06e0 => 'Ю',
        0x06e1 => 'А',
        0x06e2 => 'Б',
        0x06e3 => 'Ц',
        0x06e4 => 'Д',
        0x06e5 => 'Е',
        0x06e6 => 'Ф',
        0x06e7 => 'Г',
        0x06e8 => 'Х',
        0x06e9 => 'И',
        0x06ea => 'Й',
        0x06eb => 'К',
        0x06ec => 'Л',
        0x06ed => 'М',
        0x06ee => 'Н',
        0x06ef => 'О',
        0x06f0 => 'П',
        0x06f1 => 'Я',
        0x06f2 => 'Р',
        0x06f3 => 'С',
        0x06f4 => 'Т',
        0x06f5 => 'У',
        0x06f6 => 'Ж',
        0x06f7 => 'В',
        0x06f8 => 'Ь',
        0x06f9 => 'Ы',
        0x06fa => 'З',
        0x06fb => 'Ш',
        0x06fc => 'Э',
        0x06fd => 'Щ',
        0x06fe => 'Ч',
        0x06ff => 'Ъ',
        _ => return None,
    };
    Some(cyr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_google_search_url_encoding() {
        assert_eq!(build_google_search_url("   \n\t  "), None);
        assert_eq!(
            build_google_search_url("  rust x11 & utf8+test  ").as_deref(),
            Some("https://www.google.com/search?q=rust%20x11%20%26%20utf8%2Btest")
        );
        assert_eq!(
            build_google_search_url("line1\r\nline2").as_deref(),
            Some("https://www.google.com/search?q=line1%20line2")
        );
        let cyr = build_google_search_url("Київ").expect("cyrillic url");
        assert!(cyr.starts_with("https://www.google.com/search?q=%D0%9A%D0%B8%D1%97%D0%B2"));
    }

    #[test]
    fn test_clamp_window_rect_keeps_window_inside_workarea() {
        let wa = ScreenRect {
            x: 0,
            y: 0,
            width: 3840,
            height: 2080,
        };
        let (x, y, w, h) = clamp_window_rect(5000, -200, 1600, 1200, wa);
        assert_eq!((x, y, w, h), (2240, 0, 1600, 1200));
    }
}
