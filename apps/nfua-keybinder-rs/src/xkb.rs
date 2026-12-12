//! Offline keyboard map compilation via `dlopen("libxkbcommon.so.0")`.
//! 1:1 port of `nfua_keybinder/xkb.py`.

use crate::layouts::{self, dead_keysym_glyph, sanitize_layout_pairs, xkb_compile_alias};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::env;
use std::ffi::{CStr, CString};
use std::fs;
use std::io::IoSlice;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::errors::ParseError;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, Window};
use x11rb::rust_connection::RustConnection;
use x11rb::x11_utils::TryParse;

pub const RULES_DIR: &str = "/usr/share/X11/xkb/rules";
pub const ENV_SPEC: &str = "NFUA_KEYBINDER_XKB";
pub const ENV_ETC_KEYBOARD: &str = "NFUA_KEYBINDER_ETC_KEYBOARD";
const ETC_KEYBOARD_PATH: &str = "/etc/default/keyboard";

#[repr(C)]
struct XkbRuleNames {
    rules: *const libc::c_char,
    model: *const libc::c_char,
    layout: *const libc::c_char,
    variant: *const libc::c_char,
    options: *const libc::c_char,
}

struct XkbLib {
    _handle: *mut libc::c_void,
    context_new: unsafe extern "C" fn(libc::c_int) -> *mut libc::c_void,
    context_unref: unsafe extern "C" fn(*mut libc::c_void),
    keymap_new_from_names:
        unsafe extern "C" fn(*mut libc::c_void, *const XkbRuleNames, libc::c_int) -> *mut libc::c_void,
    keymap_unref: unsafe extern "C" fn(*mut libc::c_void),
    keymap_min_keycode: unsafe extern "C" fn(*mut libc::c_void) -> u32,
    keymap_max_keycode: unsafe extern "C" fn(*mut libc::c_void) -> u32,
    keymap_key_get_name: unsafe extern "C" fn(*mut libc::c_void, u32) -> *const libc::c_char,
    keymap_num_layouts_for_key: unsafe extern "C" fn(*mut libc::c_void, u32) -> u32,
    keymap_num_levels_for_key: unsafe extern "C" fn(*mut libc::c_void, u32, u32) -> u32,
    keymap_key_get_syms_by_level:
        unsafe extern "C" fn(*mut libc::c_void, u32, u32, u32, *mut *const u32) -> libc::c_int,
    keymap_num_layouts: unsafe extern "C" fn(*mut libc::c_void) -> u32,
    keymap_layout_get_name: unsafe extern "C" fn(*mut libc::c_void, u32) -> *const libc::c_char,
    keysym_get_name: unsafe extern "C" fn(u32, *mut libc::c_char, libc::size_t) -> libc::c_int,
    keysym_to_utf8: unsafe extern "C" fn(u32, *mut libc::c_char, libc::size_t) -> libc::c_int,
    keysym_from_name: unsafe extern "C" fn(*const libc::c_char, libc::c_int) -> u32,
}

unsafe impl Send for XkbLib {}
unsafe impl Sync for XkbLib {}

impl XkbLib {
    fn open() -> Option<Self> {
        unsafe {
            let h = libc::dlopen(c"libxkbcommon.so.0".as_ptr(), libc::RTLD_LAZY);
            if h.is_null() {
                return None;
            }
            macro_rules! sym {
                ($name:literal, $ty:ty) => {{
                    let p = libc::dlsym(h, $name.as_ptr());
                    if p.is_null() {
                        libc::dlclose(h);
                        return None;
                    }
                    std::mem::transmute::<*mut libc::c_void, $ty>(p)
                }};
            }
            Some(Self {
                _handle: h,
                context_new: sym!(
                    c"xkb_context_new",
                    unsafe extern "C" fn(libc::c_int) -> *mut libc::c_void
                ),
                context_unref: sym!(
                    c"xkb_context_unref",
                    unsafe extern "C" fn(*mut libc::c_void)
                ),
                keymap_new_from_names: sym!(
                    c"xkb_keymap_new_from_names",
                    unsafe extern "C" fn(
                        *mut libc::c_void,
                        *const XkbRuleNames,
                        libc::c_int,
                    ) -> *mut libc::c_void
                ),
                keymap_unref: sym!(
                    c"xkb_keymap_unref",
                    unsafe extern "C" fn(*mut libc::c_void)
                ),
                keymap_min_keycode: sym!(
                    c"xkb_keymap_min_keycode",
                    unsafe extern "C" fn(*mut libc::c_void) -> u32
                ),
                keymap_max_keycode: sym!(
                    c"xkb_keymap_max_keycode",
                    unsafe extern "C" fn(*mut libc::c_void) -> u32
                ),
                keymap_key_get_name: sym!(
                    c"xkb_keymap_key_get_name",
                    unsafe extern "C" fn(*mut libc::c_void, u32) -> *const libc::c_char
                ),
                keymap_num_layouts_for_key: sym!(
                    c"xkb_keymap_num_layouts_for_key",
                    unsafe extern "C" fn(*mut libc::c_void, u32) -> u32
                ),
                keymap_num_levels_for_key: sym!(
                    c"xkb_keymap_num_levels_for_key",
                    unsafe extern "C" fn(*mut libc::c_void, u32, u32) -> u32
                ),
                keymap_key_get_syms_by_level: sym!(
                    c"xkb_keymap_key_get_syms_by_level",
                    unsafe extern "C" fn(
                        *mut libc::c_void,
                        u32,
                        u32,
                        u32,
                        *mut *const u32,
                    ) -> libc::c_int
                ),
                keymap_num_layouts: sym!(
                    c"xkb_keymap_num_layouts",
                    unsafe extern "C" fn(*mut libc::c_void) -> u32
                ),
                keymap_layout_get_name: sym!(
                    c"xkb_keymap_layout_get_name",
                    unsafe extern "C" fn(*mut libc::c_void, u32) -> *const libc::c_char
                ),
                keysym_get_name: sym!(
                    c"xkb_keysym_get_name",
                    unsafe extern "C" fn(u32, *mut libc::c_char, libc::size_t) -> libc::c_int
                ),
                keysym_to_utf8: sym!(
                    c"xkb_keysym_to_utf8",
                    unsafe extern "C" fn(u32, *mut libc::c_char, libc::size_t) -> libc::c_int
                ),
                keysym_from_name: sym!(
                    c"xkb_keysym_from_name",
                    unsafe extern "C" fn(*const libc::c_char, libc::c_int) -> u32
                ),
            })
        }
    }
}

fn lib() -> Option<&'static XkbLib> {
    static LIB: OnceLock<Option<XkbLib>> = OnceLock::new();
    LIB.get_or_init(XkbLib::open).as_ref()
}

pub fn keysym_value(name: &str) -> u32 {
    let Some(l) = lib() else {
        return 0;
    };
    let Ok(cs) = CString::new(name) else {
        return 0;
    };
    unsafe {
        let v = (l.keysym_from_name)(cs.as_ptr(), 0);
        if v != 0 {
            v
        } else {
            (l.keysym_from_name)(cs.as_ptr(), 1)
        }
    }
}

pub fn keysym_name(sym: u32) -> Option<String> {
    let l = lib()?;
    let mut buf = [0i8; 64];
    unsafe {
        let n = (l.keysym_get_name)(sym, buf.as_mut_ptr(), buf.len());
        if n <= 0 {
            return None;
        }
        let s = CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned();
        if s.is_empty() || s == "NoSymbol" {
            None
        } else {
            Some(s)
        }
    }
}

fn sym_char(l: &XkbLib, sym: u32, sname: Option<&str>) -> String {
    let mut buf = [0i8; 16];
    unsafe {
        let n = (l.keysym_to_utf8)(sym, buf.as_mut_ptr(), buf.len());
        if n > 0 {
            let s = CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned();
            if !s.is_empty() && s.chars().all(|c| !c.is_control() && !c.is_whitespace()) {
                return s;
            }
        }
    }
    if let Some(nm) = sname {
        if let Some(glyph) = dead_keysym_glyph(nm) {
            return glyph.to_string();
        }
    }
    String::new()
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Spec {
    pub rules: String,
    pub model: String,
    pub layout: String,
    pub variant: String,
    pub options: String,
    pub origin: String,
}

impl Default for Spec {
    fn default() -> Self {
        Self {
            rules: "evdev".into(),
            model: "pc105".into(),
            layout: "us".into(),
            variant: String::new(),
            options: String::new(),
            origin: "default".into(),
        }
    }
}

impl Spec {
    pub fn new(
        rules: Option<&str>,
        model: Option<&str>,
        layout: Option<&str>,
        variant: Option<&str>,
        options: Option<&str>,
    ) -> Self {
        let raw_layouts: Vec<&str> = layout.unwrap_or("").split(',').collect();
        let raw_variants: Vec<&str> = variant.unwrap_or("").split(',').collect();
        let (clean_l, clean_v) = sanitize_layout_pairs(&raw_layouts, &raw_variants);
        let joined_v = if clean_v.iter().all(|v| v.is_empty()) {
            String::new()
        } else {
            clean_v.join(",")
        };
        Self {
            rules: rules.filter(|s| !s.is_empty()).unwrap_or("evdev").into(),
            model: model.filter(|s| !s.is_empty()).unwrap_or("pc105").into(),
            layout: clean_l.join(","),
            variant: joined_v,
            options: options.unwrap_or("").trim().into(),
            origin: "default".into(),
        }
    }

    pub fn layouts(&self) -> Vec<String> {
        let out: Vec<String> = self
            .layout
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        if out.is_empty() {
            vec!["us".into()]
        } else {
            out
        }
    }

    pub fn variants(&self) -> Vec<String> {
        let layouts = self.layouts();
        let mut out: Vec<String> = self
            .variant
            .split(',')
            .map(|s| s.trim().to_string())
            .collect();
        out.resize(layouts.len(), String::new());
        out
    }

    pub fn layout_pairs(&self) -> Vec<(String, String)> {
        self.layouts().into_iter().zip(self.variants()).collect()
    }

    pub fn badges(&self) -> Vec<String> {
        self.layouts()
            .iter()
            .map(|c| layouts::layout_badge(c))
            .collect()
    }

    pub fn option_list(&self) -> Vec<String> {
        self.options
            .split(',')
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect()
    }

    pub fn with_options(&self, opts: &[&str]) -> Self {
        let mut s = self.clone();
        s.options = opts.join(",");
        s
    }

    pub fn as_json(&self) -> Value {
        json!({
            "rules": self.rules,
            "model": self.model,
            "layout": self.layout,
            "variant": self.variant,
            "options": self.option_list(),
            "badges": self.badges(),
            "origin": self.origin,
        })
    }

    fn cache_key(&self) -> (String, String, String, String, String) {
        (
            self.rules.clone(),
            self.model.clone(),
            self.layout.clone(),
            self.variant.clone(),
            self.options.clone(),
        )
    }
}

pub fn parse_query(text: &str) -> Spec {
    let mut d: HashMap<String, String> = HashMap::new();
    for line in text.lines() {
        if let Some((k, v)) = line.split_once(':') {
            d.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    Spec::new(
        d.get("rules").map(String::as_str),
        d.get("model").map(String::as_str),
        d.get("layout").map(String::as_str),
        d.get("variant").map(String::as_str),
        d.get("options").map(String::as_str),
    )
}

pub fn parse_env(text: &str) -> Spec {
    let mut d: HashMap<String, String> = HashMap::new();
    for part in text.split(';') {
        if let Some((k, v)) = part.split_once('=') {
            d.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    Spec::new(
        d.get("rules").map(String::as_str),
        d.get("model").map(String::as_str),
        d.get("layout").map(String::as_str),
        d.get("variant").map(String::as_str),
        d.get("options").map(String::as_str),
    )
}

/// Parse X11 `_XKB_RULES_NAMES` root window property bytes (5 NUL-terminated parts).
pub fn parse_rules_names_bytes(bytes: &[u8]) -> Option<Spec> {
    let parts: Vec<String> = bytes
        .split(|&b| b == 0)
        .map(|s| String::from_utf8_lossy(s).trim().to_string())
        .collect();
    let layout = parts.get(2).map(String::as_str).unwrap_or("").trim();
    if layout.split(',').all(|s| s.trim().is_empty()) {
        return None;
    }
    let mut s = Spec::new(
        parts.first().map(String::as_str),
        parts.get(1).map(String::as_str),
        Some(layout),
        parts.get(3).map(String::as_str),
        parts.get(4).map(String::as_str),
    );
    s.origin = "display".into();
    Some(s)
}

/// Parse `~/.config/nfua/session/keyboard.json`.
pub fn parse_keyboard_json(text: &str) -> Option<Spec> {
    let v: Value = serde_json::from_str(text).ok()?;
    let layouts: Vec<String> = v
        .get("layouts")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if layouts.is_empty() {
        return None;
    }
    let variants: Vec<String> = v
        .get("variants")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|x| x.as_str().unwrap_or("").trim().to_string())
                .collect()
        })
        .unwrap_or_default();
    let model = v.get("model").and_then(Value::as_str).unwrap_or("");
    let opts: Vec<String> = v
        .get("options")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let mut s = Spec::new(
        None,
        (!model.trim().is_empty()).then_some(model),
        Some(&layouts.join(",")),
        (!variants.is_empty()).then_some(variants.join(",")).as_deref(),
        (!opts.is_empty()).then_some(opts.join(",")).as_deref(),
    );
    s.origin = "session".into();
    Some(s)
}

/// Parse Xfce `xfce4/xfconf/xfce-perchannel-xml/keyboard-layout.xml`.
pub fn parse_xfce_keyboard_xml(text: &str) -> Option<Spec> {
    let mut props = BTreeMap::new();
    crate::readers::parse_channel_xml_str(text, &mut props);
    let get = |k: &str| props.get(k).map(|v| v.trim().to_string());
    if get("/Default/XkbDisable").is_some_and(|v| v.eq_ignore_ascii_case("true")) {
        return None;
    }
    let layout = get("/Default/XkbLayout").unwrap_or_default();
    if layout.split(',').all(|s| s.trim().is_empty()) {
        return None;
    }
    let variant = get("/Default/XkbVariant");
    let model = get("/Default/XkbModel");
    let mut opts = Vec::new();
    for (k, v) in &props {
        if k.starts_with("/Default/XkbOptions/") {
            for item in v.split(',').map(str::trim).filter(|o| !o.is_empty()) {
                if !opts.iter().any(|x| x == item) {
                    opts.push(item.to_string());
                }
            }
        }
    }
    let opts_str = (!opts.is_empty()).then_some(opts.join(","));
    let mut s = Spec::new(
        None,
        model.as_deref(),
        Some(&layout),
        variant.as_deref(),
        opts_str.as_deref(),
    );
    s.origin = "xfconf".into();
    Some(s)
}

/// Parse `/etc/default/keyboard` (`XKBLAYOUT=...`, `XKBVARIANT=...`, `XKBMODEL=...`, `XKBOPTIONS=...`).
pub fn parse_etc_default_keyboard(text: &str) -> Option<Spec> {
    let mut vals: HashMap<String, String> = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim().trim_matches('"').trim_matches('\'').trim();
        vals.insert(key.to_string(), val.to_string());
    }
    let layout = vals.get("XKBLAYOUT").map(String::as_str).unwrap_or("");
    if layout.split(',').all(|s| s.trim().is_empty()) {
        return None;
    }
    let mut s = Spec::new(
        None,
        vals.get("XKBMODEL").map(String::as_str),
        Some(layout),
        vals.get("XKBVARIANT").map(String::as_str),
        vals.get("XKBOPTIONS").map(String::as_str),
    );
    s.origin = "system".into();
    Some(s)
}

/// Pure multi-source XKB discovery resolver (testable without live X11 or host filesystem).
pub fn query_names_from(
    env_spec: Option<&str>,
    rules_names_bytes: Option<&[u8]>,
    setxkbmap_stdout: Option<&str>,
    keyboard_json: Option<&str>,
    xfce_xml: Option<&str>,
    etc_keyboard: Option<&str>,
) -> Spec {
    if let Some(val) = env_spec.map(str::trim).filter(|s| !s.is_empty()) {
        let mut s = parse_env(val);
        s.origin = "environment".into();
        return s;
    }
    if let Some(bytes) = rules_names_bytes {
        if let Some(s) = parse_rules_names_bytes(bytes) {
            return s;
        }
    }
    if let Some(out) = setxkbmap_stdout {
        if out.contains("layout") {
            let mut s = parse_query(out);
            s.origin = "display".into();
            return s;
        }
    }
    if let Some(js) = keyboard_json {
        if let Some(s) = parse_keyboard_json(js) {
            return s;
        }
    }
    if let Some(xml) = xfce_xml {
        if let Some(s) = parse_xfce_keyboard_xml(xml) {
            return s;
        }
    }
    if let Some(etc) = etc_keyboard {
        if let Some(s) = parse_etc_default_keyboard(etc) {
            return s;
        }
    }
    Spec::default()
}

fn query_x11_rules_names(disp: &str) -> Option<Vec<u8>> {
    let (conn, screen_num) = RustConnection::connect(Some(disp)).ok()?;
    let root: Window = conn.setup().roots.get(screen_num)?.root;
    let atom = conn
        .intern_atom(true, b"_XKB_RULES_NAMES")
        .ok()?
        .reply()
        .ok()?
        .atom;
    if atom == 0 {
        return None;
    }
    let rep = conn
        .get_property(false, root, atom, AtomEnum::STRING, 0, 1024)
        .ok()?
        .reply()
        .ok()?;
    (!rep.value.is_empty()).then_some(rep.value)
}

fn xdg_config_home_dir() -> PathBuf {
    env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/tmp"))
                .join(".config")
        })
}

fn config_home_is_redirected() -> bool {
    let Ok(xdg) = env::var("XDG_CONFIG_HOME") else {
        return false;
    };
    if xdg.is_empty() {
        return false;
    }
    let real_cfg = crate::gate::real_home().join(".config");
    let p1 = fs::canonicalize(&xdg).unwrap_or_else(|_| PathBuf::from(&xdg));
    let p2 = fs::canonicalize(&real_cfg).unwrap_or(real_cfg);
    p1 != p2
}

pub fn query_names(display: Option<&str>) -> Spec {
    if let Ok(env_val) = env::var(ENV_SPEC) {
        if !env_val.trim().is_empty() {
            let mut s = parse_env(&env_val);
            s.origin = "environment".into();
            return s;
        }
    }
    let disp = display
        .map(String::from)
        .or_else(|| env::var("DISPLAY").ok())
        .filter(|s| !s.is_empty());
    let rules_bytes = disp.as_deref().and_then(query_x11_rules_names);
    if let Some(ref bytes) = rules_bytes {
        if let Some(s) = parse_rules_names_bytes(bytes) {
            return s;
        }
    }
    let setxkbmap_out = disp.as_deref().and_then(|d| {
        crate::xkbapply::run_cmd("setxkbmap", &["-display".into(), d.into(), "-query".into()], None)
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    });
    if let Some(ref out) = setxkbmap_out {
        if out.contains("layout") {
            let mut s = parse_query(out);
            s.origin = "display".into();
            return s;
        }
    }

    let cfg_home = xdg_config_home_dir();
    let kbd_json = fs::read_to_string(cfg_home.join("nfua/session/keyboard.json")).ok();
    let xfce_xml =
        fs::read_to_string(cfg_home.join("xfce4/xfconf/xfce-perchannel-xml/keyboard-layout.xml"))
            .ok();
    let etc_kbd = if let Some(over) = env::var_os(ENV_ETC_KEYBOARD).filter(|v| !v.is_empty()) {
        fs::read_to_string(over).ok()
    } else if !config_home_is_redirected() {
        fs::read_to_string(ETC_KEYBOARD_PATH).ok()
    } else {
        None
    };

    query_names_from(
        None,
        rules_bytes.as_deref(),
        setxkbmap_out.as_deref(),
        kbd_json.as_deref(),
        xfce_xml.as_deref(),
        etc_kbd.as_deref(),
    )
}

#[derive(Debug, Clone, Copy)]
struct XkbGetStateReplyRaw {
    group: u8,
}

impl TryParse for XkbGetStateReplyRaw {
    fn try_parse(value: &[u8]) -> Result<(Self, &[u8]), ParseError> {
        if value.len() < 32 {
            return Err(ParseError::InsufficientData);
        }
        Ok((
            Self {
                group: value[12] & 0x03,
            },
            &value[32..],
        ))
    }
}

struct XkbUseExtensionReplyRaw {
    supported: bool,
}

impl TryParse for XkbUseExtensionReplyRaw {
    fn try_parse(value: &[u8]) -> Result<(Self, &[u8]), ParseError> {
        if value.len() < 32 {
            return Err(ParseError::InsufficientData);
        }
        Ok((Self { supported: value[1] != 0 }, &value[32..]))
    }
}

/// Reusable live XKB group reader (`XkbUseExtension` once, `XkbGetState` per poll).
#[derive(Debug, Clone, Copy)]
pub struct XkbGroupReader {
    major_opcode: u8,
}

impl XkbGroupReader {
    pub fn new(conn: &RustConnection) -> Option<Self> {
        let ext = conn.query_extension(b"XKEYBOARD").ok()?.reply().ok()?;
        if !ext.present {
            return None;
        }
        let op = ext.major_opcode;
        let use_ext: [u8; 8] = [op, 0, 2, 0, 1, 0, 0, 0];
        let use_rep = conn
            .send_request_with_reply::<XkbUseExtensionReplyRaw>(&[IoSlice::new(&use_ext)], Vec::new())
            .ok()?
            .reply()
            .ok()?;
        if !use_rep.supported {
            return None;
        }
        Some(Self { major_opcode: op })
    }

    pub fn current_group(self, conn: &RustConnection) -> Option<usize> {
        let dev = 0x0100u16.to_ne_bytes(); // UseCoreKbd
        let get_state: [u8; 8] = [self.major_opcode, 4, 2, 0, dev[0], dev[1], 0, 0];
        let rep = conn
            .send_request_with_reply::<XkbGetStateReplyRaw>(&[IoSlice::new(&get_state)], Vec::new())
            .ok()?
            .reply()
            .ok()?;
        Some(usize::from(rep.group))
    }
}

/// Query the currently locked XKB group index (`0..=3`) on an active X11 connection.
/// Returns `None` if the XKEYBOARD extension is unavailable.
pub fn query_live_group(conn: &RustConnection) -> Option<usize> {
    XkbGroupReader::new(conn)?.current_group(conn)
}

pub type KeyLevels = Vec<Vec<(Option<String>, String)>>;

#[derive(Debug, Clone)]
pub struct Keymap {
    pub keys: BTreeMap<String, KeyLevels>,
    pub codes: HashMap<String, u32>,
    pub layout_names: Vec<String>,
    pub layout_codes: Vec<String>,
    sym_index: HashMap<u32, Vec<(usize, usize, String)>>,
}

impl Keymap {
    pub fn compile(spec: &Spec) -> Result<Self, String> {
        let Some(l) = lib() else {
            return Err("libxkbcommon.so.0 not available".into());
        };
        let layout_codes = spec.layouts();
        let compile_layout_str: String = layout_codes
            .iter()
            .map(|c| xkb_compile_alias(c))
            .collect::<Vec<_>>()
            .join(",");
        let c_rules = CString::new(spec.rules.as_str()).map_err(|e| e.to_string())?;
        let c_model = CString::new(spec.model.as_str()).map_err(|e| e.to_string())?;
        let c_layout = CString::new(compile_layout_str.as_str()).map_err(|e| e.to_string())?;
        let c_variant = CString::new(spec.variant.as_str()).map_err(|e| e.to_string())?;
        let c_options = CString::new(spec.options.as_str()).map_err(|e| e.to_string())?;

        let mut keys: BTreeMap<String, KeyLevels> = BTreeMap::new();
        let mut codes: HashMap<String, u32> = HashMap::new();
        let mut layout_names: Vec<String> = Vec::new();

        unsafe {
            let ctx = (l.context_new)(0);
            if ctx.is_null() {
                return Err("xkbcommon: no context".into());
            }
            let rn = XkbRuleNames {
                rules: c_rules.as_ptr(),
                model: c_model.as_ptr(),
                layout: c_layout.as_ptr(),
                variant: c_variant.as_ptr(),
                options: c_options.as_ptr(),
            };
            let km = (l.keymap_new_from_names)(ctx, &rn, 0);
            if km.is_null() {
                (l.context_unref)(ctx);
                return Err(format!("xkbcommon could not compile {:?}", spec.as_json()));
            }
            let num_layouts = (l.keymap_num_layouts)(km);
            for i in 0..num_layouts {
                let p = (l.keymap_layout_get_name)(km, i);
                let nm = if p.is_null() {
                    String::new()
                } else {
                    CStr::from_ptr(p).to_string_lossy().into_owned()
                };
                layout_names.push(nm);
            }
            let min_kc = (l.keymap_min_keycode)(km);
            let max_kc = (l.keymap_max_keycode)(km);
            for kc in min_kc..=max_kc {
                let p_name = (l.keymap_key_get_name)(km, kc);
                if p_name.is_null() {
                    continue;
                }
                let key_name = CStr::from_ptr(p_name).to_string_lossy().into_owned();
                let n_groups = (l.keymap_num_layouts_for_key)(km, kc);
                let mut groups = Vec::with_capacity(n_groups as usize);
                let mut any_sym = false;
                for g in 0..n_groups {
                    let n_lv = (l.keymap_num_levels_for_key)(km, kc, g).min(4);
                    let mut levels = Vec::with_capacity(n_lv as usize);
                    for lv in 0..n_lv {
                        let mut syms_ptr: *const u32 = std::ptr::null();
                        let count =
                            (l.keymap_key_get_syms_by_level)(km, kc, g, lv, &mut syms_ptr);
                        if count > 0 && !syms_ptr.is_null() {
                            let sym = *syms_ptr;
                            let sname = keysym_name(sym);
                            let ch = sym_char(l, sym, sname.as_deref());
                            if sname.is_some() {
                                any_sym = true;
                            }
                            levels.push((sname, ch));
                        } else {
                            levels.push((None, String::new()));
                        }
                    }
                    groups.push(levels);
                }
                if any_sym {
                    keys.insert(key_name.clone(), groups);
                    codes.insert(key_name, kc);
                }
            }
            (l.keymap_unref)(km);
            (l.context_unref)(ctx);
        }

        let mut sym_index: HashMap<u32, Vec<(usize, usize, String)>> = HashMap::new();
        for (key, groups) in &keys {
            for (g, levels) in groups.iter().enumerate() {
                for (lv, (sym, _)) in levels.iter().enumerate() {
                    if let Some(sname) = sym {
                        let v = keysym_value(sname);
                        if v != 0 {
                            sym_index.entry(v).or_default().push((g, lv, key.clone()));
                        }
                    }
                }
            }
        }
        for list in sym_index.values_mut() {
            list.sort();
        }

        Ok(Self {
            keys,
            codes,
            layout_names,
            layout_codes,
            sym_index,
        })
    }

    pub fn sym(&self, key: &str, group: usize, level: usize) -> Option<&str> {
        let groups = self.keys.get(key)?;
        let g = groups.get(group).or_else(|| groups.first())?;
        g.get(level).and_then(|(s, _)| s.as_deref())
    }

    pub fn exact_sym(&self, key: &str, group: usize, level: usize) -> Option<&str> {
        let groups = self.keys.get(key)?;
        let g = groups.get(group)?;
        g.get(level).and_then(|(s, _)| s.as_deref())
    }

    pub fn char_at(&self, key: &str, group: usize, level: usize) -> &str {
        let Some(groups) = self.keys.get(key) else {
            return "";
        };
        let Some(g) = groups.get(group).or_else(|| groups.first()) else {
            return "";
        };
        g.get(level).map(|(_, c)| c.as_str()).unwrap_or("")
    }

    pub fn exact_char_at(&self, key: &str, group: usize, level: usize) -> &str {
        let Some(groups) = self.keys.get(key) else {
            return "";
        };
        let Some(g) = groups.get(group) else {
            return "";
        };
        g.get(level).map(|(_, c)| c.as_str()).unwrap_or("")
    }

    /// Physical keys that give `keysym`: group 0 level 0 first, then level 1, then other groups.
    pub fn find(&self, keysym: &str) -> Vec<String> {
        let v = keysym_value(keysym);
        let mut cands = self.sym_index.get(&v).cloned().unwrap_or_default();
        if cands.is_empty() && keysym.len() == 1 {
            if let Some(ch) = keysym.chars().next() {
                if ch.is_alphabetic() {
                    let swapped: String = if ch.is_lowercase() {
                        ch.to_uppercase().collect()
                    } else {
                        ch.to_lowercase().collect()
                    };
                    let sv = keysym_value(&swapped);
                    cands = self.sym_index.get(&sv).cloned().unwrap_or_default();
                }
            }
        }
        if cands.is_empty() {
            return Vec::new();
        }
        let best = (cands[0].0, cands[0].1);
        let set: BTreeSet<String> = cands
            .into_iter()
            .filter(|(g, lv, _)| (*g, *lv) == best)
            .map(|(_, _, k)| k)
            .collect();
        set.into_iter().collect()
    }
}

pub fn keymap(spec: &Spec) -> Result<Keymap, String> {
    type KeymapCacheKey = (String, String, String, String, String);
    static CACHE: OnceLock<Mutex<HashMap<KeymapCacheKey, Keymap>>> =
        OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let key = spec.cache_key();
    if let Ok(guard) = cache.lock() {
        if let Some(hit) = guard.get(&key) {
            return Ok(hit.clone());
        }
    }
    let km = Keymap::compile(spec)?;
    if let Ok(mut guard) = cache.lock() {
        guard.insert(key, km.clone());
    }
    Ok(km)
}

/// `{option: text}` from `/usr/share/X11/xkb/rules/<rules>.lst`.
pub fn option_descriptions(rules: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut groups = HashMap::new();
    let path = Path::new(RULES_DIR).join(format!("{rules}.lst"));
    let Ok(raw) = fs::read_to_string(path) else {
        return out;
    };
    let mut section = String::new();
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix('!') {
            section = rest.trim().to_string();
            continue;
        }
        if section == "option" {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let mut parts = trimmed.splitn(2, |c: char| c.is_whitespace());
            if let (Some(k), Some(rest)) = (parts.next(), parts.next()) {
                let desc = rest.trim();
                if let Some((grp_key, _)) = k.split_once(':') {
                    let full = if let Some(grp) = groups.get(grp_key) {
                        format!("{grp}: {desc}")
                    } else {
                        desc.to_string()
                    };
                    out.insert(k.to_string(), full);
                } else {
                    groups.insert(k.to_string(), desc.to_string());
                }
            }
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct OptionChange {
    pub option: String,
    pub key: Option<String>,
    pub level: usize,
    pub before: Option<String>,
    pub after: Option<String>,
}

/// Diff base keymap (no options) vs each individual option of `spec`.
pub fn option_changes(spec: &Spec) -> Vec<OptionChange> {
    let Ok(base) = keymap(&spec.with_options(&[])) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for opt in spec.option_list() {
        let Ok(km) = keymap(&spec.with_options(&[opt.as_str()])) else {
            out.push(OptionChange {
                option: opt,
                key: None,
                level: 0,
                before: None,
                after: None,
            });
            continue;
        };
        let mut all_k: BTreeSet<&str> = BTreeSet::new();
        for k in base.keys.keys() {
            all_k.insert(k.as_str());
        }
        for k in km.keys.keys() {
            all_k.insert(k.as_str());
        }
        let mut found = false;
        for key in all_k {
            for lv in 0..2 {
                let b = base.sym(key, 0, lv);
                let a = km.sym(key, 0, lv);
                if b != a {
                    out.push(OptionChange {
                        option: opt.clone(),
                        key: Some(key.to_string()),
                        level: lv,
                        before: b.map(String::from),
                        after: a.map(String::from),
                    });
                    found = true;
                }
            }
        }
        if !found {
            out.push(OptionChange {
                option: opt,
                key: None,
                level: 0,
                before: None,
                after: None,
            });
        }
    }
    out
}
