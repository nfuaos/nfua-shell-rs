//! Zero-flicker X11 helpers for `nfua-sound-rs`:
//! - Exact window geometry save/restore (`~/.config/nfua/sound/windows.json`, keys `"main"` & `"properties"`)
//!   using `WM_NORMAL_HINTS` (`USPosition | PPosition | PMinSize | NorthWestGravity`) and `_NET_FRAME_EXTENTS`.
//! - Pure-Rust HiDPI themed Xcursor loader (`render::create_cursor`, zero legacy 16x16 `create_glyph_cursor`).
//! - `_NET_WM_ICON`, `WM_CLASS`, `_NET_WM_NAME`, `WM_DELETE_WINDOW`, and EWMH raise helpers.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use nfua_common_rs::config;
use nfua_common_rs::x11::{primary_monitor, workarea, Rect};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::render::{
    self, ConnectionExt as RenderExt, CreatePictureAux, PictType, Picture,
};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, BackPixmap, ChangeWindowAttributesAux, ClientMessageEvent, ConfigureWindowAux,
    ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, Gravity, ImageFormat, PropMode,
    StackMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::icons::{pixmap_to_net_wm_icon, render_device_icon, BadgeKind};
use crate::pa;

pub struct X11Atoms {
    pub wm_protocols: Atom,
    pub wm_delete_window: Atom,
    pub net_wm_name: Atom,
    pub utf8_string: Atom,
    pub net_wm_icon: Atom,
    pub net_frame_extents: Atom,
    pub net_active_window: Atom,
    pub wm_transient_for: Atom,
    pub wm_state: Atom,
}

impl X11Atoms {
    pub fn intern(conn: &RustConnection) -> Result<Self, String> {
        let get = |name: &[u8]| -> Result<Atom, String> {
            conn.intern_atom(false, name)
                .map_err(|e| format!("intern_atom: {e}"))?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| format!("intern_atom reply: {e}"))
        };
        Ok(Self {
            wm_protocols: get(b"WM_PROTOCOLS")?,
            wm_delete_window: get(b"WM_DELETE_WINDOW")?,
            net_wm_name: get(b"_NET_WM_NAME")?,
            utf8_string: get(b"UTF8_STRING")?,
            net_wm_icon: get(b"_NET_WM_ICON")?,
            net_frame_extents: get(b"_NET_FRAME_EXTENTS")?,
            net_active_window: get(b"_NET_ACTIVE_WINDOW")?,
            wm_transient_for: get(b"WM_TRANSIENT_FOR")?,
            wm_state: get(b"WM_STATE")?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WinGeom {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

pub fn windows_json_path() -> PathBuf {
    pa::config_dir().join("windows.json")
}

pub fn load_saved_geom(
    conn: &RustConnection,
    screen_num: usize,
    key: &str,
    default_w: u32,
    default_h: u32,
    min_w: u32,
    min_h: u32,
) -> WinGeom {
    let screen = &conn.setup().roots[screen_num];
    let fallback = Rect {
        x: 0,
        y: 0,
        width: screen.width_in_pixels as i32,
        height: screen.height_in_pixels as i32,
    };
    let wa = workarea(conn, screen.root, fallback);
    let (mon, _) = primary_monitor(conn, screen.root, wa);

    let data = config::read(&windows_json_path());
    if let Some(entry) = data.get(key).and_then(Value::as_object) {
        let sx = entry.get("x").and_then(Value::as_i64);
        let sy = entry.get("y").and_then(Value::as_i64);
        let sw = entry.get("w").and_then(Value::as_u64);
        let sh = entry.get("h").and_then(Value::as_u64);
        if let (Some(x), Some(y), Some(w), Some(h)) = (sx, sy, sw, sh) {
            let cw = (w as u32).clamp(min_w, (wa.width.max(min_w as i32)) as u32);
            let ch = (h as u32).clamp(min_h, (wa.height.max(min_h as i32)) as u32);
            let max_x = (wa.x + wa.width - cw as i32).max(wa.x);
            let max_y = (wa.y + wa.height - ch as i32).max(wa.y);
            let cx = (x as i32).clamp(wa.x, max_x);
            let cy = (y as i32).clamp(wa.y, max_y);
            return WinGeom {
                x: cx,
                y: cy,
                w: cw,
                h: ch,
            };
        }
    }

    let cw = default_w.clamp(min_w, (mon.width.max(min_w as i32)) as u32);
    let ch = default_h.clamp(min_h, (mon.height.max(min_h as i32)) as u32);
    let cx = mon.x + ((mon.width - cw as i32) / 2).max(0);
    let cy = mon.y + ((mon.height - ch as i32) / 2).max(0);
    WinGeom {
        x: cx,
        y: cy,
        w: cw,
        h: ch,
    }
}

pub fn query_frame_extents(conn: &RustConnection, win: Window, atoms: &X11Atoms) -> (i32, i32, i32, i32) {
    if let Ok(c) = conn.get_property(false, win, atoms.net_frame_extents, AtomEnum::CARDINAL, 0, 4) {
        if let Ok(rep) = c.reply() {
            if let Some(mut vals) = rep.value32() {
                let l = vals.next().unwrap_or(0) as i32;
                let r = vals.next().unwrap_or(0) as i32;
                let t = vals.next().unwrap_or(0) as i32;
                let b = vals.next().unwrap_or(0) as i32;
                return (l, r, t, b);
            }
        }
    }
    (0, 0, 0, 0)
}

pub fn query_outer_geom(
    conn: &RustConnection,
    win: Window,
    root: Window,
    atoms: &X11Atoms,
    fallback_w: u32,
    fallback_h: u32,
) -> Option<WinGeom> {
    let trans = conn.translate_coordinates(win, root, 0, 0).ok()?.reply().ok()?;
    let geom = conn.get_geometry(win).ok()?.reply().ok();
    let (w, h) = geom
        .map(|g| (g.width as u32, g.height as u32))
        .unwrap_or((fallback_w, fallback_h));
    let (fl, _fr, ft, _fb) = query_frame_extents(conn, win, atoms);
    Some(WinGeom {
        x: (trans.dst_x as i32) - fl,
        y: (trans.dst_y as i32) - ft,
        w: w.max(1),
        h: h.max(1),
    })
}

pub fn save_geom(key: &str, g: WinGeom) {
    let mut patch = Map::new();
    patch.insert(
        key.to_string(),
        json!({"x": g.x, "y": g.y, "w": g.w, "h": g.h}),
    );
    let _ = config::merge_write(&windows_json_path(), &patch, &[], true);
}

pub fn set_wm_normal_hints(
    conn: &RustConnection,
    win: Window,
    x: i32,
    y: i32,
    min_w: u32,
    min_h: u32,
) {
    // ICCCM WM_SIZE_HINTS (18 x u32):
    // flags: USPosition (1) | PPosition (4) | PMinSize (16) | PWinGravity (512)
    let flags: u32 = 1 | 4 | 16 | 512;
    let hints: [u32; 18] = [
        flags,
        x as u32,
        y as u32,
        0,
        0,
        min_w,
        min_h,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        1, // NorthWestGravity
    ];
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NORMAL_HINTS,
        AtomEnum::WM_SIZE_HINTS,
        &hints,
    );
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

pub fn set_app_icon(conn: &RustConnection, win: Window, atoms: &X11Atoms) {
    let mut data = pixmap_to_net_wm_icon(&render_device_icon("app", 32, BadgeKind::None));
    data.extend(pixmap_to_net_wm_icon(&render_device_icon("app", 64, BadgeKind::None)));
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.net_wm_icon,
        AtomEnum::CARDINAL,
        &data,
    );
}

/// Create a zero-flicker top-level X11 window (`BackPixmap::NONE`, `NorthWestGravity`,
/// `graphics_exposures(0)`) with exact saved geometry hints set BEFORE `map_window`.
#[allow(clippy::too_many_arguments)]
pub fn create_managed_window(
    conn: &RustConnection,
    screen_num: usize,
    atoms: &X11Atoms,
    geom: WinGeom,
    min_w: u32,
    min_h: u32,
    title: &str,
    transient_for: Option<Window>,
) -> Result<(Window, u32), String> {
    let screen = &conn.setup().roots[screen_num];
    let win = conn.generate_id().map_err(|e| format!("generate_id: {e}"))?;
    let gc = conn.generate_id().map_err(|e| format!("generate_id gc: {e}"))?;

    let aux = CreateWindowAux::new()
        .background_pixmap(BackPixmap::NONE)
        .bit_gravity(Gravity::NORTH_WEST)
        .event_mask(
            EventMask::EXPOSURE
                | EventMask::STRUCTURE_NOTIFY
                | EventMask::KEY_PRESS
                | EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE
                | EventMask::POINTER_MOTION
                | EventMask::LEAVE_WINDOW
                | EventMask::FOCUS_CHANGE
                | EventMask::PROPERTY_CHANGE,
        );

    conn.create_window(
        screen.root_depth,
        win,
        screen.root,
        geom.x as i16,
        geom.y as i16,
        geom.w as u16,
        geom.h as u16,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &aux,
    )
    .map_err(|e| format!("create_window: {e}"))?;

    conn.create_gc(gc, win, &CreateGCAux::new().graphics_exposures(0))
        .map_err(|e| format!("create_gc: {e}"))?;

    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.wm_protocols,
        AtomEnum::ATOM,
        &[atoms.wm_delete_window],
    );
    set_window_title(conn, win, atoms, title);
    set_wm_class(conn, win, "nfua-sound", "nfua-sound");
    set_app_icon(conn, win, atoms);
    set_wm_normal_hints(conn, win, geom.x, geom.y, min_w, min_h);
    if let Some(parent) = transient_for {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms.wm_transient_for,
            AtomEnum::WINDOW,
            &[parent],
        );
    }
    let _ = conn.configure_window(
        win,
        &ConfigureWindowAux::new()
            .x(geom.x)
            .y(geom.y)
            .width(geom.w)
            .height(geom.h),
    );
    Ok((win, gc))
}

pub fn raise_window(conn: &RustConnection, root: Window, win: Window, atoms: &X11Atoms) {
    let _ = conn.configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
    let ev = ClientMessageEvent::new(
        32,
        win,
        atoms.net_active_window,
        [1, x11rb::CURRENT_TIME, 0, 0, 0],
    );
    let _ = conn.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT,
        ev,
    );
    let _ = conn.flush();
}

pub fn window_root_origin(conn: &RustConnection, win: Window, root: Window) -> (i32, i32) {
    conn.translate_coordinates(win, root, 0, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| (r.dst_x as i32, r.dst_y as i32))
        .unwrap_or((0, 0))
}

pub fn is_window_iconic(conn: &RustConnection, win: Window, atoms: &X11Atoms) -> bool {
    if let Ok(c) = conn.get_property(false, win, atoms.wm_state, atoms.wm_state, 0, 2) {
        if let Ok(rep) = c.reply() {
            if let Some(mut vals) = rep.value32() {
                // IconicState = 3
                return vals.next() == Some(3);
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Pure-Rust HiDPI Themed Xcursor Loader (ZERO create_glyph_cursor!)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorKind {
    Default,
    IBeam,
}

pub struct ThemedCursors {
    ibeam: u32,
    last: Option<CursorKind>,
}

impl ThemedCursors {
    pub fn load(conn: &RustConnection, screen_num: usize, scale: f32) -> Self {
        let target_px = (24.0 * scale).round().clamp(24.0, 64.0) as u32;
        let ibeam = load_xcursor_render(conn, screen_num, &["xterm", "text", "ibeam"], target_px)
            .unwrap_or(x11rb::NONE);
        Self { ibeam, last: None }
    }

    pub fn apply(&mut self, conn: &RustConnection, win: Window, kind: CursorKind) {
        if self.last == Some(kind) {
            return;
        }
        self.last = Some(kind);
        let cid = match kind {
            CursorKind::Default => x11rb::NONE, // inherit desktop's HiDPI themed root cursor
            CursorKind::IBeam => self.ibeam,
        };
        let _ = conn.change_window_attributes(win, &ChangeWindowAttributesAux::new().cursor(cid));
    }

    pub fn release(&self, conn: &RustConnection) {
        if self.ibeam != x11rb::NONE {
            let _ = conn.free_cursor(self.ibeam);
        }
    }
}

fn find_xcursor_file(names: &[&str]) -> Option<PathBuf> {
    let mut themes = Vec::new();
    if let Ok(t) = env::var("XCURSOR_THEME") {
        if !t.trim().is_empty() {
            themes.push(t.trim().to_string());
        }
    }
    for t in ["default", "Adwaita", "DMZ-White", "breeze_cursors", "Yaru", "Bibata-Modern-Classic"] {
        if !themes.iter().any(|x| x == t) {
            themes.push(t.to_string());
        }
    }
    let mut roots = Vec::new();
    if let Ok(h) = env::var("HOME") {
        roots.push(PathBuf::from(&h).join(".icons"));
        roots.push(PathBuf::from(&h).join(".local/share/icons"));
    }
    roots.push(PathBuf::from("/usr/share/icons"));

    for root in &roots {
        for th in &themes {
            let cdir = root.join(th).join("cursors");
            if !cdir.is_dir() {
                continue;
            }
            for &name in names {
                let p = cdir.join(name);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

struct XcursorImage {
    width: u32,
    height: u32,
    xhot: u32,
    yhot: u32,
    pixels: Vec<u8>, // BGRA premultiplied (little-endian ARGB32 u32 bytes)
}

fn parse_xcursor_best(path: &Path, target_px: u32) -> Option<XcursorImage> {
    let data = fs::read(path).ok()?;
    if data.len() < 16 || &data[0..4] != b"Xcur" {
        return None;
    }
    let rd_u32 = |off: usize| -> Option<u32> {
        let sl = data.get(off..off + 4)?;
        Some(u32::from_le_bytes([sl[0], sl[1], sl[2], sl[3]]))
    };
    let header_len = rd_u32(4)? as usize;
    let ntoc = rd_u32(12)? as usize;
    let mut best_pos: Option<usize> = None;
    let mut best_diff = u32::MAX;
    for i in 0..ntoc {
        let base = header_len + i * 12;
        let typ = rd_u32(base)?;
        let subtype = rd_u32(base + 4)?; // nominal size
        let pos = rd_u32(base + 8)? as usize;
        if typ == 0xfffd_0002 {
            let diff = subtype.abs_diff(target_px);
            if diff < best_diff {
                best_diff = diff;
                best_pos = Some(pos);
            }
        }
    }
    let pos = best_pos?;
    let w = rd_u32(pos + 16)?;
    let h = rd_u32(pos + 20)?;
    let xhot = rd_u32(pos + 24)?;
    let yhot = rd_u32(pos + 28)?;
    if w == 0 || h == 0 || w > 256 || h > 256 {
        return None;
    }
    let pix_start = pos + 36;
    let pix_len = (w as usize) * (h as usize) * 4;
    let pixels = data.get(pix_start..pix_start + pix_len)?.to_vec();
    Some(XcursorImage {
        width: w,
        height: h,
        xhot: xhot.min(w - 1),
        yhot: yhot.min(h - 1),
        pixels,
    })
}

fn load_xcursor_render(
    conn: &RustConnection,
    screen_num: usize,
    names: &[&str],
    target_px: u32,
) -> Option<u32> {
    let path = find_xcursor_file(names)?;
    let img = parse_xcursor_best(&path, target_px)?;
    let formats = render::query_pict_formats(conn).ok()?.reply().ok()?;
    let argb32_fmt = formats
        .formats
        .iter()
        .find(|f| {
            f.type_ == PictType::DIRECT
                && f.depth == 32
                && f.direct.alpha_shift == 24
                && f.direct.red_shift == 16
                && f.direct.green_shift == 8
                && f.direct.blue_shift == 0
        })?
        .id;

    let screen = &conn.setup().roots[screen_num];
    let pixmap = conn.generate_id().ok()?;
    let gc = conn.generate_id().ok()?;
    let pic: Picture = conn.generate_id().ok()?;
    let cid = conn.generate_id().ok()?;

    conn.create_pixmap(32, pixmap, screen.root, img.width as u16, img.height as u16)
        .ok()?;
    conn.create_gc(gc, pixmap, &CreateGCAux::new().graphics_exposures(0))
        .ok()?;
    conn.put_image(
        ImageFormat::Z_PIXMAP,
        pixmap,
        gc,
        img.width as u16,
        img.height as u16,
        0,
        0,
        0,
        32,
        &img.pixels,
    )
    .ok()?;
    conn.render_create_picture(pic, pixmap, argb32_fmt, &CreatePictureAux::new())
        .ok()?;
    conn.render_create_cursor(cid, pic, img.xhot as u16, img.yhot as u16)
        .ok()?;
    let _ = conn.render_free_picture(pic);
    let _ = conn.free_gc(gc);
    let _ = conn.free_pixmap(pixmap);
    Some(cid)
}
