//! Native X11 utilities for `nfua-calc-rs`:
//! - Zero-flicker window setup (`BackPixmap::NONE`, `NorthWestGravity`, `graphics_exposures(0)`)
//! - Exact geometry save/restore (`WM_NORMAL_HINTS` with `USPosition|PPosition|PMinSize|PWinGravity`,
//!   `translate_coordinates` minus `_NET_FRAME_EXTENTS`)
//! - `_NET_WM_STATE` (above / maximized) and `_NET_ACTIVE_WINDOW`
//! - X11 `CLIPBOARD` owner/reader (`Ctrl+C` / `Ctrl+V`)
//! - Layout-independent US/Ukrainian + Numpad key decoding matching `app.py::Key`

use std::time::{Duration, Instant};

use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::shm_surface::PhysicalKeys;
use nfua_common_rs::window_geom::{WM_FRAME_MARGIN_H, WM_FRAME_MARGIN_W};
use nfua_common_rs::x11::Rect;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageData, ClientMessageEvent, ConnectionExt, EventMask, KeyButMask,
    PropMode, SelectionNotifyEvent, SelectionRequestEvent, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

pub const XK_BACKSPACE: u32 = 0xff08;
pub const XK_RETURN: u32 = 0xff0d;
pub const XK_ESCAPE: u32 = 0xff1b;
pub const XK_DELETE: u32 = 0xffff;
pub const XK_UP: u32 = 0xff52;
pub const XK_DOWN: u32 = 0xff54;
pub const XK_F1: u32 = 0xffbe;
pub const XK_F2: u32 = 0xffbf;
pub const XK_F3: u32 = 0xffc0;
pub const XK_F4: u32 = 0xffc1;
pub const XK_F5: u32 = 0xffc2;
pub const XK_F6: u32 = 0xffc3;
pub const XK_F7: u32 = 0xffc4;
pub const XK_F8: u32 = 0xffc5;
pub const XK_F9: u32 = 0xffc6;
pub const XK_F12: u32 = 0xffc9;
pub const XK_KP_ENTER: u32 = 0xff8d;
pub const XK_KP_MULTIPLY: u32 = 0xffaa;
pub const XK_KP_ADD: u32 = 0xffab;
pub const XK_KP_SUBTRACT: u32 = 0xffad;
pub const XK_KP_DECIMAL: u32 = 0xffae;
pub const XK_KP_DIVIDE: u32 = 0xffaf;
pub const XK_KP_0: u32 = 0xffb0;
pub const XK_KP_9: u32 = 0xffb9;

pub struct X11Atoms {
    pub wm_protocols: Atom,
    pub wm_delete_window: Atom,
    pub net_wm_name: Atom,
    pub net_wm_icon: Atom,
    pub net_wm_state: Atom,
    pub net_wm_state_above: Atom,
    pub net_wm_state_max_h: Atom,
    pub net_wm_state_max_v: Atom,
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
            net_wm_name: get(b"_NET_WM_NAME")?,
            net_wm_icon: get(b"_NET_WM_ICON")?,
            net_wm_state: get(b"_NET_WM_STATE")?,
            net_wm_state_above: get(b"_NET_WM_STATE_ABOVE")?,
            net_wm_state_max_h: get(b"_NET_WM_STATE_MAXIMIZED_HORZ")?,
            net_wm_state_max_v: get(b"_NET_WM_STATE_MAXIMIZED_VERT")?,
            net_frame_extents: get(b"_NET_FRAME_EXTENTS")?,
            net_active_window: get(b"_NET_ACTIVE_WINDOW")?,
            clipboard: get(b"CLIPBOARD")?,
            targets: get(b"TARGETS")?,
            utf8_string: get(b"UTF8_STRING")?,
            text_plain_utf8: get(b"text/plain;charset=utf-8")?,
            xfer_prop: get(b"NFUA_CALC_CLIP")?,
        })
    }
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

/// Set `WM_NORMAL_HINTS` (ICCCM `WM_SIZE_HINTS`, 18 u32s) with
/// `USPosition | PPosition | PMinSize | PWinGravity (NorthWestGravity = 1)`.
pub fn set_wm_normal_hints(
    conn: &RustConnection,
    win: Window,
    pos: Option<(i32, i32)>,
    min_w: i32,
    min_h: i32,
) {
    // ICCCM flags: USPosition = 1<<0, PPosition = 1<<2, PMinSize = 1<<4, PWinGravity = 1<<9
    let mut flags: u32 = (1 << 4) | (1 << 9);
    let (x, y) = if let Some((px, py)) = pos {
        flags |= (1 << 0) | (1 << 2);
        (px, py)
    } else {
        (0, 0)
    };
    let mut hints = [0u32; 18];
    hints[0] = flags;
    hints[1] = x as u32;
    hints[2] = y as u32;
    hints[5] = min_w.max(1) as u32;
    hints[6] = min_h.max(1) as u32;
    hints[17] = 1; // NorthWestGravity
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NORMAL_HINTS,
        AtomEnum::WM_SIZE_HINTS,
        &hints,
    );
}

/// Fit `[x, y, w, h]` (frame position, client size) into the work area, leaving room for the
/// title bar and borders, so the bottom key row never ends up under the taskbar.
pub fn fit_to_workarea(rect: [i32; 4], wa: Rect, min_w: i32, min_h: i32, scale: f32) -> [i32; 4] {
    let frame = |v: i32| ((v as f32) * scale.max(1.0)).round() as i32;
    let max_w = (wa.width - frame(WM_FRAME_MARGIN_W)).max(1);
    let frame_h = frame(WM_FRAME_MARGIN_H);
    let max_h = (wa.height - frame_h).max(1);
    let [x, y, w, h] = rect;
    let w = w.max(min_w).min(max_w);
    let h = h.max(min_h).min(max_h);
    let x = x.clamp(wa.x, wa.x + (wa.width - w).max(0));
    let y = y.clamp(wa.y, wa.y + (wa.height - h - frame_h).max(0));
    [x, y, w, h]
}

/// Outer frame origin `(x, y)` = `translate_coordinates(win, root, 0, 0)` minus `_NET_FRAME_EXTENTS` `(left, top)`.
pub fn outer_frame_origin(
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
    let (fl, ft) = conn
        .get_property(false, win, atoms.net_frame_extents, AtomEnum::CARDINAL, 0, 4)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| {
            let mut vals = r.value32()?;
            let left = vals.next()? as i32;
            let _right = vals.next()? as i32;
            let top = vals.next()? as i32;
            Some((left, top))
        })
        .unwrap_or((0, 0));
    (cx - fl, cy - ft)
}

pub fn set_net_wm_state(
    conn: &RustConnection,
    root: Window,
    win: Window,
    atoms: &X11Atoms,
    add: bool,
    prop1: Atom,
    prop2: Atom,
) {
    let action = if add { 1u32 } else { 0u32 };
    let msg = ClientMessageEvent {
        response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
        format: 32,
        sequence: 0,
        window: win,
        type_: atoms.net_wm_state,
        data: ClientMessageData::from([action, prop1, prop2, 1, 0]),
    };
    let _ = conn.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        msg,
    );
    let _ = conn.flush();
}

pub fn set_initial_net_wm_state(
    conn: &RustConnection,
    win: Window,
    atoms: &X11Atoms,
    maximized: bool,
) {
    if maximized {
        let vals = [atoms.net_wm_state_max_h, atoms.net_wm_state_max_v];
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms.net_wm_state,
            AtomEnum::ATOM,
            &vals,
        );
    }
}

pub fn is_window_maximized(conn: &RustConnection, win: Window, atoms: &X11Atoms) -> bool {
    conn.get_property(false, win, atoms.net_wm_state, AtomEnum::ATOM, 0, 32)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().map(|vals| vals.collect::<Vec<_>>()))
        .is_some_and(|v| {
            v.contains(&atoms.net_wm_state_max_h) && v.contains(&atoms.net_wm_state_max_v)
        })
}

pub fn activate_window(conn: &RustConnection, root: Window, win: Window, atoms: &X11Atoms) {
    let msg = ClientMessageEvent {
        response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
        format: 32,
        sequence: 0,
        window: win,
        type_: atoms.net_active_window,
        data: ClientMessageData::from([1u32, 0, 0, 0, 0]),
    };
    let _ = conn.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        msg,
    );
    let _ = conn.flush();
}

pub fn set_window_icon(conn: &RustConnection, win: Window, atoms: &X11Atoms) {
    let mut loader = IconLoader::new();
    let Some(ic) = loader.load_any(
        &[
            "nfua-calc",
            "/usr/share/icons/hicolor/48x48/apps/nfua-calc.png",
            "/usr/share/icons/hicolor/64x64/apps/nfua-calc.png",
        ],
        48,
    ) else {
        return;
    };
    let mut data = Vec::with_capacity(2 + (ic.w as usize) * (ic.h as usize));
    data.push(ic.w);
    data.push(ic.h);
    for px in ic.rgba.chunks_exact(4) {
        let a = px[3] as u32;
        let r = px[0] as u32;
        let g = px[1] as u32;
        let b = px[2] as u32;
        data.push((a << 24) | (r << 16) | (g << 8) | b);
    }
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        atoms.net_wm_icon,
        AtomEnum::CARDINAL,
        &data,
    );
}

// ===========================================================================
// X11 CLIPBOARD
// ===========================================================================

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
                .change_property32(
                    PropMode::REPLACE,
                    req.requestor,
                    prop,
                    AtomEnum::ATOM,
                    &targets,
                )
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
            .convert_selection(
                win,
                atoms.clipboard,
                target,
                atoms.xfer_prop,
                x11rb::CURRENT_TIME,
            )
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

pub fn clipboard_has_owner(
    conn: &RustConnection,
    win: Window,
    atoms: &X11Atoms,
    own_clip: &str,
) -> bool {
    if !own_clip.is_empty() {
        return true;
    }
    conn.get_selection_owner(atoms.clipboard)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some_and(|r| r.owner != x11rb::NONE && (r.owner != win || !own_clip.is_empty()))
}

// ===========================================================================
// Layout-independent key event decoding (matches `app.py::Key`)
// ===========================================================================

#[derive(Debug, Clone)]
pub struct CalcKey {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub keysym: u32,
    pub letter: Option<char>,
    pub digit_key: Option<char>,
    pub chars: Vec<char>,
}

fn scan_letter(kc: u8) -> Option<char> {
    match kc {
        24 => Some('q'), 25 => Some('w'), 26 => Some('e'), 27 => Some('r'), 28 => Some('t'),
        29 => Some('y'), 30 => Some('u'), 31 => Some('i'), 32 => Some('o'), 33 => Some('p'),
        38 => Some('a'), 39 => Some('s'), 40 => Some('d'), 41 => Some('f'), 42 => Some('g'),
        43 => Some('h'), 44 => Some('j'), 45 => Some('k'), 46 => Some('l'),
        52 => Some('z'), 53 => Some('x'), 54 => Some('c'), 55 => Some('v'), 56 => Some('b'),
        57 => Some('n'), 58 => Some('m'),
        _ => None,
    }
}

fn scan_sym(kc: u8, shift: bool) -> Option<char> {
    let pair = match kc {
        10 => ('1', '!'), 11 => ('2', '@'), 12 => ('3', '#'), 13 => ('4', '$'), 14 => ('5', '%'),
        15 => ('6', '^'), 16 => ('7', '&'), 17 => ('8', '*'), 18 => ('9', '('), 19 => ('0', ')'),
        20 => ('-', '_'), 21 => ('=', '+'), 49 => ('`', '~'), 51 => ('\\', '|'),
        59 => (',', '<'), 60 => ('.', '>'), 61 => ('/', '?'),
        _ => return None,
    };
    Some(if shift { pair.1 } else { pair.0 })
}

pub fn decode_key(
    conn: &RustConnection,
    pkeys: &PhysicalKeys,
    keycode: u8,
    state: KeyButMask,
) -> CalcKey {
    let ctrl = state.contains(KeyButMask::CONTROL);
    let alt = state.contains(KeyButMask::MOD1);
    let shift = state.contains(KeyButMask::SHIFT);

    // Get group 0 keysym (and shifted variant)
    let mut keysym = pkeys.group0_keysym(keycode);
    let mut typed_char: Option<char> = None;

    if let Ok(cookie) = conn.get_keyboard_mapping(keycode, 1) {
        if let Ok(rep) = cookie.reply() {
            let syms = &rep.keysyms;
            if !syms.is_empty() {
                let group = ((u16::from(state) >> 13) & 0x3) as usize;
                let base_col = if group * 2 < syms.len() && syms[group * 2] != 0 {
                    group * 2
                } else {
                    0
                };
                let unshifted = syms.get(base_col).copied().unwrap_or(0);
                let shifted = syms.get(base_col + 1).copied().unwrap_or(0);
                let active_sym = if shift && shifted != 0 {
                    shifted
                } else {
                    unshifted
                };
                if active_sym != 0 {
                    keysym = active_sym;
                }
                if (0x20..0x7f).contains(&active_sym) {
                    typed_char = char::from_u32(active_sym);
                }
            }
        }
    }

    // Handle Numpad keysyms cleanly (with or without NumLock!)
    let kp_char = match keysym {
        XK_KP_0..=XK_KP_9 => char::from_u32(('0' as u32) + (keysym - XK_KP_0)),
        XK_KP_ADD => Some('+'),
        XK_KP_SUBTRACT => Some('-'),
        XK_KP_MULTIPLY => Some('*'),
        XK_KP_DIVIDE => Some('/'),
        XK_KP_DECIMAL => Some('.'),
        _ => None,
    };
    if let Some(c) = kp_char {
        typed_char = Some(c);
    }

    let letter = if (0x61..=0x7a).contains(&keysym) {
        char::from_u32(keysym)
    } else if (0x41..=0x5a).contains(&keysym) {
        char::from_u32(keysym + 32)
    } else {
        scan_letter(keycode)
    };

    let digit_key = if (0x30..=0x39).contains(&keysym) {
        char::from_u32(keysym)
    } else if (XK_KP_0..=XK_KP_9).contains(&keysym) {
        char::from_u32(('0' as u32) + (keysym - XK_KP_0))
    } else if (10..=19).contains(&keycode) {
        b"1234567890".get((keycode - 10) as usize).map(|&b| b as char)
    } else {
        None
    };

    let scan_char = scan_sym(keycode, shift).or(letter);
    let mut chars = Vec::new();
    if let Some(c) = typed_char {
        chars.push(c);
    }
    if let Some(c) = scan_char {
        if !chars.contains(&c) {
            chars.push(c);
        }
    }

    CalcKey {
        ctrl,
        alt,
        shift,
        keysym,
        letter,
        digit_key,
        chars,
    }
}
