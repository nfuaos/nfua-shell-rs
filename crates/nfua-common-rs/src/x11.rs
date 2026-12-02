//! X11 helpers (`x11rb`) and compile-time leak-proof RAII keyboard/pointer grab guards.
//!
//! Any X11 keyboard or pointer grab taken via [`KeyboardGrabGuard`] or
//! [`PointerGrabGuard`] is automatically released in `Drop`, even across early
//! returns or panics.

use crate::{config, paths};
use serde_json::Value;
use std::env;
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as RandrExt;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as XprotoExt, EventMask, GrabMode, GrabStatus, Window,
};
use x11rb::CURRENT_TIME;

/// Screen rectangle `(x, y, width, height)` in device pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Abstract X11 grab backend implemented for `x11rb::connection::Connection` and
/// mockable in unit tests.
pub trait X11GrabBackend {
    type Error: std::fmt::Debug;

    fn grab_keyboard_raw(&self, window: Window, owner_events: bool) -> Result<GrabStatus, Self::Error>;
    fn ungrab_keyboard_raw(&self) -> Result<(), Self::Error>;

    fn grab_pointer_raw(
        &self,
        window: Window,
        owner_events: bool,
        event_mask: EventMask,
    ) -> Result<GrabStatus, Self::Error>;
    fn ungrab_pointer_raw(&self) -> Result<(), Self::Error>;
}

impl<C: Connection> X11GrabBackend for C {
    type Error = x11rb::errors::ConnectionError;

    fn grab_keyboard_raw(&self, window: Window, owner_events: bool) -> Result<GrabStatus, Self::Error> {
        let cookie = self.grab_keyboard(
            owner_events,
            window,
            CURRENT_TIME,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        )?;
        match cookie.reply() {
            Ok(reply) => Ok(reply.status),
            Err(x11rb::errors::ReplyError::ConnectionError(e)) => Err(e),
            Err(x11rb::errors::ReplyError::X11Error(_)) => Ok(GrabStatus::NOT_VIEWABLE),
        }
    }

    fn ungrab_keyboard_raw(&self) -> Result<(), Self::Error> {
        self.ungrab_keyboard(CURRENT_TIME)?;
        self.flush()?;
        Ok(())
    }

    fn grab_pointer_raw(
        &self,
        window: Window,
        owner_events: bool,
        event_mask: EventMask,
    ) -> Result<GrabStatus, Self::Error> {
        let cookie = self.grab_pointer(
            owner_events,
            window,
            event_mask,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            x11rb::NONE,
            x11rb::NONE,
            CURRENT_TIME,
        )?;
        match cookie.reply() {
            Ok(reply) => Ok(reply.status),
            Err(x11rb::errors::ReplyError::ConnectionError(e)) => Err(e),
            Err(x11rb::errors::ReplyError::X11Error(_)) => Ok(GrabStatus::NOT_VIEWABLE),
        }
    }

    fn ungrab_pointer_raw(&self) -> Result<(), Self::Error> {
        self.ungrab_pointer(CURRENT_TIME)?;
        self.flush()?;
        Ok(())
    }
}

/// RAII guard for an X11 keyboard grab. Automatically ungrabs in `Drop`.
pub struct KeyboardGrabGuard<'a, B: X11GrabBackend> {
    backend: &'a B,
    active: bool,
}

impl<'a, B: X11GrabBackend> KeyboardGrabGuard<'a, B> {
    /// Attempt to grab the keyboard on `window`.
    /// Returns `Ok(Some(guard))` on `GrabStatus::SUCCESS`, `Ok(None)` if grab was refused.
    pub fn acquire(
        backend: &'a B,
        window: Window,
        owner_events: bool,
    ) -> Result<Option<Self>, B::Error> {
        let status = backend.grab_keyboard_raw(window, owner_events)?;
        if status == GrabStatus::SUCCESS {
            Ok(Some(Self {
                backend,
                active: true,
            }))
        } else {
            Ok(None)
        }
    }

    /// Explicitly release the grab before leaving scope.
    pub fn release(mut self) {
        if self.active {
            let _ = self.backend.ungrab_keyboard_raw();
            self.active = false;
        }
    }
}

impl<B: X11GrabBackend> Drop for KeyboardGrabGuard<'_, B> {
    fn drop(&mut self) {
        if self.active {
            let _ = self.backend.ungrab_keyboard_raw();
            self.active = false;
        }
    }
}

/// RAII guard for an X11 pointer grab. Automatically ungrabs in `Drop`.
pub struct PointerGrabGuard<'a, B: X11GrabBackend> {
    backend: &'a B,
    active: bool,
}

impl<'a, B: X11GrabBackend> PointerGrabGuard<'a, B> {
    /// Attempt to grab the pointer on `window`.
    /// Returns `Ok(Some(guard))` on `GrabStatus::SUCCESS`, `Ok(None)` if grab was refused.
    pub fn acquire(
        backend: &'a B,
        window: Window,
        owner_events: bool,
        event_mask: EventMask,
    ) -> Result<Option<Self>, B::Error> {
        let status = backend.grab_pointer_raw(window, owner_events, event_mask)?;
        if status == GrabStatus::SUCCESS {
            Ok(Some(Self {
                backend,
                active: true,
            }))
        } else {
            Ok(None)
        }
    }

    /// Explicitly release the grab before leaving scope.
    pub fn release(mut self) {
        if self.active {
            let _ = self.backend.ungrab_pointer_raw();
            self.active = false;
        }
    }
}

impl<B: X11GrabBackend> Drop for PointerGrabGuard<'_, B> {
    fn drop(&mut self) {
        if self.active {
            let _ = self.backend.ungrab_pointer_raw();
            self.active = false;
        }
    }
}

/// Check whether an EWMH compositing manager owns `_NET_WM_CM_S<screen_num>`.
pub fn compositor_running<C: Connection>(conn: &C, screen_num: usize) -> bool {
    let atom_name = format!("_NET_WM_CM_S{screen_num}");
    let Ok(atom_cookie) = conn.intern_atom(false, atom_name.as_bytes()) else {
        return false;
    };
    let Ok(atom_reply) = atom_cookie.reply() else {
        return false;
    };
    let Ok(owner_cookie) = conn.get_selection_owner(atom_reply.atom) else {
        return false;
    };
    owner_cookie
        .reply()
        .map(|r| r.owner != x11rb::NONE)
        .unwrap_or(false)
}

/// Query `_NET_WORKAREA` on `root`, falling back to `fallback`.
pub fn workarea<C: Connection>(conn: &C, root: Window, fallback: Rect) -> Rect {
    let Ok(atom_cookie) = conn.intern_atom(false, b"_NET_WORKAREA") else {
        return fallback;
    };
    let Ok(atom_reply) = atom_cookie.reply() else {
        return fallback;
    };
    let Ok(prop_cookie) = conn.get_property(false, root, atom_reply.atom, AtomEnum::CARDINAL, 0, 4)
    else {
        return fallback;
    };
    let Ok(reply) = prop_cookie.reply() else {
        return fallback;
    };
    let Some(mut vals) = reply.value32() else {
        return fallback;
    };
    let (Some(x), Some(y), Some(w), Some(h)) = (vals.next(), vals.next(), vals.next(), vals.next())
    else {
        return fallback;
    };
    if w > 0 && h > 0 {
        Rect {
            x: x as i32,
            y: y as i32,
            width: w as i32,
            height: h as i32,
        }
    } else {
        fallback
    }
}

/// Query the primary monitor's geometry and name via RandR, falling back to full root screen.
pub fn primary_monitor<C: Connection>(
    conn: &C,
    root: Window,
    fallback: Rect,
) -> (Rect, Option<String>) {
    let primary_out = conn
        .randr_get_output_primary(root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.output)
        .unwrap_or(x11rb::NONE);
    if primary_out != x11rb::NONE {
        if let Ok(info) = conn
            .randr_get_output_info(primary_out, CURRENT_TIME)
            .and_then(|c| Ok(c.reply()))
        {
            if let Ok(info) = info {
                let name = String::from_utf8_lossy(&info.name).into_owned();
                if info.crtc != x11rb::NONE {
                    if let Ok(Ok(crtc)) = conn
                        .randr_get_crtc_info(info.crtc, CURRENT_TIME)
                        .map(|c| c.reply())
                    {
                        if crtc.width > 0 && crtc.height > 0 {
                            return (
                                Rect {
                                    x: i32::from(crtc.x),
                                    y: i32::from(crtc.y),
                                    width: i32::from(crtc.width),
                                    height: i32::from(crtc.height),
                                },
                                Some(name),
                            );
                        }
                    }
                }
            }
        }
    }
    (fallback, None)
}

fn parse_first_scale_number(text: &str) -> Option<f64> {
    for token in text.split([';', ',', ' ', '\t']) {
        if token.is_empty() {
            continue;
        }
        let val_str = token.rsplit_once('=').map(|(_, v)| v).unwrap_or(token);
        if let Ok(v) = val_str.parse::<f64>() {
            if v.is_finite() && v > 0.0 {
                return Some(v);
            }
        }
    }
    None
}

/// Determine the desktop scale factor for `app` (matching `nfua_common.scale.app_scale`):
/// `$<APP>_SCALE` -> `NFUA_SCALE_FACTOR` -> `NFUA_SCALE` -> `QT_SCREEN_SCALE_FACTORS` ->
/// `QT_SCALE_FACTOR` -> `GDK_SCALE` * `GDK_DPI_SCALE` (without letting a bare `GDK_SCALE=1`
/// mask `scale.json`) -> `~/.config/nfua/shell/scale.json` -> `1.0`. Clamped to `1.0..=4.0`.
pub fn app_scale(app: &str) -> f64 {
    let vars = [
        paths::env_name(app, "SCALE"),
        "NFUA_SCALE_FACTOR".to_string(),
        "NFUA_SCALE".to_string(),
        "QT_SCREEN_SCALE_FACTORS".to_string(),
        "QT_SCALE_FACTOR".to_string(),
    ];
    for var in &vars {
        if let Ok(raw) = env::var(var) {
            if let Some(v) = parse_first_scale_number(&raw) {
                return v.clamp(1.0, 4.0);
            }
        }
    }
    let gdk_scale = env::var("GDK_SCALE")
        .ok()
        .and_then(|raw| parse_first_scale_number(&raw));
    let gdk_dpi = env::var("GDK_DPI_SCALE")
        .ok()
        .and_then(|raw| parse_first_scale_number(&raw));
    if let Some(gs) = gdk_scale {
        let combined = (gs * gdk_dpi.unwrap_or(1.0)).clamp(1.0, 4.0);
        if gdk_dpi.is_some() || (combined - 1.0).abs() > 0.01 {
            return combined;
        }
    } else if let Some(gd) = gdk_dpi {
        if (gd - 1.0).abs() > 0.01 {
            return gd.clamp(1.0, 4.0);
        }
    }
    // Shell scale.json fallback
    let scale_path = paths::shell_file("scale.json");
    let map = config::read(&scale_path);
    if let Some(v) = map.get("scale").and_then(Value::as_f64) {
        if v.is_finite() && v > 0.0 {
            return v.clamp(1.0, 4.0);
        }
    }
    1.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct MockGrabBackend {
        kbd_grabbed: Cell<bool>,
        kbd_ungrab_count: Cell<u32>,
        ptr_grabbed: Cell<bool>,
        ptr_ungrab_count: Cell<u32>,
        fail_grab: bool,
    }

    impl MockGrabBackend {
        fn new(fail_grab: bool) -> Self {
            Self {
                kbd_grabbed: Cell::new(false),
                kbd_ungrab_count: Cell::new(0),
                ptr_grabbed: Cell::new(false),
                ptr_ungrab_count: Cell::new(0),
                fail_grab,
            }
        }
    }

    impl X11GrabBackend for MockGrabBackend {
        type Error = ();

        fn grab_keyboard_raw(&self, _w: Window, _oe: bool) -> Result<GrabStatus, Self::Error> {
            if self.fail_grab {
                return Ok(GrabStatus::ALREADY_GRABBED);
            }
            self.kbd_grabbed.set(true);
            Ok(GrabStatus::SUCCESS)
        }

        fn ungrab_keyboard_raw(&self) -> Result<(), Self::Error> {
            self.kbd_grabbed.set(false);
            self.kbd_ungrab_count.set(self.kbd_ungrab_count.get() + 1);
            Ok(())
        }

        fn grab_pointer_raw(
            &self,
            _w: Window,
            _oe: bool,
            _m: EventMask,
        ) -> Result<GrabStatus, Self::Error> {
            if self.fail_grab {
                return Ok(GrabStatus::ALREADY_GRABBED);
            }
            self.ptr_grabbed.set(true);
            Ok(GrabStatus::SUCCESS)
        }

        fn ungrab_pointer_raw(&self) -> Result<(), Self::Error> {
            self.ptr_grabbed.set(false);
            self.ptr_ungrab_count.set(self.ptr_ungrab_count.get() + 1);
            Ok(())
        }
    }

    #[test]
    fn test_raii_keyboard_and_pointer_guards_drop_cleanly() {
        let mock = MockGrabBackend::new(false);
        {
            let _kg = KeyboardGrabGuard::acquire(&mock, 1, false).unwrap().unwrap();
            let _pg = PointerGrabGuard::acquire(&mock, 1, false, EventMask::BUTTON_PRESS)
                .unwrap()
                .unwrap();
            assert!(mock.kbd_grabbed.get());
            assert!(mock.ptr_grabbed.get());
        }
        assert!(!mock.kbd_grabbed.get());
        assert!(!mock.ptr_grabbed.get());
        assert_eq!(mock.kbd_ungrab_count.get(), 1);
        assert_eq!(mock.ptr_ungrab_count.get(), 1);
    }

    #[test]
    fn test_raii_grab_guard_ungrabs_on_panic() {
        let mock = MockGrabBackend::new(false);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _kg = KeyboardGrabGuard::acquire(&mock, 1, false).unwrap().unwrap();
            assert!(mock.kbd_grabbed.get());
            panic!("simulated panic while holding grab");
        }));
        assert!(res.is_err());
        assert!(!mock.kbd_grabbed.get());
        assert_eq!(mock.kbd_ungrab_count.get(), 1);
    }

    #[test]
    fn test_raii_grab_guard_returns_none_when_refused() {
        let mock = MockGrabBackend::new(true);
        assert!(KeyboardGrabGuard::acquire(&mock, 1, false).unwrap().is_none());
        assert!(PointerGrabGuard::acquire(&mock, 1, false, EventMask::NO_EVENT)
            .unwrap()
            .is_none());
        assert_eq!(mock.kbd_ungrab_count.get(), 0);
        assert_eq!(mock.ptr_ungrab_count.get(), 0);
    }

    #[test]
    fn test_scale_number_parser() {
        assert_eq!(parse_first_scale_number("2"), Some(2.0));
        assert_eq!(parse_first_scale_number("HDMI-0=2;DP-1=1.5"), Some(2.0));
        assert_eq!(parse_first_scale_number("1.5"), Some(1.5));
        assert_eq!(parse_first_scale_number("bad"), None);
    }
}
