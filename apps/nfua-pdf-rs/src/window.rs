//! The X11 window: creation, event loop, drag and drop, fullscreen and saved geometry.

use std::io::Read;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::shm_surface::{detect_scale_strict, PhysicalKeys, ShmSurface};
use nfua_common_rs::text::TextEngine;
use nfua_common_rs::theme;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::window_icon::encode_net_wm_icon;
use nfua_common_rs::xdnd::XdndTarget;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageEvent, ConnectionExt, EventMask, KeyButMask, KeyPressEvent,
    PropMode, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::viewer::{document_icon, Effect, Key, Viewer};
use crate::worker::Notifier;

const APP: &str = "nfua-pdf";

struct StateAtoms {
    state: Atom,
    fullscreen: Atom,
    max_h: Atom,
    max_v: Atom,
}

fn intern(conn: &RustConnection, name: &str) -> Result<Atom, String> {
    conn.intern_atom(false, name.as_bytes())
        .map_err(|e| format!("intern {name}: {e}"))?
        .reply()
        .map(|r| r.atom)
        .map_err(|e| format!("intern {name}: {e}"))
}

pub fn run(file: Option<&Path>, page: u32) -> Result<(), String> {
    let (conn, screen_num) = RustConnection::connect(None).map_err(|e| format!("no X11 display: {e}"))?;
    let scale = detect_scale_strict(Some(&conn), screen_num);
    let text = TextEngine::new(None).ok_or("no usable font found")?;
    let (notifier, events, mut wake) = Notifier::new().map_err(|e| format!("wake socket: {e}"))?;

    // Restore the last window place, else open centred.
    let px = |v: f32| (v * scale).round() as i32;
    let (min_w, min_h) = (px(480.0) as u32, px(320.0) as u32);
    let store = WindowGeomStore::for_app(APP).ok();
    let saved = store.as_ref().and_then(|s| s.load("main", scale));
    let screen = &conn.setup().roots[screen_num];
    let (def_w, def_h) = (px(1000.0), px(760.0));
    let wanted = saved.unwrap_or_else(|| {
        let x = (i32::from(screen.width_in_pixels) - def_w) / 2;
        let y = (i32::from(screen.height_in_pixels) - def_h) / 2;
        SavedGeom::new(x.max(0), y.max(0), def_w as u32, def_h as u32, false, scale)
    });
    let (x, y, w, h) = window_geom::clamp_client_to_workarea(
        &conn, screen_num, wanted.x, wanted.y, wanted.w, wanted.h, min_w, min_h,
    );

    let mut viewer = Viewer::new(text, notifier, scale, w as i32, h as i32);
    if let Some(path) = file {
        // Started before the window exists, so metadata loads in parallel.
        viewer.open(path, page);
    }

    let mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::PROPERTY_CHANGE
        | EventMask::KEY_PRESS
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW;
    let zw = window_geom::create_zero_flicker_window(
        &conn, screen_num, x, y, w, h, min_w, min_h, None, mask,
    )?;
    let win = zw.window;
    window_geom::set_wm_class(&conn, win, APP, APP);
    let mut title = viewer.window_title();
    window_geom::set_window_title(&conn, win, &title);
    publish_icon(&conn, win);
    let atoms = StateAtoms {
        state: intern(&conn, "_NET_WM_STATE")?,
        fullscreen: intern(&conn, "_NET_WM_STATE_FULLSCREEN")?,
        max_h: intern(&conn, "_NET_WM_STATE_MAXIMIZED_HORZ")?,
        max_v: intern(&conn, "_NET_WM_STATE_MAXIMIZED_VERT")?,
    };
    if wanted.maximized {
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            atoms.state,
            AtomEnum::ATOM,
            &[atoms.max_h, atoms.max_v],
        );
    }
    let mut xdnd = XdndTarget::new(&conn)?;
    xdnd.advertise(&conn, win)?;
    let clipboard = ClipboardManager::new(&conn)?;
    let mut keys = PhysicalKeys::from_connection(&conn);
    let mut theme_watch = FileWatcher::new(&[theme::theme_file(), theme::fonts_file()]).ok();

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, w, h);
    viewer.render(&mut surf);
    conn.map_window(win).map_err(|e| format!("map window: {e}"))?;
    surf.present(&conn, win, zw.gc, zw.depth)?;

    let mut size = (w, h);
    let mut running = true;
    while running {
        let mut dirty = false;
        let mut exposed = false;
        let mut busy = false;
        let mut motion: Option<(i32, i32)> = None;

        loop {
            let ev = match conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(e) => return Err(format!("X11 connection lost: {e}")),
            };
            busy = true;
            // Only the newest pointer position matters, but it must not jump over a click.
            if !matches!(ev, Event::MotionNotify(_)) {
                if let Some((mx, my)) = motion.take() {
                    dirty |= viewer.on_motion(mx, my);
                }
            }
            match ev {
                Event::Expose(_) => exposed = true,
                Event::ConfigureNotify(cn) if cn.window == win => {
                    size = (u32::from(cn.width).max(1), u32::from(cn.height).max(1));
                }
                Event::PropertyNotify(pn) if pn.window == win && pn.atom == atoms.state => {
                    let on = has_state(&conn, win, &atoms);
                    if on != viewer.fullscreen {
                        viewer.set_fullscreen(on);
                        dirty = true;
                    }
                }
                Event::MappingNotify(_) => keys = PhysicalKeys::from_connection(&conn),
                Event::ClientMessage(cm) => {
                    if cm.type_ == zw.wm_protocols {
                        if cm.data.as_data32()[0] == zw.wm_delete_window {
                            running = false;
                        }
                    } else {
                        xdnd.handle_client_message(&conn, win, &cm);
                    }
                }
                Event::SelectionNotify(sn) => {
                    if let Some(paths) = xdnd.handle_selection_notify(&conn, win, &sn) {
                        if let Some(path) = pick_pdf(&paths) {
                            viewer.open(path, 1);
                            dirty = true;
                        }
                    }
                }
                Event::MotionNotify(mn) => {
                    motion = Some((i32::from(mn.event_x), i32::from(mn.event_y)));
                }
                Event::LeaveNotify(_) => dirty |= viewer.on_leave(),
                Event::ButtonPress(bp) => {
                    let pos = (i32::from(bp.event_x), i32::from(bp.event_y));
                    dirty |= match bp.detail {
                        1 => viewer.on_press(pos.0, pos.1),
                        4..=7 => {
                            let ctrl = bp.state.contains(KeyButMask::CONTROL);
                            let shift = bp.state.contains(KeyButMask::SHIFT);
                            viewer.on_wheel(bp.detail, pos, ctrl, shift, bp.time)
                        }
                        _ => false,
                    };
                }
                Event::ButtonRelease(br) if br.detail == 1 => dirty |= viewer.on_release(),
                Event::KeyPress(kp) => {
                    let key = decode_key(&conn, &keys, &kp, viewer.wants_text());
                    dirty |= viewer.on_key(key);
                }
                _ => {}
            }
        }
        if let Some((mx, my)) = motion {
            dirty |= viewer.on_motion(mx, my);
        }

        // Background results. Empty the wake socket first, so no wake-up is ever lost.
        let mut drain = [0u8; 64];
        while wake.read(&mut drain).is_ok_and(|n| n > 0) {}
        while let Ok(ev) = events.try_recv() {
            dirty |= viewer.on_event(ev);
        }
        if let Some(watch) = theme_watch.as_mut() {
            if !watch.drain_changes().is_empty() {
                viewer.reload_theme();
                dirty = true;
            }
        }

        for effect in std::mem::take(&mut viewer.effects) {
            match effect {
                Effect::Quit => running = false,
                Effect::SetFullscreen(on) => {
                    request_fullscreen(&conn, zw.root, win, &atoms, on);
                    viewer.set_fullscreen(on);
                }
                Effect::PasteIntoFind => {
                    let timeout = Duration::from_millis(400);
                    if let Some(s) = clipboard.read_text(&conn, win, false, timeout) {
                        viewer.paste_into_find(&s);
                    }
                    // The clipboard helper discards unrelated events: ask for the size again.
                    if let Ok(Ok(g)) = conn.get_geometry(win).map(|c| c.reply()) {
                        size = (u32::from(g.width).max(1), u32::from(g.height).max(1));
                    }
                }
            }
            dirty = true;
        }

        let (timer_dirty, next_timer) = viewer.tick();
        dirty |= timer_dirty;
        if size != (surf.width(), surf.height()) {
            surf.ensure_size(&conn, size.0, size.1);
            viewer.resize(size.0 as i32, size.1 as i32);
            dirty = true;
        }
        if !running {
            break;
        }
        if dirty {
            viewer.render(&mut surf);
            let new_title = viewer.window_title();
            if new_title != title {
                title = new_title;
                window_geom::set_window_title(&conn, win, &title);
            }
        }
        if dirty || exposed {
            surf.present(&conn, win, zw.gc, zw.depth)?;
        }
        let _ = conn.flush();
        // Round trips may have queued events inside x11rb, where poll(2) cannot see them.
        if busy || dirty {
            continue;
        }

        let mut fds = vec![poll_in(conn.stream().as_raw_fd()), poll_in(wake.as_raw_fd())];
        if let Some(watch) = &theme_watch {
            fds.push(poll_in(watch.as_raw_fd()));
        }
        let timeout = next_timer.map_or(-1, |t| {
            let left = t.saturating_duration_since(Instant::now());
            left.as_millis().min(60_000) as libc::c_int + 1
        });
        // SAFETY: `fds` is a valid array of `fds.len()` pollfd structs for the whole call.
        unsafe {
            libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout);
        }
    }

    if let Some(store) = store {
        save_geometry(&conn, zw.root, win, &store, wanted, viewer.fullscreen, scale);
    }
    surf.release(&conn);
    Ok(())
}

fn poll_in(fd: std::os::unix::io::RawFd) -> libc::pollfd {
    libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }
}

/// First dropped `.pdf`, or simply the first file (it then shows a clear error message).
fn pick_pdf(paths: &[PathBuf]) -> Option<&PathBuf> {
    paths
        .iter()
        .find(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf")))
        .or_else(|| paths.first())
}

fn publish_icon(conn: &RustConnection, win: Window) {
    let icons = [16, 32, 48, 64].map(document_icon);
    let payload = encode_net_wm_icon(&icons.each_ref());
    if let Ok(atom) = intern(conn, "_NET_WM_ICON") {
        let _ = conn.change_property32(PropMode::REPLACE, win, atom, AtomEnum::CARDINAL, &payload);
    }
}

fn has_state(conn: &RustConnection, win: Window, atoms: &StateAtoms) -> bool {
    conn.get_property(false, win, atoms.state, AtomEnum::ATOM, 0, 32)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().map(|mut it| it.any(|a| a == atoms.fullscreen)))
        .unwrap_or(false)
}

fn request_fullscreen(conn: &RustConnection, root: Window, win: Window, atoms: &StateAtoms, on: bool) {
    let msg = ClientMessageEvent::new(32, win, atoms.state, [u32::from(on), atoms.fullscreen, 0, 1, 0]);
    let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
    let _ = conn.send_event(false, root, mask, msg);
    let _ = conn.flush();
}

/// Save the place. A maximized or fullscreen window keeps its previous normal rectangle.
fn save_geometry(
    conn: &RustConnection,
    root: Window,
    win: Window,
    store: &WindowGeomStore,
    last_normal: SavedGeom,
    fullscreen: bool,
    scale: f32,
) {
    let maximized = window_geom::is_maximized(conn, win);
    let geom = if maximized || fullscreen {
        SavedGeom {
            maximized,
            ..last_normal
        }
    } else if let Some((x, y, w, h)) = window_geom::query_outer_geometry(conn, root, win) {
        SavedGeom::new(x, y, w, h, false, scale)
    } else {
        return;
    };
    let _ = store.save("main", geom);
}

// ---------------------------------------------------------------------------
// Keyboard
// ---------------------------------------------------------------------------

fn decode_key(conn: &RustConnection, keys: &PhysicalKeys, kp: &KeyPressEvent, text: bool) -> Key {
    let sym = keys.group0_keysym(kp.detail);
    let ctrl = kp.state.contains(KeyButMask::CONTROL);
    let alt = kp.state.contains(KeyButMask::MOD1);
    let ch = if text && !ctrl && !alt {
        typed_char(conn, kp.detail, kp.state)
    } else {
        None
    };
    Key {
        sym,
        ch,
        ctrl,
        shift: kp.state.contains(KeyButMask::SHIFT),
        alt,
    }
}

/// Character typed in the active keyboard layout (US, Ukrainian and Unicode keysyms).
fn typed_char(conn: &RustConnection, keycode: u8, state: KeyButMask) -> Option<char> {
    let rep = conn.get_keyboard_mapping(keycode, 1).ok()?.reply().ok()?;
    let syms = &rep.keysyms;
    let sym_at = |col: usize| syms.get(col).copied().filter(|&s| s != 0);
    if state.contains(KeyButMask::MOD2) {
        // Num Lock: the number pad's digits sit in the second column.
        if let Some(sym @ 0xffb0..=0xffb9) = sym_at(1) {
            return char::from_u32(sym - 0xffb0 + u32::from(b'0'));
        }
    }
    // State bits 13-14 carry the active layout group, two columns per group.
    let group = usize::from((u16::from(state) >> 13) & 0x3);
    let base = if sym_at(group * 2).is_some() { group * 2 } else { 0 };
    let shift = state.contains(KeyButMask::SHIFT);
    let shifted = if shift { sym_at(base + 1) } else { None };
    let ch = keysym_to_char(shifted.or_else(|| sym_at(base))?)?;
    if state.contains(KeyButMask::LOCK) && ch.is_alphabetic() {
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
    /// Keysyms `0x6c0..=0x6df` (lowercase). The uppercase letters follow 0x20 higher.
    const CYRILLIC: &str = "юабцдефгхийклмнопярстужвьызшэщчъ";
    match sym {
        0x20..=0x7e | 0xa0..=0xff => char::from_u32(sym),
        0x0100_0000..=0x0110_ffff => char::from_u32(sym - 0x0100_0000),
        0x06a3 => Some('ё'),
        0x06a4 => Some('є'),
        0x06a6 => Some('і'),
        0x06a7 => Some('ї'),
        0x06ad => Some('ґ'),
        0x06ae => Some('ў'),
        0x06b0 => Some('№'),
        0x06b3 => Some('Ё'),
        0x06b4 => Some('Є'),
        0x06b6 => Some('І'),
        0x06b7 => Some('Ї'),
        0x06bd => Some('Ґ'),
        0x06be => Some('Ў'),
        0x06c0..=0x06df => CYRILLIC.chars().nth((sym - 0x06c0) as usize),
        0x06e0..=0x06ff => CYRILLIC
            .chars()
            .nth((sym - 0x06e0) as usize)
            .and_then(|c| c.to_uppercase().next()),
        _ => None,
    }
}
