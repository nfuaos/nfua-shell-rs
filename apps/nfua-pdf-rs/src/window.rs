//! The X11 window: creation, event loop, drag and drop, fullscreen and saved geometry.

use std::io::Read;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nfua_common_rs::clipboard::ClipboardManager;
use nfua_common_rs::display_hz;
use nfua_common_rs::i18n;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::shm_surface::{detect_scale_strict, PhysicalKeys, ShmSurface};
use nfua_common_rs::text::TextEngine;
use nfua_common_rs::theme;
use nfua_common_rs::window_geom::{self, SavedGeom, WindowGeomStore};
use nfua_common_rs::window_icon::encode_net_wm_icon;
use nfua_common_rs::xkb;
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

/// Minimum spacing of pointer-only repaints (hover, content drag, scrollbar drag). A full 4K
/// frame is ~33 MB of fill + upload, so a 1000-8000 Hz mouse must not drive one per event.
/// Clicks, wheel, keys and render results are never delayed.
const MOTION_PACE: Duration = Duration::from_millis(6);

/// Whether to repaint now: always for immediate input, and for pending pointer-only changes
/// once the motion pace since the last present has elapsed.
fn repaint_now(immediate: bool, motion_pending: bool, now: Instant, last_present: Instant) -> bool {
    immediate || (motion_pending && now >= last_present + MOTION_PACE)
}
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
    // XKB-aware first: otherwise the server reports layout group 0 for every key and
    // Ukrainian typed into the find field comes out as Latin letters.
    let xkb_event = xkb::enable_xkb_text_input(&conn);
    let mut keys = PhysicalKeys::from_connection(&conn);
    let mut text_keys = TextKeys::from_connection(&conn);
    let mut theme_watch =
        FileWatcher::new(&[theme::theme_file(), theme::fonts_file(), i18n::locale_file()]).ok();

    // Double-buffered: the next frame is painted while Xorg still reads the previous one, so a
    // repaint never waits on a blocking sync round trip.
    let mut surf = ShmSurface::new_double_buffered(&conn);
    surf.ensure_size(&conn, w, h);
    viewer.render(&mut surf);
    conn.map_window(win).map_err(|e| format!("map window: {e}"))?;
    surf.present_and_swap(&conn, win, zw.gc, zw.depth)?;
    let mut last_present = Instant::now();
    // Hover/drag repaints waiting for the motion pace.
    let mut motion_pending = false;

    // Persistent poll set: X connection, wake socket, optional theme watcher.
    let mut fds = vec![poll_in(conn.stream().as_raw_fd()), poll_in(wake.as_raw_fd())];
    if let Some(watch) = &theme_watch {
        fds.push(poll_in(watch.as_raw_fd()));
    }

    let mut size = (w, h);
    let mut running = true;
    while running {
        let mut dirty = false;
        let mut motion_dirty = false;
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
                    motion_dirty |= viewer.on_motion(mx, my);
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
                Event::MappingNotify(_) => {
                    keys = PhysicalKeys::from_connection(&conn);
                    text_keys = TextKeys::from_connection(&conn);
                }
                // An XKB-aware client gets XKB NewKeyboard / Map notifies instead.
                ref ev if nfua_common_rs::xkb::is_keymap_change_event(ev, xkb_event) => {
                    keys = PhysicalKeys::from_connection(&conn);
                    text_keys = TextKeys::from_connection(&conn);
                }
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
                    let key = decode_key(&text_keys, &keys, &kp, viewer.wants_text());
                    dirty |= viewer.on_key(key);
                }
                _ => {}
            }
        }
        if let Some((mx, my)) = motion {
            motion_dirty |= viewer.on_motion(mx, my);
        }

        // Background results. Empty the wake socket first, so no wake-up is ever lost.
        let mut drain = [0u8; 64];
        while wake.read(&mut drain).is_ok_and(|n| n > 0) {}
        while let Ok(ev) = events.try_recv() {
            dirty |= viewer.on_event(ev);
        }
        if let Some(watch) = theme_watch.as_mut() {
            if !watch.drain_changes().is_empty() {
                let _ = i18n::reload_active_locale();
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
        // Clicks, wheel, keys and background results repaint at once; pointer-only repaints
        // (hover, content and scrollbar drags from a 1000-8000 Hz mouse) are paced.
        motion_pending |= motion_dirty;
        dirty = repaint_now(dirty, motion_pending, Instant::now(), last_present);
        if dirty {
            motion_pending = false;
            surf.sync_before_draw(&conn)?;
            viewer.render(&mut surf);
            let new_title = viewer.window_title();
            if new_title != title {
                title = new_title;
                window_geom::set_window_title(&conn, win, &title);
            }
            surf.present_and_swap(&conn, win, zw.gc, zw.depth)?;
            last_present = Instant::now();
        } else if exposed {
            // Repair from the last presented frame (the back buffer is one frame old).
            surf.present_rect(&conn, win, zw.gc, zw.depth, 0, 0, surf.width() as i32, surf.height() as i32)?;
        }
        let _ = conn.flush();
        // Round trips may have queued events inside x11rb, where poll(2) cannot see them.
        if busy || dirty {
            continue;
        }

        let next = [next_timer, motion_pending.then_some(last_present + MOTION_PACE)]
            .into_iter()
            .flatten()
            .min();
        let timeout = next.map(|t| t.saturating_duration_since(Instant::now()).min(Duration::from_secs(60)));
        for f in &mut fds {
            f.revents = 0;
        }
        display_hz::ppoll_ns(&mut fds, timeout).map_err(|e| format!("poll: {e}"))?;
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

fn decode_key(text_keys: &TextKeys, keys: &PhysicalKeys, kp: &KeyPressEvent, text: bool) -> Key {
    let sym = keys.group0_keysym(kp.detail);
    let ctrl = kp.state.contains(KeyButMask::CONTROL);
    let alt = kp.state.contains(KeyButMask::MOD1);
    let ch = if text && !ctrl && !alt {
        text_keys.typed_char(kp.detail, u16::from(kp.state))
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

/// Layout-aware text input: the whole core keymap read once (and again after a keymap change)
/// instead of one server round trip per key press.
pub struct TextKeys {
    map: xkb::CoreKeymap,
    level3_mask: u16,
}

/// Num Lock modifier bit (`Mod2`) of a core key state.
const STATE_NUM_LOCK: u16 = 1 << 4;
const XK_KP_0: u32 = 0xffb0;
const XK_KP_9: u32 = 0xffb9;

impl TextKeys {
    pub fn from_connection(conn: &RustConnection) -> Self {
        let map = xkb::CoreKeymap::from_connection(conn);
        let level3_mask = xkb::level3_mask(conn, &map);
        Self { map, level3_mask }
    }

    pub fn from_parts(map: xkb::CoreKeymap, level3_mask: u16) -> Self {
        Self { map, level3_mask }
    }

    /// Character typed in the active layout group (US, Ukrainian, AltGr levels, Caps Lock,
    /// Unicode keysyms). With Num Lock on, the number pad types its digits.
    pub fn typed_char(&self, keycode: u8, state: u16) -> Option<char> {
        if state & STATE_NUM_LOCK != 0 {
            let kp = self
                .map
                .lookup_with_level3(keycode, state | xkb::STATE_SHIFT, self.level3_mask);
            if (XK_KP_0..=XK_KP_9).contains(&kp) {
                return char::from_u32(kp - XK_KP_0 + u32::from(b'0'));
            }
        }
        xkb::keysym_to_char(self.map.lookup_with_level3(keycode, state, self.level3_mask))
    }
}

#[cfg(test)]
mod pacing_tests {
    use super::*;

    #[test]
    fn pointer_only_repaints_are_paced_and_input_is_immediate() {
        let t0 = Instant::now();
        // Immediate input repaints at once, even right after a present.
        assert!(repaint_now(true, false, t0, t0));
        assert!(repaint_now(true, true, t0, t0));
        // Pointer-only changes wait for the pace.
        assert!(!repaint_now(false, true, t0 + Duration::from_millis(2), t0));
        assert!(repaint_now(false, true, t0 + MOTION_PACE, t0));
        // Nothing pending: nothing to do.
        assert!(!repaint_now(false, false, t0 + Duration::from_secs(1), t0));
        // An 8000 Hz burst over 60 ms yields at most one repaint per pace window.
        let mut last = t0;
        let mut frames = 0;
        for i in 0..480u64 {
            let now = t0 + Duration::from_micros(125 * i);
            if repaint_now(false, true, now, last) {
                frames += 1;
                last = now;
            }
        }
        assert!((9..=11).contains(&frames), "{frames}");
    }
}
