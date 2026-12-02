//! Native X11 utilities for `nfua-run-rs`:
//! - Interned EWMH/ICCCM atoms
//! - HiDPI desktop-themed Xcursor loading via `dlopen("libXcursor.so.1")` + `XRender`
//!   (NEVER legacy 16x16 1-bit `create_glyph_cursor`!)
//! - `WM_NORMAL_HINTS` (`USPosition | PPosition | PMinSize | PMaxSize | NorthWestGravity`)
//! - `_NET_WM_ICON` multi-size icon upload
//! - Outer frame position query (`translate_coordinates` minus `_NET_FRAME_EXTENTS`)
//! - X11 `CLIPBOARD` selection owner & reader (`Ctrl+C` / `Ctrl+X` / `Ctrl+V`)
//! - US English + Ukrainian Cyrillic XKB KeyPress character decoding

use std::env;
use std::ffi::CString;
use std::fs;
use std::time::{Duration, Instant};

use nfua_common_rs::icon_loader::IconPixmap;
use nfua_common_rs::paths::{self, XdgKind};
use x11rb::connection::Connection;
use x11rb::protocol::render::{self, ConnectionExt as RenderExt, CreatePictureAux};
use x11rb::protocol::shape::{ConnectionExt as ShapeExt, SK, SO};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageData, ClientMessageEvent, ClipOrdering,
    ConfigureWindowAux, ConnectionExt, CreateGCAux, EventMask, ImageFormat, InputFocus, KeyButMask,
    PropMode, Rectangle, SelectionNotifyEvent, SelectionRequestEvent, StackMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::config_store::FrameExtents;

pub struct X11Atoms {
    pub wm_protocols: Atom,
    pub wm_delete_window: Atom,
    pub wm_normal_hints: Atom,
    pub net_wm_name: Atom,
    pub net_wm_icon: Atom,
    pub net_wm_window_type: Atom,
    pub net_wm_window_type_dialog: Atom,
    pub net_frame_extents: Atom,
    pub net_active_window: Atom,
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
            wm_normal_hints: Atom::from(AtomEnum::WM_NORMAL_HINTS),
            net_wm_name: get(b"_NET_WM_NAME")?,
            net_wm_icon: get(b"_NET_WM_ICON")?,
            net_wm_window_type: get(b"_NET_WM_WINDOW_TYPE")?,
            net_wm_window_type_dialog: get(b"_NET_WM_WINDOW_TYPE_DIALOG")?,
            net_frame_extents: get(b"_NET_FRAME_EXTENTS")?,
            net_active_window: get(b"_NET_ACTIVE_WINDOW")?,
            clipboard: get(b"CLIPBOARD")?,
            targets: get(b"TARGETS")?,
            utf8_string: get(b"UTF8_STRING")?,
            text_plain_utf8: get(b"text/plain;charset=utf-8")?,
            xfer_prop: get(b"NFUA_RUN_CLIP")?,
        })
    }
}

// ---------------------------------------------------------------------------
// HiDPI Themed Xcursor Loader via libXcursor.so.1 + XRender (zero legacy 16x16 glyphs)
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

fn active_cursor_theme() -> Option<String> {
    if let Ok(t) = env::var("XCURSOR_THEME") {
        let tr = t.trim();
        if !tr.is_empty() {
            return Some(tr.to_string());
        }
    }
    let p = paths::xdg_base(XdgKind::Config)
        .join("xfce4/xfconf/xfce-perchannel-xml/xsettings.xml");
    let raw = fs::read_to_string(p).ok()?;
    let idx = raw.find("name=\"CursorThemeName\"")?;
    let tail = &raw[idx..];
    let vpos = tail.find("value=\"")?;
    let rest = &tail[vpos + 7..];
    let end = rest.find('"')?;
    let name = rest[..end].trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

fn active_cursor_size(scale: f32) -> i32 {
    if let Ok(s) = env::var("XCURSOR_SIZE") {
        if let Ok(v) = s.trim().parse::<i32>() {
            if (16..=128).contains(&v) {
                return v;
            }
        }
    }
    ((24.0 * scale.max(1.0)).round() as i32).clamp(24, 96)
}

fn find_argb32_pictformat(conn: &RustConnection) -> Option<render::Pictformat> {
    let rep = conn.render_query_pict_formats().ok()?.reply().ok()?;
    for fmt in &rep.formats {
        if fmt.type_ == render::PictType::DIRECT
            && fmt.depth == 32
            && fmt.direct.alpha_shift == 24
            && fmt.direct.alpha_mask == 0xff
            && fmt.direct.red_shift == 16
            && fmt.direct.red_mask == 0xff
            && fmt.direct.green_shift == 8
            && fmt.direct.green_mask == 0xff
            && fmt.direct.blue_shift == 0
            && fmt.direct.blue_mask == 0xff
        {
            return Some(fmt.id);
        }
    }
    None
}

fn load_themed_xcursor(
    conn: &RustConnection,
    root: Window,
    names: &[&str],
    scale: f32,
) -> Option<u32> {
    let pict_fmt = find_argb32_pictformat(conn)?;
    let theme = active_cursor_theme();
    let size = active_cursor_size(scale);

    unsafe {
        let handle = libc::dlopen(c"libXcursor.so.1".as_ptr(), libc::RTLD_LAZY);
        if handle.is_null() {
            return None;
        }
        let load_sym = libc::dlsym(handle, c"XcursorLibraryLoadImage".as_ptr());
        let free_sym = libc::dlsym(handle, c"XcursorImageDestroy".as_ptr());
        if load_sym.is_null() || free_sym.is_null() {
            libc::dlclose(handle);
            return None;
        }
        let load_fn: unsafe extern "C" fn(
            *const libc::c_char,
            *const libc::c_char,
            libc::c_int,
        ) -> *mut XcursorImageRaw = std::mem::transmute(load_sym);
        let free_fn: unsafe extern "C" fn(*mut XcursorImageRaw) = std::mem::transmute(free_sym);

        let c_theme = theme.as_deref().and_then(|t| CString::new(t).ok());
        let theme_ptr = c_theme
            .as_ref()
            .map(|c| c.as_ptr())
            .unwrap_or(std::ptr::null());

        let mut loaded: *mut XcursorImageRaw = std::ptr::null_mut();
        for &name in names {
            if let Ok(c_name) = CString::new(name) {
                loaded = load_fn(c_name.as_ptr(), theme_ptr, size);
                if loaded.is_null() && !theme_ptr.is_null() {
                    loaded = load_fn(c_name.as_ptr(), std::ptr::null(), size);
                }
                if !loaded.is_null() {
                    break;
                }
            }
        }
        if loaded.is_null() {
            libc::dlclose(handle);
            return None;
        }

        let img = &*loaded;
        let w = img.width.clamp(1, 256) as u16;
        let h = img.height.clamp(1, 256) as u16;
        let xhot = (img.xhot as u16).min(w.saturating_sub(1));
        let yhot = (img.yhot as u16).min(h.saturating_sub(1));
        let pixel_count = (w as usize) * (h as usize);
        let mut bytes = Vec::with_capacity(pixel_count * 4);
        if !img.pixels.is_null() {
            let slice = std::slice::from_raw_parts(img.pixels, pixel_count);
            for &argb in slice {
                bytes.extend_from_slice(&argb.to_ne_bytes());
            }
        }
        free_fn(loaded);
        libc::dlclose(handle);

        if bytes.len() != pixel_count * 4 {
            return None;
        }

        let pixmap = conn.generate_id().ok()?;
        let gc = conn.generate_id().ok()?;
        let picture = conn.generate_id().ok()?;
        let cursor = conn.generate_id().ok()?;

        conn.create_pixmap(32, pixmap, root, w, h).ok()?;
        conn.create_gc(gc, pixmap, &CreateGCAux::new().graphics_exposures(0))
            .ok()?;
        conn.put_image(ImageFormat::Z_PIXMAP, pixmap, gc, w, h, 0, 0, 0, 32, &bytes)
            .ok()?;
        conn.render_create_picture(picture, pixmap, pict_fmt, &CreatePictureAux::new())
            .ok()?;
        conn.render_create_cursor(cursor, picture, xhot, yhot).ok()?;

        let _ = conn.render_free_picture(picture);
        let _ = conn.free_gc(gc);
        let _ = conn.free_pixmap(pixmap);
        Some(cursor)
    }
}

pub struct ThemedCursors {
    ibeam: Option<u32>,
    current_is_ibeam: Option<bool>,
}

impl ThemedCursors {
    pub fn new(conn: &RustConnection, root: Window, scale: f32) -> Self {
        let ibeam = load_themed_xcursor(conn, root, &["xterm", "text", "ibeam"], scale);
        Self {
            ibeam,
            current_is_ibeam: None,
        }
    }

    pub fn set_ibeam(&mut self, conn: &RustConnection, win: Window, ibeam: bool) {
        if self.current_is_ibeam == Some(ibeam) {
            return;
        }
        self.current_is_ibeam = Some(ibeam);
        // `x11rb::NONE` inherits the desktop's native HiDPI root pointer cursor cleanly!
        let c = if ibeam {
            self.ibeam.unwrap_or(x11rb::NONE)
        } else {
            x11rb::NONE
        };
        let _ = conn.change_window_attributes(win, &ChangeWindowAttributesAux::new().cursor(c));
    }

    pub fn release(&mut self, conn: &RustConnection) {
        if let Some(c) = self.ibeam.take() {
            let _ = conn.free_cursor(c);
        }
    }
}

// ---------------------------------------------------------------------------
// Window Properties, Geometry & Focus
// ---------------------------------------------------------------------------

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

pub fn set_dialog_type(conn: &RustConnection, win: Window, atoms: &X11Atoms) {
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.net_wm_window_type,
        AtomEnum::ATOM,
        &[atoms.net_wm_window_type_dialog],
    );
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.wm_protocols,
        AtomEnum::ATOM,
        &[atoms.wm_delete_window],
    );
}

/// Set ICCCM `WM_NORMAL_HINTS` with `USPosition | PPosition | PMinSize | PMaxSize | PWinGravity`
/// (`NorthWestGravity = 1`) so xfwm4 honours the exact target `(x, y)` with zero flash or drift.
pub fn set_wm_normal_hints_fixed(
    conn: &RustConnection,
    win: Window,
    atoms: &X11Atoms,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
) {
    // ICCCM WM_SIZE_HINTS layout (18 x u32):
    // [0] flags, [1] x, [2] y, [3] w, [4] h, [5] min_w, [6] min_h,
    // [7] max_w, [8] max_h, [9..17] inc/aspect/base, [17] win_gravity
    const US_POSITION: u32 = 1 << 0;
    const P_POSITION: u32 = 1 << 2;
    const P_MIN_SIZE: u32 = 1 << 4;
    const P_MAX_SIZE: u32 = 1 << 5;
    const P_WIN_GRAVITY: u32 = 1 << 9;
    const NORTH_WEST_GRAVITY: u32 = 1;

    let mut hints = [0u32; 18];
    hints[0] = US_POSITION | P_POSITION | P_MIN_SIZE | P_MAX_SIZE | P_WIN_GRAVITY;
    hints[1] = x as u32;
    hints[2] = y as u32;
    hints[3] = w;
    hints[4] = h;
    hints[5] = w;
    hints[6] = h;
    hints[7] = w;
    hints[8] = h;
    hints[17] = NORTH_WEST_GRAVITY;

    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.wm_normal_hints,
        AtomEnum::WM_SIZE_HINTS,
        &hints,
    );
}

pub fn set_net_wm_icon(conn: &RustConnection, win: Window, atoms: &X11Atoms, icons: &[IconPixmap]) {
    let mut data = Vec::new();
    for ic in icons {
        data.push(ic.w);
        data.push(ic.h);
        for px in ic.rgba.chunks_exact(4) {
            let argb = ((px[3] as u32) << 24)
                | ((px[0] as u32) << 16)
                | ((px[1] as u32) << 8)
                | (px[2] as u32);
            data.push(argb);
        }
    }
    if !data.is_empty() {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms.net_wm_icon,
            AtomEnum::CARDINAL,
            &data,
        );
    }
}

pub fn query_frame_extents(
    conn: &RustConnection,
    win: Window,
    atoms: &X11Atoms,
) -> Option<FrameExtents> {
    let rep = conn
        .get_property(false, win, atoms.net_frame_extents, AtomEnum::CARDINAL, 0, 4)
        .ok()?
        .reply()
        .ok()?;
    let mut vals = rep.value32()?;
    let left = vals.next()? as i32;
    let right = vals.next()? as i32;
    let top = vals.next()? as i32;
    let bottom = vals.next()? as i32;
    Some(FrameExtents {
        left,
        right,
        top,
        bottom,
    })
}

/// Query inner client origin on root screen via `translate_coordinates`.
pub fn client_screen_pos(conn: &RustConnection, root: Window, win: Window) -> Option<(i32, i32)> {
    let rep = conn.translate_coordinates(win, root, 0, 0).ok()?.reply().ok()?;
    Some((i32::from(rep.dst_x), i32::from(rep.dst_y)))
}

/// Query outer frame top-left `(x, y)` = `client_screen_pos - _NET_FRAME_EXTENTS (left, top)`.
pub fn outer_window_pos(
    conn: &RustConnection,
    root: Window,
    win: Window,
    atoms: &X11Atoms,
) -> Option<(i32, i32)> {
    let (cx, cy) = client_screen_pos(conn, root, win)?;
    let ext = query_frame_extents(conn, win, atoms).unwrap_or(FrameExtents {
        left: 0,
        right: 0,
        top: 0,
        bottom: 0,
    });
    Some((cx - ext.left, cy - ext.top))
}

pub fn raise_and_focus(conn: &RustConnection, root: Window, win: Window, atoms: &X11Atoms) {
    let _ = conn.configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
    let ev = ClientMessageEvent {
        response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
        format: 32,
        sequence: 0,
        window: win,
        type_: atoms.net_active_window,
        data: ClientMessageData::from([1u32, x11rb::CURRENT_TIME, 0, 0, 0]),
    };
    let _ = conn.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT,
        ev,
    );
    let _ = conn.set_input_focus(InputFocus::PARENT, win, x11rb::CURRENT_TIME);
    let _ = conn.flush();
}

/// Apply or clear an X11 SHAPE rounded-corner bounding mask for override-redirect popups
/// (works cleanly without a compositor).
pub fn apply_popup_shape(conn: &RustConnection, win: Window, w: i32, h: i32, radius_px: i32) {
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
        let _ = conn.shape_rectangles(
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
        let dx = (rf - (rf * rf - dy * dy).max(0.0).sqrt()).floor().max(0.0) as i32;
        let x = dx.min(w - 1);
        let rw = (w - 2 * x).max(1);
        rects.push(Rectangle {
            x: x as i16,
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
        let dx = (rf - (rf * rf - dy * dy).max(0.0).sqrt()).floor().max(0.0) as i32;
        let x = dx.min(w - 1);
        let rw = (w - 2 * x).max(1);
        rects.push(Rectangle {
            x: x as i16,
            y: row as i16,
            width: rw as u16,
            height: 1,
        });
    }
    let _ = conn.shape_rectangles(
        SO::SET,
        SK::BOUNDING,
        ClipOrdering::YX_BANDED,
        win,
        0,
        0,
        &rects,
    );
}

// ---------------------------------------------------------------------------
// X11 Clipboard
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
        let deadline = Instant::now() + Duration::from_millis(200);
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
                            1024 * 1024,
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

// ---------------------------------------------------------------------------
// US + Ukrainian Cyrillic KeyPress character decoder
// ---------------------------------------------------------------------------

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
