//! Compile-time RAII X11 keyboard + pointer grab guards & full US + Ukrainian Cyrillic X11 keycode decoder.

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Allow, ConnectionExt, EventMask, GrabMode, GrabStatus, InputFocus, Window,
};
use x11rb::rust_connection::RustConnection;

pub const XK_BACKSPACE: u32 = 0xff08;
pub const XK_KP_ENTER: u32 = 0xff8d;

// ---------------------------------------------------------------------------
// Active Keyboard & Pointer Grab RAII Guards (Compile-time leak-proof!)
// ---------------------------------------------------------------------------

pub struct ActiveKeyboardGrab<'a> {
    conn: &'a RustConnection,
}

impl<'a> ActiveKeyboardGrab<'a> {
    /// Non-blocking attempt to acquire an active X11 keyboard grab and focus `win`.
    /// Callers retry on transient `AlreadyGrabbed` / `NotViewable` every 30 ms.
    pub fn try_acquire(conn: &'a RustConnection, win: Window) -> Result<Self, GrabStatus> {
        let status = conn
            .grab_keyboard(
                true,
                win,
                x11rb::CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.status)
            .unwrap_or(GrabStatus::NOT_VIEWABLE);
        if status == GrabStatus::SUCCESS {
            let _ = conn.set_input_focus(InputFocus::POINTER_ROOT, win, x11rb::CURRENT_TIME);
            let _ = conn.flush();
            Ok(Self { conn })
        } else {
            Err(status)
        }
    }
}

impl Drop for ActiveKeyboardGrab<'_> {
    fn drop(&mut self) {
        let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
        let _ = self
            .conn
            .allow_events(Allow::ASYNC_KEYBOARD, x11rb::CURRENT_TIME);
        let _ = self.conn.flush();
    }
}

pub struct ActivePointerGrab<'a> {
    conn: &'a RustConnection,
}

impl<'a> ActivePointerGrab<'a> {
    /// Non-blocking attempt to acquire an active X11 pointer grab (`owner_events = true`)
    /// so clicks outside the override-redirect popup dismiss it cleanly while clicks, hover,
    /// and HiDPI cursors inside the popup behave normally.
    pub fn try_acquire(conn: &'a RustConnection, win: Window) -> Result<Self, GrabStatus> {
        let mask = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
        let status = conn
            .grab_pointer(
                true,
                win,
                mask,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                x11rb::NONE,
                x11rb::NONE,
                x11rb::CURRENT_TIME,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.status)
            .unwrap_or(GrabStatus::NOT_VIEWABLE);
        if status == GrabStatus::SUCCESS {
            let _ = conn.flush();
            Ok(Self { conn })
        } else {
            Err(status)
        }
    }
}

impl Drop for ActivePointerGrab<'_> {
    fn drop(&mut self) {
        let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
        let _ = self
            .conn
            .allow_events(Allow::ASYNC_POINTER, x11rb::CURRENT_TIME);
        let _ = self.conn.flush();
    }
}

/// Combined compile-time RAII keyboard + pointer grab guard.
/// Both grabs are acquired independently (retrying transient `AlreadyGrabbed` every 30 ms)
/// and are guaranteed to ungrab on `release_all()` or `Drop` (even on early return or panic).
#[derive(Default)]
pub struct ActiveInputGrab<'a> {
    keyboard: Option<ActiveKeyboardGrab<'a>>,
    pointer: Option<ActivePointerGrab<'a>>,
}

impl<'a> ActiveInputGrab<'a> {
    pub fn is_complete(&self) -> bool {
        self.keyboard.is_some() && self.pointer.is_some()
    }

    pub fn has_any(&self) -> bool {
        self.keyboard.is_some() || self.pointer.is_some()
    }

    pub fn ensure(&mut self, conn: &'a RustConnection, win: Window) -> bool {
        if self.keyboard.is_none() {
            if let Ok(g) = ActiveKeyboardGrab::try_acquire(conn, win) {
                self.keyboard = Some(g);
            }
        }
        if self.pointer.is_none() {
            if let Ok(g) = ActivePointerGrab::try_acquire(conn, win) {
                self.pointer = Some(g);
            }
        }
        self.is_complete()
    }

    pub fn release_all(&mut self) {
        self.pointer = None;
        self.keyboard = None;
    }
}

// ---------------------------------------------------------------------------
// Full X11 Multi-Group (US + Ukrainian Cyrillic) Keysym Decoder
// ---------------------------------------------------------------------------

pub struct KeyboardLayoutMap {
    min_kc: u8,
    per_kc: usize,
    keysyms: Vec<u32>,
}

impl KeyboardLayoutMap {
    pub fn from_connection(conn: &RustConnection) -> Self {
        let min_kc = conn.setup().min_keycode;
        let max_kc = conn.setup().max_keycode;
        let count = max_kc.saturating_sub(min_kc).saturating_add(1);
        if let Ok(cookie) = conn.get_keyboard_mapping(min_kc, count) {
            if let Ok(rep) = cookie.reply() {
                return Self {
                    min_kc,
                    per_kc: rep.keysyms_per_keycode as usize,
                    keysyms: rep.keysyms,
                };
            }
        }
        Self {
            min_kc,
            per_kc: 0,
            keysyms: Vec::new(),
        }
    }

    pub fn reload(&mut self, conn: &RustConnection) {
        *self = Self::from_connection(conn);
    }

    /// Resolve a `KeyPress` `(detail, state)` to a printable Unicode `char` (US Latin + Ukrainian Cyrillic).
    pub fn decode_char(&self, detail: u8, state: u16) -> Option<char> {
        if self.per_kc == 0 || detail < self.min_kc {
            return None;
        }
        let idx = (detail - self.min_kc) as usize;
        let base = idx * self.per_kc;
        if base >= self.keysyms.len() {
            return None;
        }
        let shift = (state & 0x01) != 0;
        let lock = (state & 0x02) != 0;
        let group = ((state >> 13) & 0x03) as usize;

        // X11 core mapping: cols 0,1 = group 0 (unshifted, shifted); cols 2,3 = group 1; etc.
        let group_off = group * 2;
        let mut sym_lo = self.keysyms.get(base + group_off).copied().unwrap_or(0);
        let mut sym_hi = self.keysyms.get(base + group_off + 1).copied().unwrap_or(0);

        // Fallback to group 0 if this key has no entry in the active group
        if sym_lo == 0 && sym_hi == 0 && group > 0 {
            sym_lo = self.keysyms.get(base).copied().unwrap_or(0);
            sym_hi = self.keysyms.get(base + 1).copied().unwrap_or(0);
        }

        let raw_sym = if shift && sym_hi != 0 {
            sym_hi
        } else {
            sym_lo
        };
        let mut ch = keysym_to_char(raw_sym)?;
        if lock && !shift {
            ch = ch.to_uppercase().next().unwrap_or(ch);
        } else if lock && shift {
            ch = ch.to_lowercase().next().unwrap_or(ch);
        }
        Some(ch)
    }
}

/// Convert X11 keysym (Latin-1, Unicode `0x0100_0000+`, or X11 Cyrillic `0x06a0..=0x06ff`) to `char`.
pub fn keysym_to_char(sym: u32) -> Option<char> {
    if (0x0020..=0x007e).contains(&sym) || (0x00a0..=0x00ff).contains(&sym) {
        return char::from_u32(sym);
    }
    if (sym & 0xff00_0000) == 0x0100_0000 {
        let cp = sym & 0x00ff_ffff;
        return char::from_u32(cp).filter(|c| !c.is_control());
    }
    // Standard X11 Cyrillic keysyms (including Ukrainian є, і, ї, ґ & uppercase)
    let cyr = match sym {
        0x06a1 => 'ђ',
        0x06a2 => 'ѓ',
        0x06a3 => 'ё',
        0x06a4 => 'є', // Ukrainian ye
        0x06a5 => 'ѕ',
        0x06a6 => 'і', // Ukrainian i
        0x06a7 => 'ї', // Ukrainian yi
        0x06a8 => 'ј',
        0x06a9 => 'љ',
        0x06aa => 'њ',
        0x06ab => 'ћ',
        0x06ac => 'ќ',
        0x06ad => 'ґ', // Ukrainian ghe with upturn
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
