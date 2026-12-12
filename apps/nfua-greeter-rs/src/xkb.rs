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
const XK_ISO_LEVEL3_SHIFT: c_ulong = 0xFE03;
/// `Mod2`: where every stock XKB keymap puts NumLock; used only if the keymap lookup finds none.
const MOD2_MASK: c_uint = 1 << 4;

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
type FnXkbLookupKeySym =
    unsafe extern "C" fn(*mut c_void, u8, c_uint, *mut c_uint, *mut c_ulong) -> c_int;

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
    xkb_lookup_ks: Option<FnXkbLookupKeySym>,
    /// Real modifiers of the keymap's `NumLock` virtual modifier ([`numlock_vmod_mask`]); 0 =
    /// not resolved.
    numlock_vmod: c_uint,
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

            macro_rules! opt_sym {
                ($s:literal, $t:ty) => {{
                    let cs = CString::new($s).ok()?;
                    let p = libc::dlsym(lib, cs.as_ptr());
                    (!p.is_null()).then(|| std::mem::transmute::<*mut c_void, $t>(p))
                }};
            }
            let xkb_kc_to_ks = opt_sym!("XkbKeycodeToKeysym", FnXkbKeycodeToKeysym);
            let xkb_lookup_ks = opt_sym!("XkbLookupKeySym", FnXkbLookupKeySym);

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
                xkb_lookup_ks,
                numlock_vmod: 0,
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

    /// Use `mask` (the `NumLock` virtual modifier's real modifiers) for NumLock.
    pub fn set_numlock_vmod(&mut self, mask: Option<u8>) {
        self.numlock_vmod = mask.map_or(0, c_uint::from);
    }

    /// True when [`Self::numlock_mask`] comes from the keymap's `NumLock` virtual modifier.
    pub fn numlock_from_vmod(&self) -> bool {
        self.numlock_vmod != 0
    }

    /// Real modifier bound to NumLock in the live keymap: the `NumLock` virtual modifier when it
    /// was resolved, else the modmap of the keys carrying `Num_Lock`, else `Mod2`.
    pub fn numlock_mask(&self) -> c_uint {
        if self.numlock_vmod != 0 {
            return self.numlock_vmod;
        }
        let mask = unsafe { (self.xkb_keysym_to_mods)(self.dpy, XK_NUM_LOCK) } & 0xff;
        if mask == 0 { MOD2_MASK } else { mask }
    }

    /// Return whether NumLock is currently locked on.
    pub fn numlock_on(&self) -> Option<bool> {
        let mask = self.numlock_mask();
        let mut st = XkbStateRec::default();
        unsafe {
            (self.xkb_get_state)(self.dpy, XKB_USE_CORE_KBD, &mut st);
        }
        Some((st.locked_mods as c_uint & mask) != 0)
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
        let mask = self.numlock_mask();
        // Locks the master keyboard and every keyboard attached to it.
        let ok = unsafe { (self.xkb_lock_mods)(self.dpy, XKB_USE_CORE_KBD, mask, mask) != 0 };
        unsafe {
            (self.x_flush)(self.dpy);
        }
        ok
    }

    /// Modifier mask bound to `ISO_Level3_Shift` (AltGr), usually Mod5; falls back to Mod5.
    pub fn level3_mask(&self) -> u16 {
        let mask = unsafe { (self.xkb_keysym_to_mods)(self.dpy, XK_ISO_LEVEL3_SHIFT) };
        if mask == 0 { 0x80 } else { (mask & 0xff) as u16 }
    }

    /// Resolve an X11 keycode in the given XKB `group` for the Shift / Caps Lock / AltGr state.
    ///
    /// Keypad keys go through `XkbLookupKeySym` with the event's real modifiers and `group`, so
    /// the server's key type decides: `KEYPAD` gives digits while NumLock is locked, and
    /// `numpad:mac` (the system keyboard option) gives digits whatever the NumLock state. A
    /// keypad key only defines the first group (us,ua), so it is recognised by its first-group
    /// keysym and XKB wraps the active group onto that one.
    pub fn keysym_for(
        &self,
        keycode: u8,
        group: usize,
        mods: u16,
        shift: bool,
        caps: bool,
        level3: bool,
    ) -> u32 {
        let Some(f) = self.xkb_kc_to_ks else {
            return 0;
        };
        let mut levels = [0u32; 4];
        for (i, slot) in levels.iter_mut().enumerate() {
            *slot = unsafe { f(self.dpy, keycode, group as c_int, i as c_int) as u32 };
        }
        let keypad = is_keypad_keysym(levels[0])
            || (group != 0 && is_keypad_keysym(unsafe { f(self.dpy, keycode, 0, 0) } as u32));
        if keypad {
            if let Some(ks) = self.lookup_keysym(keycode, group, mods) {
                return ks;
            }
        }
        pick_level_keysym(levels, shift, caps, level3)
    }

    /// Type-aware keysym for `keycode` with core modifiers `mods` in XKB `group`.
    fn lookup_keysym(&self, keycode: u8, group: usize, mods: u16) -> Option<u32> {
        let f = self.xkb_lookup_ks?;
        let state = c_uint::from(mods & 0xff) | ((group as c_uint & 3) << 13);
        let mut mods_rtrn: c_uint = 0;
        let mut ks: c_ulong = 0;
        let ok = unsafe { f(self.dpy, keycode, state, &mut mods_rtrn, &mut ks) };
        (ok != 0 && ks != 0).then_some(ks as u32)
    }
}

/// Keypad keysyms (`KP_Space` .. `KP_Equal`).
pub fn is_keypad_keysym(ks: u32) -> bool {
    (0xff80..=0xffbd).contains(&ks)
}

/// AltGr level 3/4 + Shift / Caps Lock level picking: the shared NFUA OS rules.
pub use nfua_common_rs::xkb::pick_level_keysym;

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

/// Convert an X11 keysym into a printable `char`: the shared NFUA OS table (Latin-1, Unicode
/// keysyms, the Ukrainian alphabet's legacy `0x06xx` keysyms) plus the keypad digits / operators
/// a password field must accept.
pub fn keysym_to_char(ks: u32) -> Option<char> {
    if let Some(c) = nfua_common_rs::xkb::keysym_to_char(ks) {
        return Some(c);
    }
    match ks {
        0xffaa => Some('*'),
        0xffab => Some('+'),
        0xffad => Some('-'),
        0xffae => Some('.'),
        0xffaf => Some('/'),
        0xffb0..=0xffb9 => char::from_u32(('0' as u32) + (ks - 0xffb0)),
        _ => None,
    }
}

const XKB_STATE_NOTIFY_MASK: u16 = 1 << 2;
const XKB_STATE_NOTIFY: u8 = 2;

/// Make the connection XKB-aware (shared [`nfua_common_rs::xkb::enable_xkb_text_input`]) and also
/// select XKB `StateNotify`, so Caps Lock / layout-group changes wake the event loop instead of
/// a periodic `XkbGetState` poll. Returns the XKB first event code, or `None` without XKEYBOARD.
pub fn enable_xkb_state_events(conn: &RustConnection) -> Option<u8> {
    use std::io::IoSlice;
    use x11rb::connection::RequestConnection;
    let first = nfua_common_rs::xkb::enable_xkb_text_input(conn)?;
    let op = conn.extension_information("XKEYBOARD").ok()??.major_opcode;
    // SelectEvents: minor 1, 4 words: deviceSpec UseCoreKbd, affectWhich = selectAll =
    // StateNotify, clear 0, affectMap = map = 0 (leaves the keymap selection above untouched).
    let mut sel = vec![op, 1, 4, 0];
    for v in [0x0100u16, XKB_STATE_NOTIFY_MASK, 0, XKB_STATE_NOTIFY_MASK, 0, 0] {
        sel.extend_from_slice(&v.to_ne_bytes());
    }
    conn.send_request_without_reply(&[IoSlice::new(&sel)], Vec::new()).ok()?;
    let _ = conn.flush();
    Some(first)
}

/// Real modifiers the live keymap binds to its `NumLock` virtual modifier (XKB `GetNames` +
/// `GetMap`), or `None` when the keymap has no such virtual modifier or it maps to nothing.
pub fn numlock_vmod_mask(conn: &RustConnection) -> Option<u8> {
    use x11rb::protocol::xkb::{ConnectionExt as XkbExt, MapPart, NameDetail, ID};
    if !conn.xkb_use_extension(1, 0).ok()?.reply().ok()?.supported {
        return None;
    }
    let atom = conn.intern_atom(true, b"NumLock").ok()?.reply().ok()?.atom;
    if atom == 0 {
        return None;
    }
    let kbd: u16 = ID::USE_CORE_KBD.into();
    let names = conn.xkb_get_names(kbd, NameDetail::VIRTUAL_MOD_NAMES).ok()?.reply().ok()?;
    let bit = vmod_index_named(
        u16::from(names.virtual_mods),
        names.value_list.virtual_mod_names.as_deref()?,
        atom,
    )?;
    let map = conn
        .xkb_get_map(kbd, MapPart::VIRTUAL_MODS, MapPart::from(0u16), 0, 0, 0, 0, 0, 0, 0, 0, (1u16 << bit).into(), 0, 0, 0, 0, 0, 0)
        .ok()?
        .reply()
        .ok()?;
    let real = u16::from(*map.map.vmods_rtrn?.first()?) as u8;
    (real != 0).then_some(real)
}

/// Index of the virtual modifier named `atom`: `names` lists the names of the set bits of
/// `present`, lowest bit first.
fn vmod_index_named(present: u16, names: &[u32], atom: u32) -> Option<u32> {
    (0..16u32).filter(|b| present & (1 << b) != 0).zip(names).find(|(_, &n)| n == atom).map(|(b, _)| b)
}

/// Select XI2 `HierarchyChanged` on `root` and return the core keyboard's device id (the master
/// keyboard paired with the client pointer), or `None` without XInput 2.
pub fn watch_keyboard_attach(conn: &RustConnection, root: u32) -> Option<u16> {
    use x11rb::protocol::xinput::{ConnectionExt as XinputExt, Device, EventMask, XIEventMask};
    let ver = conn.xinput_xi_query_version(2, 0).ok()?.reply().ok()?;
    if ver.major_version < 2 {
        return None;
    }
    let ptr = conn.xinput_xi_get_client_pointer(0u32).ok()?.reply().ok()?.deviceid;
    let info = conn.xinput_xi_query_device(ptr).ok()?.reply().ok()?;
    let kbd = info.infos.iter().find(|d| d.deviceid == ptr)?.attachment;
    let mask = EventMask { deviceid: Device::ALL.into(), mask: vec![XIEventMask::HIERARCHY] };
    conn.xinput_xi_select_events(root, &[mask]).ok()?;
    conn.flush().ok()?;
    Some(kbd)
}

/// True when a `HierarchyChanged` event attaches (or enables) a slave keyboard on `core_kbd`:
/// a plugged-in keyboard, whose own lock state starts with NumLock off.
pub fn is_keyboard_attach(ev: &x11rb::protocol::xinput::HierarchyEvent, core_kbd: u16) -> bool {
    use x11rb::protocol::xinput::{DeviceType, HierarchyMask};
    ev.infos.iter().any(|i| {
        i.type_ == DeviceType::SLAVE_KEYBOARD
            && i.enabled
            && i.attachment == core_kbd
            && i.flags.intersects(HierarchyMask::SLAVE_ATTACHED | HierarchyMask::DEVICE_ENABLED)
    })
}

/// True for a raw XKB `StateNotify` event (xkbType 2) from [`enable_xkb_state_events`].
pub fn is_xkb_state_notify(raw: &[u8], xkb_first_event: u8) -> bool {
    raw.len() >= 2 && raw[0] & 0x7f == xkb_first_event && raw[1] == XKB_STATE_NOTIFY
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

        match keysym {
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
        }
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

#[cfg(test)]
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
#[cfg(test)]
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

/// Scale for one output, clamped only by that output's own height (`FIT_MIN_HEIGHT` rows).
///
/// Every window and curtain is scaled for the output it sits on, so a 1080p secondary never
/// drags a 4K panel down to 150 %.
pub fn fit_output(o: &ScreenOutput) -> f32 {
    auto_scale_for_output(o).clamp(1.0, 3.0)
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
            .map(|c| c.reply())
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
            .map(|c| c.reply())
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
#[cfg(test)]
pub fn pick_primary(outs: &[ScreenOutput]) -> Option<&ScreenOutput> {
    outs.iter()
        .find(|o| o.primary)
        .or_else(|| outs.iter().find(|o| o.x == 0 && o.y == 0))
        .or_else(|| outs.first())
}

/// Auto-scale rule matching `screens.py::auto_scale` (`1.0..=3.0` in `0.25` steps).
pub fn auto_scale_for_output(o: &ScreenOutput) -> f32 {
    const FIT_MIN_HEIGHT: f32 = 720.0;
    // 2160p-class panels are integer 200 %: a big 4K monitor (e.g. 31.5" at ~140 DPI) would
    // otherwise land on a fractional 150 %, which blurs nothing here but wastes the panel.
    if o.h >= 2000 && (o.h as f32) / 2.0 >= FIT_MIN_HEIGHT {
        return 2.0;
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vmod_index_follows_the_set_bits_of_the_names_mask() {
        // Bits 0, 1, 4, 7 have names [A, B, NumLock, D]: NumLock is vmod 4.
        assert_eq!(vmod_index_named(0b1001_0011, &[10, 11, 42, 13], 42), Some(4));
        assert_eq!(vmod_index_named(0b1001_0011, &[10, 11, 42, 13], 99), None);
        // Fewer names than bits never indexes past the list.
        assert_eq!(vmod_index_named(0b1111, &[42], 42), Some(0));
        assert_eq!(vmod_index_named(0, &[42], 42), None);
    }

    fn out(name: &str, w: u32, h: u32, mm_w: u32, mm_h: u32, primary: bool) -> ScreenOutput {
        ScreenOutput {
            name: name.into(),
            x: 0,
            y: 0,
            w,
            h,
            mm_w,
            mm_h,
            primary,
        }
    }

    #[test]
    fn auto_scale_per_output_class() {
        // 24" 1080p (~92 DPI) stays at 100 %.
        assert_eq!(fit_output(&out("HDMI-1", 1920, 1080, 527, 296, true)), 1.0);
        // 27" 1440p (~109 DPI) stays at 100 %.
        assert_eq!(fit_output(&out("DP-1", 2560, 1440, 597, 336, true)), 1.0);
        // 14" 1440p laptop (~210 DPI) is clamped by its own 720-row floor.
        let lap = fit_output(&out("eDP-1", 2560, 1440, 309, 174, true));
        assert!((1440.0 / lap) >= 720.0);
        // 31.5" 4K (139.7 DPI) is integer 200 %, never a fractional 150 %.
        assert_eq!(fit_output(&out("HDMI-0", 3840, 2160, 698, 393, true)), 2.0);
        // 4K with no EDID size is also 200 %.
        assert_eq!(fit_output(&out("HDMI-0", 3840, 2160, 0, 0, true)), 2.0);
    }

    #[test]
    fn mixed_4k_and_1080p_scale_independently() {
        let outs = [
            out("HDMI-0", 3840, 2160, 698, 393, true),
            out("DP-0", 1920, 1080, 527, 296, false),
        ];
        let primary = pick_primary(&outs).unwrap();
        assert_eq!(fit_output(primary), 2.0);
        assert_eq!(fit_output(&outs[1]), 1.0);
    }
}
