//! Native X11 utilities for Sticky Notes:
//! - Zero-flicker window setup (`BackPixmap::NONE`, `NorthWestGravity`, `WM_NORMAL_HINTS`, `_MOTIF_WM_HINTS`)
//! - Exact outer geometry (`translate_coordinates` minus `_NET_FRAME_EXTENTS`)
//! - `_NET_WM_STATE_ABOVE` (Keep on top) & `_NET_WM_MOVERESIZE`
//! - Genuine HiDPI themed Xcursors via `Xcur` binary parser + XRender `create_cursor` (ZERO `create_glyph_cursor`!)
//! - Full X11 CLIPBOARD (plain text + `text/html`)
//! - US + Ukrainian `KeyPress` decoding through the shared `nfua_common_rs::xkb` keymap

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::render::{self, ConnectionExt as RenderConnectionExt, CreatePictureAux, PictType};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt, CreateGCAux,
    EventMask, ImageFormat, KeyButMask, PropMode, SelectionNotifyEvent, SelectionRequestEvent,
    Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

pub struct X11Atoms {
    pub wm_protocols: Atom,
    pub wm_delete_window: Atom,
    pub net_wm_name: Atom,
    pub net_wm_state: Atom,
    pub net_wm_state_above: Atom,
    pub net_wm_moveresize: Atom,
    pub net_frame_extents: Atom,
    pub net_active_window: Atom,
    pub net_workarea: Atom,
    pub motif_wm_hints: Atom,
    pub clipboard: Atom,
    pub targets: Atom,
    pub utf8_string: Atom,
    pub text_plain_utf8: Atom,
    pub text_plain: Atom,
    pub text_atom: Atom,
    pub text_html: Atom,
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
            net_wm_state: get(b"_NET_WM_STATE")?,
            net_wm_state_above: get(b"_NET_WM_STATE_ABOVE")?,
            net_wm_moveresize: get(b"_NET_WM_MOVERESIZE")?,
            net_frame_extents: get(b"_NET_FRAME_EXTENTS")?,
            net_active_window: get(b"_NET_ACTIVE_WINDOW")?,
            net_workarea: get(b"_NET_WORKAREA")?,
            motif_wm_hints: get(b"_MOTIF_WM_HINTS")?,
            clipboard: get(b"CLIPBOARD")?,
            targets: get(b"TARGETS")?,
            utf8_string: get(b"UTF8_STRING")?,
            text_plain_utf8: get(b"text/plain;charset=utf-8")?,
            text_plain: get(b"text/plain")?,
            text_atom: get(b"TEXT")?,
            text_html: get(b"text/html")?,
            xfer_prop: get(b"NFUA_STICKY_CLIP")?,
        })
    }
}

// ---------------------------------------------------------------------------
// Window hints, frameless chrome, always-on-top, outer geometry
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

pub fn set_wm_protocols(conn: &RustConnection, win: Window, atoms: &X11Atoms) {
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.wm_protocols,
        AtomEnum::ATOM,
        &[atoms.wm_delete_window],
    );
}

/// Remove WM titlebar/borders via `_MOTIF_WM_HINTS` (frameless sticky note).
pub fn set_frameless(conn: &RustConnection, win: Window, atoms: &X11Atoms) {
    // MotifWmHints: flags=2 (MWM_HINTS_DECORATIONS), functions=0, decorations=0, input_mode=0, status=0
    let hints: [u32; 5] = [2, 0, 0, 0, 0];
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.motif_wm_hints,
        atoms.motif_wm_hints,
        &hints,
    );
}

/// ICCCM WM_SIZE_HINTS words (18 x 32-bit): USPosition | PPosition | PMinSize | PWinGravity,
/// plus PMaxSize when `max` is given (a fixed-size dialog).
pub fn size_hints_words(
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    min_w: i32,
    min_h: i32,
    max: Option<(i32, i32)>,
) -> [u32; 18] {
    let mut hints = [0u32; 18];
    hints[0] = 1 | 4 | 16 | 512;
    hints[1] = x as u32;
    hints[2] = y as u32;
    hints[3] = w.max(1) as u32;
    hints[4] = h.max(1) as u32;
    hints[5] = min_w.max(1) as u32;
    hints[6] = min_h.max(1) as u32;
    if let Some((max_w, max_h)) = max {
        hints[0] |= 32; // PMaxSize
        hints[7] = max_w.max(1) as u32;
        hints[8] = max_h.max(1) as u32;
    }
    hints[17] = 1; // NorthWestGravity = 1
    hints
}

/// Set `WM_NORMAL_HINTS` (`USPosition | PPosition | PMinSize | PWinGravity`, `NorthWestGravity`)
/// BEFORE `map_window` so the WM places the window at exact `(x, y)` with zero flash/drift.
#[allow(clippy::too_many_arguments)]
pub fn set_normal_hints(
    conn: &RustConnection,
    win: Window,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    min_w: i32,
    min_h: i32,
) {
    let hints = size_hints_words(x, y, w, h, min_w, min_h, None);
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NORMAL_HINTS,
        AtomEnum::WM_SIZE_HINTS,
        &hints,
    );
}

/// Fixed-size dialog (confirm / about): min = max size and `_NET_WM_WINDOW_TYPE_DIALOG`, so the
/// window manager offers no maximize / resize. The dialogs paint a fixed `w` x `h` surface: a
/// resized or maximized frame showed stale garbage around it.
pub fn set_fixed_dialog_hints(conn: &RustConnection, win: Window, x: i32, y: i32, w: i32, h: i32) {
    let hints = size_hints_words(x, y, w, h, w, h, Some((w, h)));
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NORMAL_HINTS,
        AtomEnum::WM_SIZE_HINTS,
        &hints,
    );
    let atom = |name: &[u8]| {
        conn.intern_atom(false, name)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.atom)
    };
    if let (Some(wt), Some(dlg)) = (atom(b"_NET_WM_WINDOW_TYPE"), atom(b"_NET_WM_WINDOW_TYPE_DIALOG")) {
        let _ = conn.change_property32(PropMode::REPLACE, win, wt, AtomEnum::ATOM, &[dlg]);
    }
}

pub fn set_always_on_top(
    conn: &RustConnection,
    root: Window,
    win: Window,
    atoms: &X11Atoms,
    on: bool,
    mapped: bool,
) {
    if mapped {
        let action: u32 = if on { 1 } else { 0 }; // _NET_WM_STATE_ADD / _NET_WM_STATE_REMOVE
        let ev = ClientMessageEvent::new(
            32,
            win,
            atoms.net_wm_state,
            [action, atoms.net_wm_state_above, 0, 1, 0],
        );
        let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
        let _ = conn.send_event(false, root, mask, ev);
    }
    if on {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms.net_wm_state,
            AtomEnum::ATOM,
            &[atoms.net_wm_state_above],
        );
    } else {
        let _ = conn.delete_property(win, atoms.net_wm_state);
    }
    let _ = conn.flush();
}

pub fn raise_and_activate(conn: &RustConnection, root: Window, win: Window, atoms: &X11Atoms) {
    let _ = conn.configure_window(
        win,
        &x11rb::protocol::xproto::ConfigureWindowAux::new()
            .stack_mode(x11rb::protocol::xproto::StackMode::ABOVE),
    );
    let ev = ClientMessageEvent::new(32, win, atoms.net_active_window, [1, 0, 0, 0, 0]);
    let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
    let _ = conn.send_event(false, root, mask, ev);
    let _ = conn.set_input_focus(x11rb::protocol::xproto::InputFocus::POINTER_ROOT, win, x11rb::CURRENT_TIME);
    let _ = conn.flush();
}

/// Ask WM to initiate interactive move (`direction=8`) or edge resize (`0..=7`).
pub fn start_wm_moveresize(
    conn: &RustConnection,
    root: Window,
    win: Window,
    atoms: &X11Atoms,
    root_pos: (i32, i32),
    direction: u32,
    button: u32,
) {
    let (root_x, root_y) = root_pos;
    let _ = conn.ungrab_pointer(x11rb::CURRENT_TIME);
    let ev = ClientMessageEvent::new(
        32,
        win,
        atoms.net_wm_moveresize,
        [root_x as u32, root_y as u32, direction, button, 1],
    );
    let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
    let _ = conn.send_event(false, root, mask, ev);
    let _ = conn.flush();
}

pub fn has_wm(conn: &RustConnection, root: Window) -> bool {
    let Ok(atom_c) = conn.intern_atom(false, b"_NET_SUPPORTING_WM_CHECK") else {
        return false;
    };
    let Ok(atom_r) = atom_c.reply() else {
        return false;
    };
    conn.get_property(false, root, atom_r.atom, AtomEnum::WINDOW, 0, 1)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32()?.next())
        .is_some_and(|w| w != 0)
}

/// Read exact outer window geometry `[x, y, w, h]` using `translate_coordinates` minus `_NET_FRAME_EXTENTS`.
pub fn outer_geometry(
    conn: &RustConnection,
    win: Window,
    root: Window,
    atoms: &X11Atoms,
) -> Option<[i32; 4]> {
    let geom = conn.get_geometry(win).ok()?.reply().ok()?;
    let tr = conn.translate_coordinates(win, root, 0, 0).ok()?.reply().ok()?;
    let mut left = 0i32;
    let mut top = 0i32;
    if let Ok(c) = conn.get_property(false, win, atoms.net_frame_extents, AtomEnum::CARDINAL, 0, 4) {
        if let Ok(r) = c.reply() {
            if let Some(mut vals) = r.value32() {
                left = vals.next().unwrap_or(0) as i32;
                let _right = vals.next().unwrap_or(0);
                top = vals.next().unwrap_or(0) as i32;
            }
        }
    }
    Some([
        (tr.dst_x as i32) - left,
        (tr.dst_y as i32) - top,
        geom.width as i32,
        geom.height as i32,
    ])
}

/// Read screen workarea `[x, y, w, h]` from `_NET_WORKAREA` or fallback to root dimensions.
pub fn workarea(conn: &RustConnection, screen_num: usize, atoms: &X11Atoms) -> [i32; 4] {
    let scr = &conn.setup().roots[screen_num];
    if let Ok(c) = conn.get_property(false, scr.root, atoms.net_workarea, AtomEnum::CARDINAL, 0, 4) {
        if let Ok(r) = c.reply() {
            if let Some(mut vals) = r.value32() {
                let x = vals.next().unwrap_or(0) as i32;
                let y = vals.next().unwrap_or(0) as i32;
                let w = vals.next().unwrap_or(scr.width_in_pixels as u32) as i32;
                let h = vals.next().unwrap_or(scr.height_in_pixels as u32) as i32;
                if w > 100 && h > 100 {
                    return [x, y, w, h];
                }
            }
        }
    }
    [0, 0, scr.width_in_pixels as i32, scr.height_in_pixels as i32]
}

// ---------------------------------------------------------------------------
// HiDPI Themed Xcursor Loader (pure Rust Xcur parser + XRender create_cursor)
// ZERO legacy 16x16 create_glyph_cursor!
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CursorKind {
    Default, // x11rb::NONE -> inherits desktop HiDPI themed arrow
    IBeam,
    ResizeH,
    ResizeV,
    ResizeDiagNWSE,
    ResizeDiagNESW,
    Hand,
}

pub struct HiDpiCursors {
    cursors: HashMap<CursorKind, u32>,
    applied: HashMap<Window, CursorKind>,
}

impl HiDpiCursors {
    pub fn new(conn: &RustConnection, root: Window, scale: f32) -> Self {
        let mut cursors = HashMap::new();
        let target_px = detect_cursor_size(scale);
        let argb_fmt = find_argb32_pictformat(conn);

        if let Some(fmt_id) = argb_fmt {
            let specs: &[(CursorKind, &[&str])] = &[
                (CursorKind::IBeam, &["xterm", "text", "ibeam"]),
                (CursorKind::ResizeH, &["sb_h_double_arrow", "ew-resize", "size_hor"]),
                (CursorKind::ResizeV, &["sb_v_double_arrow", "ns-resize", "size_ver"]),
                (CursorKind::ResizeDiagNWSE, &["top_left_corner", "nwse-resize", "size_fdiag", "bd_double_arrow"]),
                (CursorKind::ResizeDiagNESW, &["top_right_corner", "nesw-resize", "size_bdiag", "fd_double_arrow"]),
                (CursorKind::Hand, &["hand2", "pointer", "hand1"]),
            ];
            let themes = cursor_theme_search_order();
            for &(kind, names) in specs {
                let img = find_xcursor_image(&themes, names, target_px)
                    .unwrap_or_else(|| synthesize_hidpi_cursor(kind, target_px));
                if let Some(cid) = upload_render_cursor(conn, root, fmt_id, &img) {
                    cursors.insert(kind, cid);
                }
            }
        }
        Self {
            cursors,
            applied: HashMap::new(),
        }
    }

    pub fn set(&mut self, conn: &RustConnection, win: Window, kind: CursorKind) {
        if self.applied.get(&win).copied() == Some(kind) {
            return;
        }
        self.applied.insert(win, kind);
        let cid = match kind {
            CursorKind::Default => x11rb::NONE,
            other => self.cursors.get(&other).copied().unwrap_or(x11rb::NONE),
        };
        let _ = conn.change_window_attributes(win, &ChangeWindowAttributesAux::new().cursor(cid));
    }

    pub fn forget_window(&mut self, win: Window) {
        self.applied.remove(&win);
    }

    pub fn release(&self, conn: &RustConnection) {
        for &cid in self.cursors.values() {
            if cid != x11rb::NONE {
                let _ = conn.free_cursor(cid);
            }
        }
    }
}

struct XcurImage {
    width: u32,
    height: u32,
    xhot: u16,
    yhot: u16,
    /// Premultiplied ARGB32 (little-endian BGRA bytes)
    bgra: Vec<u8>,
}

fn detect_cursor_size(scale: f32) -> u32 {
    if let Ok(v) = env::var("XCURSOR_SIZE") {
        if let Ok(n) = v.trim().parse::<u32>() {
            if (16..=128).contains(&n) {
                return n;
            }
        }
    }
    ((24.0 * scale.max(1.0)).round() as u32).clamp(24, 96)
}

fn cursor_theme_search_order() -> Vec<String> {
    let mut out = Vec::new();
    let mut push_unique = |s: String| {
        let t = s.trim().to_string();
        if !t.is_empty() && !out.contains(&t) {
            out.push(t);
        }
    };
    if let Ok(t) = env::var("XCURSOR_THEME") {
        push_unique(t);
    }
    // Check ~/.icons/default/index.theme -> Inherits=...
    if let Ok(home) = env::var("HOME") {
        let idx = PathBuf::from(&home).join(".icons/default/index.theme");
        if let Ok(txt) = fs::read_to_string(idx) {
            for line in txt.lines() {
                if let Some(rest) = line.trim().strip_prefix("Inherits=") {
                    for part in rest.split([',', ':']) {
                        push_unique(part.to_string());
                    }
                }
            }
        }
    }
    push_unique("NFUA-Cursors".to_string());
    push_unique("Adwaita".to_string());
    push_unique("default".to_string());
    out
}

fn find_xcursor_image(themes: &[String], names: &[&str], target_px: u32) -> Option<XcurImage> {
    let mut dirs = Vec::new();
    if let Ok(home) = env::var("HOME") {
        dirs.push(PathBuf::from(&home).join(".icons"));
        dirs.push(PathBuf::from(&home).join(".local/share/icons"));
    }
    dirs.push(PathBuf::from("/usr/share/icons"));

    for theme in themes {
        for base in &dirs {
            let cdir = base.join(theme).join("cursors");
            if !cdir.is_dir() {
                continue;
            }
            for &name in names {
                let p = cdir.join(name);
                if let Some(img) = parse_xcursor_file(&p, target_px) {
                    return Some(img);
                }
            }
        }
    }
    None
}

/// Pure-Rust parser for the freedesktop `Xcur` binary cursor format.
fn parse_xcursor_file(path: &Path, target_px: u32) -> Option<XcurImage> {
    let data = fs::read(path).ok()?;
    if data.len() < 16 || &data[0..4] != b"Xcur" {
        return None;
    }
    let u32_le = |off: usize| -> Option<u32> {
        let slice = data.get(off..off + 4)?;
        Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
    };
    let header_len = u32_le(4)? as usize;
    let ntoc = u32_le(12)? as usize;
    let mut best_pos: Option<usize> = None;
    let mut best_diff = u32::MAX;

    for i in 0..ntoc {
        let toc_off = header_len + i * 12;
        let chunk_type = u32_le(toc_off)?;
        let subtype = u32_le(toc_off + 4)?;
        let pos = u32_le(toc_off + 8)? as usize;
        if chunk_type == 0xfffd_0002 {
            // XCURSOR_IMAGE_TYPE
            let diff = subtype.abs_diff(target_px);
            if diff < best_diff {
                best_diff = diff;
                best_pos = Some(pos);
            }
        }
    }
    let pos = best_pos?;
    let width = u32_le(pos + 16)?;
    let height = u32_le(pos + 20)?;
    let xhot = u32_le(pos + 24)?;
    let yhot = u32_le(pos + 28)?;
    if width == 0 || height == 0 || width > 256 || height > 256 {
        return None;
    }
    let px_off = pos + 36;
    let byte_len = (width as usize) * (height as usize) * 4;
    let raw = data.get(px_off..px_off + byte_len)?;
    // Xcur stores premultiplied ARGB32 in little-endian (= BGRA bytes, exact match for XRender ARGB32!)
    Some(XcurImage {
        width,
        height,
        xhot: xhot.min(width.saturating_sub(1)) as u16,
        yhot: yhot.min(height.saturating_sub(1)) as u16,
        bgra: raw.to_vec(),
    })
}

/// Crisp HiDPI ARGB fallback cursor (used only if no Xcursor theme exists on a minimal system).
fn synthesize_hidpi_cursor(kind: CursorKind, size: u32) -> XcurImage {
    let s = size.clamp(24, 64);
    let mut bgra = vec![0u8; (s * s * 4) as usize];
    let mut put = |x: i32, y: i32, r: u8, g: u8, b: u8, a: u8| {
        if x >= 0 && y >= 0 && (x as u32) < s && (y as u32) < s {
            let i = ((y as u32) * s + (x as u32)) as usize * 4;
            bgra[i] = b;
            bgra[i + 1] = g;
            bgra[i + 2] = r;
            bgra[i + 3] = a;
        }
    };
    let mid = (s / 2) as i32;
    let stroke = (s / 16).max(2) as i32;
    match kind {
        CursorKind::IBeam => {
            let m = (s / 6) as i32;
            let cap = (s / 5) as i32;
            // White outline then black inner I-beam
            for y in (m - 1)..=(s as i32 - m + 1) {
                for dx in -(stroke / 2 + 1)..=(stroke / 2 + 1) {
                    put(mid + dx, y, 255, 255, 255, 255);
                }
            }
            for x in (mid - cap - 1)..=(mid + cap + 1) {
                for dy in -1..=stroke {
                    put(x, m + dy, 255, 255, 255, 255);
                    put(x, s as i32 - m - dy, 255, 255, 255, 255);
                }
            }
            for y in m..=(s as i32 - m) {
                for dx in -(stroke / 2)..=(stroke / 2) {
                    put(mid + dx, y, 20, 20, 20, 255);
                }
            }
            for x in (mid - cap)..=(mid + cap) {
                for dy in 0..stroke {
                    put(x, m + dy, 20, 20, 20, 255);
                    put(x, s as i32 - m - dy, 20, 20, 20, 255);
                }
            }
        }
        _ => {
            // Simple crisp crosshair fallback for resize/hand
            let m = (s / 5) as i32;
            for i in m..=(s as i32 - m) {
                for d in -1..=1 {
                    put(i, mid + d, 255, 255, 255, 255);
                    put(mid + d, i, 255, 255, 255, 255);
                }
            }
            for i in m..=(s as i32 - m) {
                put(i, mid, 20, 20, 20, 255);
                put(mid, i, 20, 20, 20, 255);
            }
        }
    }
    XcurImage {
        width: s,
        height: s,
        xhot: (s / 2) as u16,
        yhot: (s / 2) as u16,
        bgra,
    }
}

fn find_argb32_pictformat(conn: &RustConnection) -> Option<u32> {
    let rep = conn.render_query_pict_formats().ok()?.reply().ok()?;
    for f in &rep.formats {
        if f.type_ == PictType::DIRECT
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

fn upload_render_cursor(
    conn: &RustConnection,
    root: Window,
    argb_fmt: u32,
    img: &XcurImage,
) -> Option<u32> {
    let pm = conn.generate_id().ok()?;
    let gc = conn.generate_id().ok()?;
    let pic = conn.generate_id().ok()?;
    let cid = conn.generate_id().ok()?;
    conn.create_pixmap(32, pm, root, img.width as u16, img.height as u16)
        .ok()?;
    conn.create_gc(gc, pm, &CreateGCAux::new().graphics_exposures(0))
        .ok()?;
    let _ = conn.put_image(
        ImageFormat::Z_PIXMAP,
        pm,
        gc,
        img.width as u16,
        img.height as u16,
        0,
        0,
        0,
        32,
        &img.bgra,
    );
    let _ = conn.free_gc(gc);
    let _ = render::create_picture(conn, pic, pm, argb_fmt, &CreatePictureAux::new());
    let _ = render::create_cursor(conn, cid, pic, img.xhot, img.yhot);
    let _ = render::free_picture(conn, pic);
    let _ = conn.free_pixmap(pm);
    Some(cid)
}

// ---------------------------------------------------------------------------
// X11 CLIPBOARD (plain UTF-8 + optional text/html)
// ---------------------------------------------------------------------------

#[derive(Default, Clone)]
pub struct ClipboardData {
    pub text: String,
    pub html: Option<String>,
}

pub fn claim_clipboard(conn: &RustConnection, win: Window, atoms: &X11Atoms) {
    let _ = conn.set_selection_owner(win, atoms.clipboard, x11rb::CURRENT_TIME);
    let _ = conn.flush();
}

pub fn handle_selection_request(
    conn: &RustConnection,
    atoms: &X11Atoms,
    req: &SelectionRequestEvent,
    clip: &ClipboardData,
) {
    let prop = if req.property == x11rb::NONE {
        req.target
    } else {
        req.property
    };

    let mut reply_prop = x11rb::NONE;
    if req.selection == atoms.clipboard {
        if req.target == atoms.targets {
            let mut targets = vec![
                atoms.targets,
                atoms.utf8_string,
                atoms.text_plain_utf8,
                atoms.text_plain,
                atoms.text_atom,
                Atom::from(AtomEnum::STRING),
            ];
            if clip.html.is_some() {
                targets.push(atoms.text_html);
            }
            if conn
                .change_property32(PropMode::REPLACE, req.requestor, prop, AtomEnum::ATOM, &targets)
                .is_ok()
            {
                reply_prop = prop;
            }
        } else if req.target == atoms.text_html {
            if let Some(ref html) = clip.html {
                if conn
                    .change_property8(
                        PropMode::REPLACE,
                        req.requestor,
                        prop,
                        req.target,
                        html.as_bytes(),
                    )
                    .is_ok()
                {
                    reply_prop = prop;
                }
            }
        } else if (req.target == atoms.utf8_string
            || req.target == atoms.text_plain_utf8
            || req.target == atoms.text_plain
            || req.target == atoms.text_atom
            || req.target == Atom::from(AtomEnum::STRING))
            && conn
                .change_property8(
                    PropMode::REPLACE,
                    req.requestor,
                    prop,
                    req.target,
                    clip.text.as_bytes(),
                )
                .is_ok()
        {
            reply_prop = prop;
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
    own: &ClipboardData,
    want_html: bool,
) -> Option<(String, Option<String>)> {
    let max_bytes = crate::store::MAX_PASTE_BYTES;
    if let Ok(cookie) = conn.get_selection_owner(atoms.clipboard) {
        if let Ok(rep) = cookie.reply() {
            if rep.owner == win {
                if own.text.is_empty() && own.html.is_none() {
                    return None;
                }
                return Some((
                    crate::store::truncate_utf8_bytes(&own.text, max_bytes),
                    if want_html {
                        own.html
                            .as_deref()
                            .map(|h| crate::store::truncate_utf8_bytes(h, max_bytes))
                    } else {
                        None
                    },
                ));
            }
            if rep.owner == x11rb::NONE {
                return None;
            }
        }
    }

    let max_longs = (max_bytes / 4) as u32;
    let fetch = |target: Atom| -> Option<String> {
        let _ = conn.delete_property(win, atoms.xfer_prop);
        conn.convert_selection(win, atoms.clipboard, target, atoms.xfer_prop, x11rb::CURRENT_TIME)
            .ok()?;
        let _ = conn.flush();
        let deadline = Instant::now() + Duration::from_millis(200);
        while Instant::now() < deadline {
            while let Ok(Some(ev)) = conn.poll_for_event() {
                if let Event::SelectionNotify(sn) = ev {
                    if sn.selection == atoms.clipboard && sn.target == target {
                        if sn.property == x11rb::NONE {
                            return None;
                        }
                        if let Ok(c) = conn.get_property(
                            true,
                            win,
                            sn.property,
                            AtomEnum::ANY,
                            0,
                            max_longs,
                        ) {
                            if let Ok(rep) = c.reply() {
                                if !rep.value.is_empty() {
                                    let slice = &rep.value[..rep.value.len().min(max_bytes)];
                                    return Some(String::from_utf8_lossy(slice).into_owned());
                                }
                            }
                        }
                        return None;
                    }
                } else if let Event::SelectionRequest(req) = ev {
                    handle_selection_request(conn, atoms, &req, own);
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        None
    };

    let html = if want_html { fetch(atoms.text_html) } else { None };
    let text = fetch(atoms.utf8_string)
        .or_else(|| fetch(atoms.text_plain_utf8))
        .or_else(|| fetch(Atom::from(AtomEnum::STRING)));
    match (text, html) {
        (Some(t), h) => Some((t, h)),
        (None, Some(h)) => Some((String::new(), Some(h))),
        (None, None) => None,
    }
}

pub fn clipboard_has_owner(conn: &RustConnection, win: Window, atoms: &X11Atoms, own: &ClipboardData) -> bool {
    if !own.text.is_empty() {
        return true;
    }
    conn.get_selection_owner(atoms.clipboard)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some_and(|r| r.owner != x11rb::NONE && (r.owner != win || !own.text.is_empty()))
}

// ---------------------------------------------------------------------------
// US + Ukrainian KeyPress decoding (shared `nfua_common_rs::xkb` tables + rules)
// ---------------------------------------------------------------------------

pub use nfua_common_rs::xkb::keysym_to_char;
use nfua_common_rs::xkb::{self, CoreKeymap};

/// Cached layout-aware keymap for text input: the full core keymap (every XKB group) plus the
/// AltGr modifier mask. Read once at start-up and again only on a keymap change, so a key press
/// costs no server round trip.
#[derive(Debug, Clone, Default)]
pub struct TextKeys {
    map: CoreKeymap,
    level3: u16,
}

impl TextKeys {
    pub fn from_connection(conn: &RustConnection) -> Self {
        let map = CoreKeymap::from_connection(conn);
        let level3 = xkb::level3_mask(conn, &map);
        Self { map, level3 }
    }

    #[cfg(test)]
    pub fn from_parts(map: CoreKeymap, level3: u16) -> Self {
        Self { map, level3 }
    }

    /// Printable character for a core `KeyPress` (active XKB group, Shift, Caps Lock, AltGr).
    pub fn char_for(&self, keycode: u8, state: KeyButMask) -> Option<char> {
        keysym_to_char(self.map.lookup_with_level3(keycode, u16::from(state), self.level3))
            .filter(|c| !c.is_control())
    }
}
