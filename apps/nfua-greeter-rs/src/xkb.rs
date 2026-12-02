//! XKB keyboard layout, Caps Lock / NumLock, UTF-8 keysym translation, and RandR primary screen scale.
//!
//! Mirrors `nfua-greeter/greeter/xkb.py`, `vendor/x11.py`, and `screens.py` 1:1 without requiring
//! `setxkbmap` subprocesses or extra Cargo crates.

use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_uint, c_ulong, c_void, CString};
use std::fs;
use std::ptr;

use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as RandrExt;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as XprotoExt, KeyButMask};
use x11rb::rust_connection::RustConnection;

const XKB_USE_CORE_KBD: c_uint = 0x100;
const LOCK_MASK: u8 = 1 << 1;
const XK_NUM_LOCK: c_ulong = 0xFF7F;

#[repr(C)]
#[derive(Default, Debug, Clone, Copy)]
struct XkbStateRec {
    group: u8,
    locked_group: u8,
    base_group: u16,
    latched_group: u16,
    mods: u8,
    base_mods: u8,
    latched_mods: u8,
    locked_mods: u8,
    compat_state: u8,
    grab_mods: u8,
    compat_grab_mods: u8,
    lookup_mods: u8,
    compat_lookup_mods: u8,
    ptr_buttons: u16,
}

type FnXOpenDisplay = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type FnXCloseDisplay = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnXFlush = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnXkbGetState = unsafe extern "C" fn(*mut c_void, c_uint, *mut XkbStateRec) -> c_int;
type FnXkbLockGroup = unsafe extern "C" fn(*mut c_void, c_uint, c_uint) -> c_int;
type FnXkbKeysymToModifiers = unsafe extern "C" fn(*mut c_void, c_ulong) -> c_uint;
type FnXkbLockModifiers = unsafe extern "C" fn(*mut c_void, c_uint, c_uint, c_uint) -> c_int;
type FnXkbKeycodeToKeysym = unsafe extern "C" fn(*mut c_void, u8, c_int, c_int) -> c_ulong;

/// Live Xlib/XKB handle loaded via `dlopen("libX11.so.6")`.
pub struct XkbHandle {
    lib: *mut c_void,
    dpy: *mut c_void,
    x_close: FnXCloseDisplay,
    x_flush: FnXFlush,
    xkb_get_state: FnXkbGetState,
    xkb_lock_group: FnXkbLockGroup,
    xkb_keysym_to_mods: FnXkbKeysymToModifiers,
    xkb_lock_mods: FnXkbLockModifiers,
    xkb_kc_to_ks: Option<FnXkbKeycodeToKeysym>,
}

impl XkbHandle {
    pub fn open() -> Option<Self> {
        unsafe {
            let name = CString::new("libX11.so.6").ok()?;
            let lib = libc::dlopen(name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
            if lib.is_null() {
                return None;
            }
            macro_rules! sym {
                ($s:literal, $t:ty) => {{
                    let cs = CString::new($s).ok()?;
                    let p = libc::dlsym(lib, cs.as_ptr());
                    if p.is_null() {
                        libc::dlclose(lib);
                        return None;
                    }
                    std::mem::transmute::<*mut c_void, $t>(p)
                }};
            }
            let x_open = sym!("XOpenDisplay", FnXOpenDisplay);
            let x_close = sym!("XCloseDisplay", FnXCloseDisplay);
            let x_flush = sym!("XFlush", FnXFlush);
            let xkb_get_state = sym!("XkbGetState", FnXkbGetState);
            let xkb_lock_group = sym!("XkbLockGroup", FnXkbLockGroup);
            let xkb_keysym_to_mods = sym!("XkbKeysymToModifiers", FnXkbKeysymToModifiers);
            let xkb_lock_mods = sym!("XkbLockModifiers", FnXkbLockModifiers);

            let kc_cs = CString::new("XkbKeycodeToKeysym").ok()?;
            let kc_ptr = libc::dlsym(lib, kc_cs.as_ptr());
            let xkb_kc_to_ks = if kc_ptr.is_null() {
                None
            } else {
                Some(std::mem::transmute::<*mut c_void, FnXkbKeycodeToKeysym>(
                    kc_ptr,
                ))
            };

            let dpy = x_open(ptr::null());
            if dpy.is_null() {
                libc::dlclose(lib);
                return None;
            }
            Some(Self {
                lib,
                dpy,
                x_close,
                x_flush,
                xkb_get_state,
                xkb_lock_group,
                xkb_keysym_to_mods,
                xkb_lock_mods,
                xkb_kc_to_ks,
            })
        }
    }

    /// Return `(active_group_index, caps_lock_on)`.
    pub fn kbd_state(&self) -> (usize, bool) {
        let mut st = XkbStateRec::default();
        unsafe {
            (self.xkb_get_state)(self.dpy, XKB_USE_CORE_KBD, &mut st);
        }
        (st.group as usize, (st.locked_mods & LOCK_MASK) != 0)
    }

    /// Return whether NumLock is currently active.
    pub fn numlock_on(&self) -> Option<bool> {
        unsafe {
            let mask = (self.xkb_keysym_to_mods)(self.dpy, XK_NUM_LOCK);
            if mask == 0 {
                return None;
            }
            let mut st = XkbStateRec::default();
            (self.xkb_get_state)(self.dpy, XKB_USE_CORE_KBD, &mut st);
            Some((st.locked_mods as c_uint & mask) != 0)
        }
    }

    /// Switch active XKB layout group (`XkbLockGroup`).
    pub fn lock_group(&self, group: usize) {
        unsafe {
            (self.xkb_lock_group)(self.dpy, XKB_USE_CORE_KBD, group as c_uint);
            (self.x_flush)(self.dpy);
        }
    }

    /// Best-effort NumLock enable via `XkbLockModifiers` (never panics).
    pub fn enable_numlock(&self) -> bool {
        if let Ok(v) = std::env::var("NFUA_GREETER_NO_NUMLOCK") {
            if matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            ) {
                return false;
            }
        }
        unsafe {
            let mask = (self.xkb_keysym_to_mods)(self.dpy, XK_NUM_LOCK);
            if mask == 0 {
                return false;
            }
            (self.xkb_lock_mods)(self.dpy, XKB_USE_CORE_KBD, mask, mask);
            (self.x_flush)(self.dpy);
            true
        }
    }

    /// Resolve an X11 keycode in the given XKB `group` and shift/caps `level`.
    pub fn keysym_for(&self, keycode: u8, group: usize, shift: bool, caps: bool) -> u32 {
        let Some(f) = self.xkb_kc_to_ks else {
            return 0;
        };
        unsafe {
            let base = f(self.dpy, keycode, group as c_int, 0) as u32;
            let shifted = f(self.dpy, keycode, group as c_int, 1) as u32;
            if shift {
                if shifted != 0 {
                    shifted
                } else {
                    base
                }
            } else if caps {
                // Caps Lock only affects alphabetic characters
                if let Some(ch) = keysym_to_char(base) {
                    if ch.is_alphabetic() {
                        if shifted != 0 {
                            return shifted;
                        }
                        if let Some(up) = ch.to_uppercase().next() {
                            return char_to_unicode_keysym(up);
                        }
                    }
                }
                base
            } else {
                base
            }
        }
    }
}

impl Drop for XkbHandle {
    fn drop(&mut self) {
        unsafe {
            if !self.dpy.is_null() {
                (self.x_close)(self.dpy);
            }
            if !self.lib.is_null() {
                libc::dlclose(self.lib);
            }
        }
    }
}

fn char_to_unicode_keysym(c: char) -> u32 {
    let cp = c as u32;
    if (0x20..=0x7e).contains(&cp) {
        cp
    } else {
        0x0100_0000 | cp
    }
}

/// Convert an X11 keysym (Latin-1, Unicode `0x0100_0000+`, Cyrillic `0x06xx`) into a printable `char`.
pub fn keysym_to_char(ks: u32) -> Option<char> {
    if (0x0020..=0x007e).contains(&ks) || (0x00a0..=0x00ff).contains(&ks) {
        return char::from_u32(ks);
    }
    if (0x0100_0000..=0x0110_ffff).contains(&ks) {
        let ch = char::from_u32(ks & 0x00ff_ffff)?;
        return (!ch.is_control()).then_some(ch);
    }
    // X11 Cyrillic keysyms (Ukrainian + standard Cyrillic block)
    let cyr = match ks {
        0x06a3 => 'ё',
        0x06b3 => 'Ё',
        0x06a4 => 'є',
        0x06b4 => 'Є',
        0x06a6 => 'і',
        0x06b6 => 'І',
        0x06a7 => 'ї',
        0x06b7 => 'Ї',
        0x06ad => 'ґ',
        0x06bd => 'Ґ',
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
        // Keypad digits / symbols
        0xffaa => '*',
        0xffab => '+',
        0xffad => '-',
        0xffae => '.',
        0xffaf => '/',
        0xffb0..=0xffb9 => char::from_u32(('0' as u32) + (ks - 0xffb0))?,
        _ => return None,
    };
    Some(cyr)
}

/// Read configured XKB layout codes from `_XKB_RULES_NAMES` on the root window.
pub fn read_layouts(conn: &RustConnection, root: u32) -> Vec<String> {
    let Ok(atom_c) = conn.intern_atom(true, b"_XKB_RULES_NAMES") else {
        return vec!["us".to_string()];
    };
    let Ok(atom_r) = atom_c.reply() else {
        return vec!["us".to_string()];
    };
    if atom_r.atom == 0 {
        return vec!["us".to_string()];
    }
    let Ok(prop_c) = conn.get_property(false, root, atom_r.atom, AtomEnum::STRING, 0, 1024) else {
        return vec!["us".to_string()];
    };
    let Ok(prop_r) = prop_c.reply() else {
        return vec!["us".to_string()];
    };
    let parts: Vec<String> = prop_r
        .value
        .split(|&b| b == 0)
        .map(|s| String::from_utf8_lossy(s).to_string())
        .collect();
    if let Some(lay) = parts.get(2) {
        let codes: Vec<String> = lay
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        if !codes.is_empty() {
            return codes;
        }
    }
    vec!["us".to_string()]
}

/// Display badge label (`us -> ENG`, `ua -> УКР`, etc.) matching `lockscreen/settings.py` + `xkb.py`.
pub fn layout_label(code: &str) -> String {
    match code {
        "us" | "gb" => "ENG".to_string(),
        "ua" => "УКР".to_string(),
        "ru" => "РУС".to_string(),
        "de" => "DEU".to_string(),
        "fr" => "FRA".to_string(),
        "pl" => "POL".to_string(),
        other => other.chars().take(3).collect::<String>().to_uppercase(),
    }
}

/// Human-readable layout description (built-in fast table, only parses `/usr/share/X11/xkb/rules/evdev.xml`
/// when an unknown layout code is requested — saves ~35 ms on startup!).
pub fn layout_descriptions_for(codes: &[String]) -> HashMap<String, String> {
    let mut map: HashMap<String, String> = [
        ("us", "English (US)"),
        ("gb", "English (UK)"),
        ("ua", "Ukrainian"),
        ("ru", "Russian"),
        ("de", "German"),
        ("fr", "French"),
        ("pl", "Polish"),
        ("es", "Spanish"),
        ("it", "Italian"),
        ("pt", "Portuguese"),
        ("nl", "Dutch"),
        ("cz", "Czech"),
        ("sk", "Slovak"),
        ("ro", "Romanian"),
        ("hu", "Hungarian"),
        ("tr", "Turkish"),
        ("jp", "Japanese"),
        ("kr", "Korean"),
        ("cn", "Chinese"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();

    if codes.iter().all(|c| map.contains_key(c.as_str())) {
        return map;
    }

    if let Ok(xml) = fs::read_to_string("/usr/share/X11/xkb/rules/evdev.xml") {
        // Lightweight streaming scan of `<layout><configItem><name>...<description>...`
        let mut cursor = xml.as_str();
        while let Some(idx) = cursor.find("<layout>") {
            cursor = &cursor[idx + 8..];
            let Some(end) = cursor.find("</configItem>") else {
                break;
            };
            let block = &cursor[..end];
            if let (Some(name), Some(desc)) = (
                extract_tag(block, "name"),
                extract_tag(block, "description"),
            ) {
                if !name.is_empty() && !desc.is_empty() {
                    map.insert(name, desc);
                }
            }
            cursor = &cursor[end + 13..];
        }
    }
    map
}

fn extract_tag(block: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let s = block.find(&open)? + open.len();
    let e = block[s..].find(&close)? + s;
    Some(block[s..e].trim().to_string())
}

/// `Ctrl+Shift` on-release layout-switch state machine (exact 1:1 with `greeter.py`).
#[derive(Debug, Default)]
pub struct CtrlShiftChord {
    ctrl_down: bool,
    shift_down: bool,
    dirty: bool,
    armed: bool,
}

impl CtrlShiftChord {
    pub fn on_press(&mut self, keysym: u32) -> bool {
        const XK_SHIFT_L: u32 = 0xffe1;
        const XK_SHIFT_R: u32 = 0xffe2;
        const XK_CTRL_L: u32 = 0xffe3;
        const XK_CTRL_R: u32 = 0xffe4;

        match keysym {
            XK_CTRL_L | XK_CTRL_R => {
                if !self.ctrl_down && !self.shift_down {
                    self.dirty = false;
                }
                self.ctrl_down = true;
                if self.ctrl_down && self.shift_down && !self.dirty {
                    self.armed = true;
                }
                true
            }
            XK_SHIFT_L | XK_SHIFT_R => {
                if !self.ctrl_down && !self.shift_down {
                    self.dirty = false;
                }
                self.shift_down = true;
                if self.ctrl_down && self.shift_down && !self.dirty {
                    self.armed = true;
                }
                true
            }
            _ => {
                self.dirty = true;
                self.armed = false;
                false
            }
        }
    }

    /// Returns `true` when releasing Ctrl or Shift completes a clean `Ctrl+Shift` chord.
    pub fn on_release(&mut self, keysym: u32) -> bool {
        const XK_SHIFT_L: u32 = 0xffe1;
        const XK_SHIFT_R: u32 = 0xffe2;
        const XK_CTRL_L: u32 = 0xffe3;
        const XK_CTRL_R: u32 = 0xffe4;

        let switched = match keysym {
            XK_CTRL_L | XK_CTRL_R => {
                let fire = self.armed && !self.dirty;
                self.armed = false;
                self.ctrl_down = false;
                if !self.ctrl_down && !self.shift_down {
                    self.dirty = false;
                }
                fire
            }
            XK_SHIFT_L | XK_SHIFT_R => {
                let fire = self.armed && !self.dirty;
                self.armed = false;
                self.shift_down = false;
                if !self.ctrl_down && !self.shift_down {
                    self.dirty = false;
                }
                fire
            }
            _ => false,
        };
        switched
    }
}

/// Active RandR output geometry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenOutput {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub mm_w: u32,
    pub mm_h: u32,
    pub primary: bool,
}

impl ScreenOutput {
    pub fn contains_point(&self, px: i32, py: i32) -> bool {
        px >= self.x
            && px < self.x.saturating_add(self.w as i32)
            && py >= self.y
            && py < self.y.saturating_add(self.h as i32)
    }
}

/// Return the index of the primary output (primary flag -> `(0, 0)` -> first).
pub fn pick_primary_index(outs: &[ScreenOutput]) -> Option<usize> {
    outs.iter()
        .position(|o| o.primary)
        .or_else(|| outs.iter().position(|o| o.x == 0 && o.y == 0))
        .or_else(|| (!outs.is_empty()).then_some(0))
}

/// Return the index of the output containing root coordinates `(px, py)`.
pub fn output_index_at(outs: &[ScreenOutput], px: i32, py: i32) -> Option<usize> {
    outs.iter().position(|o| o.contains_point(px, py))
}

/// Return all non-active connected outputs `(index, ScreenOutput)` that need secondary curtains.
pub fn secondary_outputs(outs: &[ScreenOutput], active_idx: usize) -> Vec<(usize, ScreenOutput)> {
    outs.iter()
        .enumerate()
        .filter(|(i, _)| *i != active_idx)
        .map(|(i, o)| (i, o.clone()))
        .collect()
}

/// Active-CRTC primary-first scale with multi-monitor `FIT_MIN_HEIGHT` clamp (`screens.py::fit_outputs`).
pub fn fit_outputs(outs: &[ScreenOutput]) -> f32 {
    const FIT_MIN_HEIGHT: f32 = 720.0;
    let Some(primary) = pick_primary(outs) else {
        return 1.0;
    };
    let mut s = auto_scale_for_output(primary);
    while s > 1.0 && outs.iter().any(|o| o.h > 0 && (o.h as f32) / s < FIT_MIN_HEIGHT) {
        s -= 0.25;
    }
    s.clamp(1.0, 3.0)
}

/// Query active RandR outputs (falls back to the root screen when RandR is unavailable).
pub fn query_outputs(conn: &RustConnection, screen_num: usize) -> Vec<ScreenOutput> {
    let root_scr = &conn.setup().roots[screen_num];
    let root = root_scr.root;
    let fallback = vec![ScreenOutput {
        name: "root".to_string(),
        x: 0,
        y: 0,
        w: root_scr.width_in_pixels as u32,
        h: root_scr.height_in_pixels as u32,
        mm_w: 0,
        mm_h: 0,
        primary: true,
    }];

    let Ok(res_c) = conn.randr_get_screen_resources_current(root) else {
        return fallback;
    };
    let Ok(res) = res_c.reply() else {
        return fallback;
    };
    let primary_id = conn
        .randr_get_output_primary(root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.output)
        .unwrap_or(0);

    let mut outs = Vec::new();
    for oid in res.outputs {
        let Ok(oinfo) = conn
            .randr_get_output_info(oid, res.config_timestamp)
            .and_then(|c| Ok(c.reply()))
        else {
            continue;
        };
        let Ok(oinfo) = oinfo else {
            continue;
        };
        if oinfo.connection != x11rb::protocol::randr::Connection::CONNECTED || oinfo.crtc == 0 {
            continue;
        }
        let Ok(cinfo) = conn
            .randr_get_crtc_info(oinfo.crtc, res.config_timestamp)
            .and_then(|c| Ok(c.reply()))
        else {
            continue;
        };
        let Ok(cinfo) = cinfo else {
            continue;
        };
        if cinfo.width == 0 || cinfo.height == 0 {
            continue;
        }
        let name = String::from_utf8_lossy(&oinfo.name).to_string();
        outs.push(ScreenOutput {
            name,
            x: cinfo.x as i32,
            y: cinfo.y as i32,
            w: cinfo.width as u32,
            h: cinfo.height as u32,
            mm_w: oinfo.mm_width,
            mm_h: oinfo.mm_height,
            primary: oid == primary_id,
        });
    }
    if outs.is_empty() {
        fallback
    } else {
        outs
    }
}

/// Pick the primary output (primary flag -> `(0, 0)` -> first), matching `screens.py::pick_primary`.
pub fn pick_primary(outs: &[ScreenOutput]) -> Option<&ScreenOutput> {
    outs.iter()
        .find(|o| o.primary)
        .or_else(|| outs.iter().find(|o| o.x == 0 && o.y == 0))
        .or_else(|| outs.first())
}

/// Auto-scale rule matching `screens.py::auto_scale` (`1.0..=3.0` in `0.25` steps).
pub fn auto_scale_for_output(o: &ScreenOutput) -> f32 {
    const FIT_MIN_HEIGHT: f32 = 720.0;
    let dpi = if o.mm_w > 0 && o.mm_h > 0 {
        let dx = (o.w as f32) * 25.4 / (o.mm_w as f32);
        let dy = (o.h as f32) * 25.4 / (o.mm_h as f32);
        if (50.0..=600.0).contains(&dx) && (dx - dy).abs() <= 0.2 * dx {
            Some(dx)
        } else {
            None
        }
    } else {
        None
    };
    let mut s = match dpi {
        None => {
            if o.h >= 2000 {
                2.0
            } else {
                1.0
            }
        }
        Some(d) => ((d / 96.0 + 0.05) * 4.0).floor() / 4.0,
    };
    s = s.clamp(1.0, 3.0);
    while s > 1.0 && (o.h as f32) / s < FIT_MIN_HEIGHT {
        s -= 0.25;
    }
    s
}

/// Helper to check whether `KeyButMask` has Shift / Control / Lock set.
pub fn mod_flags(state: KeyButMask) -> (bool, bool, bool, bool) {
    let shift = state.contains(KeyButMask::SHIFT);
    let ctrl = state.contains(KeyButMask::CONTROL);
    let alt = state.contains(KeyButMask::MOD1);
    let caps = state.contains(KeyButMask::LOCK);
    (shift, ctrl, alt, caps)
}
