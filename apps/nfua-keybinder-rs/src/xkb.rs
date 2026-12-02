//! Offline keyboard map compilation via `dlopen("libxkbcommon.so.0")`.
//! 1:1 port of `nfua_keybinder/xkb.py`.

use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::env;
use std::ffi::{CStr, CString};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Mutex, OnceLock};

pub const RULES_DIR: &str = "/usr/share/X11/xkb/rules";
pub const ENV_SPEC: &str = "NFUA_KEYBINDER_XKB";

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
                ($name:literal) => {{
                    let p = libc::dlsym(h, $name.as_ptr());
                    if p.is_null() {
                        libc::dlclose(h);
                        return None;
                    }
                    std::mem::transmute(p)
                }};
            }
            Some(Self {
                _handle: h,
                context_new: sym!(c"xkb_context_new"),
                context_unref: sym!(c"xkb_context_unref"),
                keymap_new_from_names: sym!(c"xkb_keymap_new_from_names"),
                keymap_unref: sym!(c"xkb_keymap_unref"),
                keymap_min_keycode: sym!(c"xkb_keymap_min_keycode"),
                keymap_max_keycode: sym!(c"xkb_keymap_max_keycode"),
                keymap_key_get_name: sym!(c"xkb_keymap_key_get_name"),
                keymap_num_layouts_for_key: sym!(c"xkb_keymap_num_layouts_for_key"),
                keymap_num_levels_for_key: sym!(c"xkb_keymap_num_levels_for_key"),
                keymap_key_get_syms_by_level: sym!(c"xkb_keymap_key_get_syms_by_level"),
                keymap_num_layouts: sym!(c"xkb_keymap_num_layouts"),
                keymap_layout_get_name: sym!(c"xkb_keymap_layout_get_name"),
                keysym_get_name: sym!(c"xkb_keysym_get_name"),
                keysym_to_utf8: sym!(c"xkb_keysym_to_utf8"),
                keysym_from_name: sym!(c"xkb_keysym_from_name"),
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

fn sym_char(l: &XkbLib, sym: u32) -> String {
    let mut buf = [0i8; 16];
    unsafe {
        let n = (l.keysym_to_utf8)(sym, buf.as_mut_ptr(), buf.len());
        if n <= 0 {
            return String::new();
        }
        let s = CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned();
        if !s.is_empty() && s.chars().all(|c| !c.is_control() && !c.is_whitespace()) {
            s
        } else {
            String::new()
        }
    }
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
        Self {
            rules: rules.filter(|s| !s.is_empty()).unwrap_or("evdev").into(),
            model: model.filter(|s| !s.is_empty()).unwrap_or("pc105").into(),
            layout: layout.filter(|s| !s.is_empty()).unwrap_or("us").into(),
            variant: variant.unwrap_or("").into(),
            options: options.unwrap_or("").into(),
            origin: "default".into(),
        }
    }

    pub fn layouts(&self) -> Vec<String> {
        self.layout.split(',').map(String::from).collect()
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

pub fn query_names(display: Option<&str>) -> Spec {
    if let Ok(env_val) = env::var(ENV_SPEC) {
        if !env_val.is_empty() {
            let mut s = parse_env(&env_val);
            s.origin = "environment".into();
            return s;
        }
    }
    let disp = display
        .map(String::from)
        .or_else(|| env::var("DISPLAY").ok().filter(|s| !s.is_empty()));
    if let Some(d) = disp {
        if let Ok(out) = Command::new("setxkbmap")
            .args(["-display", &d, "-query"])
            .output()
        {
            if out.status.success() {
                let stdout = String::from_utf8_lossy(&out.stdout);
                if stdout.contains("layout") {
                    let mut s = parse_query(&stdout);
                    s.origin = "display".into();
                    return s;
                }
            }
        }
    }
    Spec::default()
}

pub type KeyLevels = Vec<Vec<(Option<String>, String)>>;

#[derive(Debug, Clone)]
pub struct Keymap {
    pub keys: BTreeMap<String, KeyLevels>,
    pub codes: HashMap<String, u32>,
    pub layout_names: Vec<String>,
    sym_index: HashMap<u32, Vec<(usize, usize, String)>>,
}

impl Keymap {
    pub fn compile(spec: &Spec) -> Result<Self, String> {
        let Some(l) = lib() else {
            return Err("libxkbcommon.so.0 not available".into());
        };
        let c_rules = CString::new(spec.rules.as_str()).map_err(|e| e.to_string())?;
        let c_model = CString::new(spec.model.as_str()).map_err(|e| e.to_string())?;
        let c_layout = CString::new(spec.layout.as_str()).map_err(|e| e.to_string())?;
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
                            let ch = sym_char(l, sym);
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
            sym_index,
        })
    }

    pub fn sym(&self, key: &str, group: usize, level: usize) -> Option<&str> {
        let groups = self.keys.get(key)?;
        let g = groups.get(group).or_else(|| groups.first())?;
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
    static CACHE: OnceLock<Mutex<HashMap<(String, String, String, String, String), Keymap>>> =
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
