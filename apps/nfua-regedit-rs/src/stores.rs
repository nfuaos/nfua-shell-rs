//! Settings stores behind the Registry Editor tree.
//!
//! - `XfconfStore`:    `HKEY_CURRENT_USER\Software\Xfce` (live D-Bus `org.xfce.Xfconf`)
//! - `XfconfDefaults`: `HKEY_LOCAL_MACHINE\SOFTWARE\Xfce` (XDG XML defaults, read-only)
//! - `DconfStore`:     `HKEY_CURRENT_USER\Software\dconf` (`~/.config/dconf/user` GVDB + `ca.desrt.dconf.Writer`)
//! - `DconfSystem`:    `HKEY_LOCAL_MACHINE\SOFTWARE\dconf` (`/etc/dconf/db/*`, read-only)
//! - `AppsStore`:      `HKEY_CURRENT_USER\Software\NFUA` (shell apps via `--status` / `--set`)

use crate::gvdb;
use crate::values::{encode_dconf_changeset, GVal, Val};
use serde_json::Value as JsonValue;
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const XF_NAME: &str = "org.xfce.Xfconf";
const XF_PATH: &str = "/org/xfce/Xfconf";
const XF_IFACE: &str = "org.xfce.Xfconf";

const DC_NAME: &str = "ca.desrt.dconf";
const DC_PATH: &str = "/ca/desrt/dconf/Writer/user";
const DC_IFACE: &str = "ca.desrt.dconf.Writer";

#[derive(Debug, Clone)]
pub struct StoreError(pub String);

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StoreError {}

pub fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

pub fn config_home() -> PathBuf {
    env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".config"))
}

pub fn config_dirs() -> Vec<PathBuf> {
    let raw = env::var("XDG_CONFIG_DIRS").unwrap_or_else(|_| "/etc/xdg".into());
    let dirs: Vec<PathBuf> = raw
        .split(':')
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect();
    if dirs.is_empty() {
        vec![PathBuf::from("/etc/xdg")]
    } else {
        dirs
    }
}

/// In-memory key/value tree built from flat store paths.
#[derive(Debug, Default, Clone)]
pub struct TreeNode {
    pub kids: BTreeMap<String, TreeNode>,
    pub vals: BTreeMap<String, Val>,
}

impl TreeNode {
    pub fn node(&self, sub: &[String]) -> Option<&TreeNode> {
        let mut cur = self;
        for name in sub {
            cur = cur.kids.get(name)?;
        }
        Some(cur)
    }

    pub fn node_mut(&mut self, sub: &[String]) -> &mut TreeNode {
        let mut cur = self;
        for name in sub {
            cur = cur.kids.entry(name.clone()).or_default();
        }
        cur
    }

    pub fn put(&mut self, parts: &[String], val: Val) {
        if parts.is_empty() {
            return;
        }
        let parent = self.node_mut(&parts[..parts.len() - 1]);
        parent.vals.insert(parts[parts.len() - 1].clone(), val);
    }

    pub fn sorted_keys(&self, sub: &[String]) -> Vec<String> {
        let Some(n) = self.node(sub) else {
            return Vec::new();
        };
        let mut keys: Vec<String> = n.kids.keys().cloned().collect();
        keys.sort_by_key(|a| a.to_lowercase());
        keys
    }

    pub fn values_at(&self, sub: &[String]) -> BTreeMap<String, Val> {
        self.node(sub).map(|n| n.vals.clone()).unwrap_or_default()
    }
}

fn session_bus() -> Result<zbus::blocking::Connection, StoreError> {
    zbus::blocking::Connection::session()
        .map_err(|e| StoreError(format!("The session bus cannot be reached: {e}")))
}

fn split_prop(prop: &str) -> Vec<String> {
    prop.split('/')
        .filter(|p| !p.is_empty())
        .map(String::from)
        .collect()
}

pub fn check_generic_name(name: &str) -> Option<String> {
    if name.is_empty() || name.contains('/') || name.contains('\\') {
        return Some("A name cannot be empty or contain \"/\" or \"\\\".".into());
    }
    None
}

pub fn check_xfconf_name(name: &str) -> Option<String> {
    let ok = !name.is_empty()
        && name.chars().all(|ch| {
            ch.is_ascii_alphanumeric()
                || matches!(
                    ch,
                    '_' | '-' | ':' | '.' | ',' | '[' | ']' | '{' | '}' | '<' | '>'
                )
        });
    if !ok {
        return Some(
            "xfconf names can only use the letters A-Z and a-z, the digits 0-9 and _ - : . , [ ] { } < > (no spaces)."
                .into(),
        );
    }
    None
}

pub fn dconf_writer_ok() -> bool {
    if Path::new("/usr/libexec/dconf-service").exists() {
        return true;
    }
    which_in_path("dconf-service").is_some()
}

fn which_in_path(cmd: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(cmd);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

// ====================================================================== XfconfStore

/// Reading starts the settings daemon when it does not run. The window must not do that by itself
/// (no other part of an NFUA session needs it), so there the store stays asleep until the user opens it.
pub struct XfconfStore {
    pub error: Option<String>,
    tree: Option<TreeNode>,
    may_start: bool,
    asleep: bool,
    running: fn() -> bool,
}

/// Whether somebody owns the daemon's name. Asking does not start it.
fn xfconfd_running() -> bool {
    let Ok(bus) = session_bus() else {
        return false;
    };
    bus.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "NameHasOwner",
        &(XF_NAME,),
    )
    .ok()
    .and_then(|r| r.body().deserialize::<bool>().ok())
    .unwrap_or(false)
}

impl XfconfStore {
    pub fn new() -> Self {
        Self {
            error: None,
            tree: None,
            may_start: true,
            asleep: false,
            running: xfconfd_running,
        }
    }

    pub fn refresh(&mut self) {
        self.tree = None;
        self.error = None;
        self.asleep = false;
    }

    /// Do not start the daemon until [`Self::allow_start`].
    pub fn wait_for_user(&mut self) {
        self.may_start = false;
    }

    /// The user asked for these settings. `true` when they were left out until now.
    pub fn allow_start(&mut self) -> bool {
        self.may_start = true;
        let woke = self.asleep;
        if woke {
            self.refresh();
        }
        woke
    }

    /// Whether the tree shows an expander: without the daemon nobody knows, so there is one.
    pub fn may_have_keys(&mut self) -> bool {
        (self.tree.is_none() || self.asleep) && !(self.running)() || !self.keys(&[]).is_empty()
    }

    #[cfg(test)]
    pub fn set_running(&mut self, running: fn() -> bool) {
        self.running = running;
    }

    fn ensure_loaded(&mut self) -> &TreeNode {
        if self.tree.is_none() {
            self.tree = Some(self.load());
        }
        self.tree.as_ref().unwrap()
    }

    fn load(&mut self) -> TreeNode {
        let mut t = TreeNode::default();
        if !self.may_start && !(self.running)() {
            self.asleep = true;
            self.error = Some("The Xfce settings service is not running; open this key to start it".into());
            return t;
        }
        let bus = match session_bus() {
            Ok(b) => b,
            Err(e) => {
                self.error = Some(e.0);
                return t;
            }
        };
        let chans: Vec<String> = match bus.call_method(
            Some(XF_NAME),
            XF_PATH,
            Some(XF_IFACE),
            "ListChannels",
            &(),
        ) {
            Ok(rep) => match rep.body().deserialize::<Vec<String>>() {
                Ok(c) => c,
                Err(e) => {
                    self.error = Some(format!("xfconf: {e}"));
                    return t;
                }
            },
            Err(e) => {
                let msg = e.to_string();
                self.error = Some(if msg.contains("ServiceUnknown") || msg.contains("was not provided") {
                    "The Xfce settings service (xfconfd) does not answer.".into()
                } else {
                    format!("xfconf: {msg}")
                });
                return t;
            }
        };
        for ch in chans {
            t.node_mut(&[ch.clone()]);
            let rep = match bus.call_method(
                Some(XF_NAME),
                XF_PATH,
                Some(XF_IFACE),
                "GetAllProperties",
                &(ch.as_str(), "/"),
            ) {
                Ok(r) => r,
                Err(e) => {
                    self.error = Some(format!("xfconf: {e}"));
                    continue;
                }
            };
            let props: HashMap<String, zbus::zvariant::OwnedValue> =
                match rep.body().deserialize() {
                    Ok(m) => m,
                    Err(e) => {
                        self.error = Some(format!("xfconf: {e}"));
                        continue;
                    }
                };
            for (prop_path, ov) in props {
                let mut parts = vec![ch.clone()];
                parts.extend(split_prop(&prop_path));
                if parts.len() > 1 {
                    let zv: zbus::zvariant::Value<'_> = ov.into();
                    if let Ok(gval) = GVal::from_zvariant(&zv) {
                        t.put(&parts, Val::of_gval(gval));
                    }
                }
            }
        }
        t
    }

    pub fn keys(&mut self, sub: &[String]) -> Vec<String> {
        self.ensure_loaded().sorted_keys(sub)
    }

    pub fn values(&mut self, sub: &[String]) -> BTreeMap<String, Val> {
        self.ensure_loaded().values_at(sub)
    }

    pub fn has_key(&mut self, sub: &[String]) -> bool {
        self.ensure_loaded().node(sub).is_some()
    }

    #[allow(dead_code)]
    pub fn get(&mut self, sub: &[String], name: &str) -> Option<Val> {
        self.values(sub).remove(name)
    }

    fn prop(sub: &[String], name: &str) -> Result<(String, String), StoreError> {
        if sub.is_empty() {
            return Err(StoreError(
                "Values cannot be stored directly under Xfce: open a channel key first.".into(),
            ));
        }
        let ch = sub[0].clone();
        let mut segs: Vec<&str> = sub[1..].iter().map(String::as_str).collect();
        segs.push(name);
        Ok((ch, format!("/{}", segs.join("/"))))
    }

    pub fn set(&mut self, sub: &[String], name: &str, val: &Val) -> Result<(), StoreError> {
        let gval = match val {
            Val::Json(_) => return Err(StoreError("xfconf cannot store a JSON value.".into())),
            Val::GVariant(g) => g,
        };
        if let Some(why) = check_xfconf_name(name) {
            return Err(StoreError(why));
        }
        let (ch, prop) = Self::prop(sub, name)?;
        // xfconf keeps arrays as `av` (array of variants).
        let to_send = match gval {
            GVal::Array { elem_sig, items } if elem_sig != "v" => GVal::Array {
                elem_sig: "v".into(),
                items: items
                    .iter()
                    .map(|it| GVal::Variant(Box::new(it.clone())))
                    .collect(),
            },
            other => other.clone(),
        };
        let ov = to_send
            .to_owned_zvariant()
            .map_err(|e| StoreError(format!("xfconf: {e}")))?;
        let bus = session_bus()?;
        bus.call_method(
            Some(XF_NAME),
            XF_PATH,
            Some(XF_IFACE),
            "SetProperty",
            &(ch.as_str(), prop.as_str(), ov),
        )
        .map_err(|e| StoreError(format!("xfconf: {e}")))?;
        self.tree = None;
        Ok(())
    }

    pub fn delete(&mut self, sub: &[String], name: &str) -> Result<(), StoreError> {
        let (ch, prop) = Self::prop(sub, name)?;
        let bus = session_bus()?;
        if let Err(e) = bus.call_method(
            Some(XF_NAME),
            XF_PATH,
            Some(XF_IFACE),
            "ResetProperty",
            &(ch.as_str(), prop.as_str(), false),
        ) {
            let msg = e.to_string();
            if !msg.contains("PropertyNotFound") {
                return Err(StoreError(format!("xfconf: {msg}")));
            }
        }
        self.tree = None;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn read_one(&self, sub: &[String], name: &str) -> Option<Val> {
        let (ch, prop) = Self::prop(sub, name).ok()?;
        let bus = session_bus().ok()?;
        let rep = bus
            .call_method(
                Some(XF_NAME),
                XF_PATH,
                Some(XF_IFACE),
                "GetProperty",
                &(ch.as_str(), prop.as_str()),
            )
            .ok()?;
        let ov: zbus::zvariant::OwnedValue = rep.body().deserialize().ok()?;
        let zv: zbus::zvariant::Value<'_> = ov.into();
        GVal::from_zvariant(&zv).ok().map(Val::of_gval)
    }
}

// ====================================================================== XfconfDefaults (XML, HKLM)

pub struct XfconfDefaults {
    pub error: Option<String>,
    pub why_readonly: String,
    tree: Option<TreeNode>,
}

impl XfconfDefaults {
    pub fn new() -> Self {
        let dirs: Vec<String> = config_dirs()
            .into_iter()
            .map(|d| {
                d.join("xfce4/xfconf/xfce-perchannel-xml")
                    .display()
                    .to_string()
            })
            .collect();
        let why_readonly = format!(
            "HKEY_LOCAL_MACHINE holds the system-wide defaults from {}: they belong to the installed packages and would need root, which the Registry Editor never uses.",
            dirs.join(", ")
        );
        Self {
            error: None,
            why_readonly,
            tree: None,
        }
    }

    pub fn refresh(&mut self) {
        self.tree = None;
        self.error = None;
    }

    fn ensure_loaded(&mut self) -> &TreeNode {
        if self.tree.is_none() {
            self.tree = Some(self.load());
        }
        self.tree.as_ref().unwrap()
    }

    fn load(&self) -> TreeNode {
        let mut t = TreeNode::default();
        for dir in config_dirs().into_iter().rev() {
            let folder = dir.join("xfce4").join("xfconf").join("xfce-perchannel-xml");
            let Ok(rd) = fs::read_dir(&folder) else {
                continue;
            };
            let mut names: Vec<String> = rd
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.ends_with(".xml"))
                .collect();
            names.sort();
            for fn_name in names {
                let ch = fn_name.trim_end_matches(".xml").to_string();
                t.node_mut(&[ch.clone()]);
                for (parts, val) in parse_xfconf_xml(&folder.join(&fn_name)) {
                    let mut full = vec![ch.clone()];
                    full.extend(parts);
                    t.put(&full, val);
                }
            }
        }
        t
    }

    pub fn keys(&mut self, sub: &[String]) -> Vec<String> {
        self.ensure_loaded().sorted_keys(sub)
    }

    pub fn values(&mut self, sub: &[String]) -> BTreeMap<String, Val> {
        self.ensure_loaded().values_at(sub)
    }

    pub fn has_key(&mut self, sub: &[String]) -> bool {
        self.ensure_loaded().node(sub).is_some()
    }

    #[allow(dead_code)]
    pub fn get(&mut self, sub: &[String], name: &str) -> Option<Val> {
        self.values(sub).remove(name)
    }
}

fn xml_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(idx) = rest.find('&') {
        out.push_str(&rest[..idx]);
        rest = &rest[idx + 1..];
        if let Some(semi) = rest.find(';') {
            let ent = &rest[..semi];
            match ent {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                num if num.starts_with("#x") || num.starts_with("#X") => {
                    if let Some(c) = u32::from_str_radix(&num[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                    {
                        out.push(c);
                    }
                }
                num if num.starts_with('#') => {
                    if let Some(c) = num[1..].parse::<u32>().ok().and_then(char::from_u32) {
                        out.push(c);
                    }
                }
                other => {
                    out.push('&');
                    out.push_str(other);
                    out.push(';');
                }
            }
            rest = &rest[semi + 1..];
        } else {
            out.push('&');
        }
    }
    out.push_str(rest);
    out
}

fn parse_xml_attrs(tag_body: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let bytes = tag_body.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let kstart = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' && bytes[i] != b'/' {
            i += 1;
        }
        if i == kstart {
            i += 1;
            continue;
        }
        let key = &tag_body[kstart..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let q = bytes[i];
        if q == b'"' || q == b'\'' {
            i += 1;
            let vstart = i;
            while i < bytes.len() && bytes[i] != q {
                i += 1;
            }
            let val = xml_unescape(&tag_body[vstart..i]);
            map.insert(key.to_string(), val);
            if i < bytes.len() {
                i += 1;
            }
        }
    }
    map
}

fn xml_scalar(typ: &str, val: &str) -> Option<GVal> {
    match typ {
        "string" => Some(GVal::Str(val.to_string())),
        "bool" => Some(GVal::Bool(val.trim().eq_ignore_ascii_case("true"))),
        "double" => val.trim().parse::<f64>().ok().map(GVal::Double),
        "int" => val.trim().parse::<i32>().ok().map(GVal::Int32),
        "uint" => val.trim().parse::<u32>().ok().map(GVal::Uint32),
        "int64" => val.trim().parse::<i64>().ok().map(GVal::Int64),
        "uint64" => val.trim().parse::<u64>().ok().map(GVal::Uint64),
        "int16" => val.trim().parse::<i16>().ok().map(GVal::Int16),
        "uint16" => val.trim().parse::<u16>().ok().map(GVal::Uint16),
        "uchar" | "char" => val.trim().parse::<u8>().ok().map(GVal::Byte),
        _ => None,
    }
}

/// Parse one xfconf XML channel file into `[(path_parts, Val)]`.
pub fn parse_xfconf_xml(path: &Path) -> Vec<(Vec<String>, Val)> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut stack: Vec<(String, Option<Vec<GVal>>)> = Vec::new();
    let bytes = raw.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let Some(lt) = raw[i..].find('<') else {
            break;
        };
        i += lt + 1;
        if i >= bytes.len() {
            break;
        }
        // Skip comments and processing instructions / declarations
        if raw[i..].starts_with("!--") {
            if let Some(end) = raw[i + 3..].find("-->") {
                i += 3 + end + 3;
                continue;
            }
            break;
        }
        if bytes[i] == b'?' || bytes[i] == b'!' {
            if let Some(gt) = raw[i..].find('>') {
                i += gt + 1;
                continue;
            }
            break;
        }
        // Find closing '>' respecting quotes
        let tag_start = i;
        let mut quote: Option<u8> = None;
        while i < bytes.len() {
            let b = bytes[i];
            if let Some(q) = quote {
                if b == q {
                    quote = None;
                }
            } else if b == b'"' || b == b'\'' {
                quote = Some(b);
            } else if b == b'>' {
                break;
            }
            i += 1;
        }
        let tag = raw[tag_start..i].trim();
        if i < bytes.len() {
            i += 1;
        }
        if tag.is_empty() {
            continue;
        }
        if let Some(close_name) = tag.strip_prefix('/') {
            if close_name.trim() == "property" {
                if let Some((_name, arr_opt)) = stack.pop() {
                    if let Some(items) = arr_opt {
                        let mut parts: Vec<String> =
                            stack.iter().map(|(n, _)| n.clone()).collect();
                        parts.push(_name);
                        let wrapped = items
                            .into_iter()
                            .map(|x| GVal::Variant(Box::new(x)))
                            .collect();
                        out.push((
                            parts,
                            Val::of_gval(GVal::Array {
                                elem_sig: "v".into(),
                                items: wrapped,
                            }),
                        ));
                    }
                }
            }
            continue;
        }
        let self_closing = tag.ends_with('/');
        let body = tag.trim_end_matches('/').trim();
        let (tag_name, attr_str) = match body.find(|c: char| c.is_ascii_whitespace()) {
            Some(sp) => (&body[..sp], &body[sp..]),
            None => (body, ""),
        };
        if tag_name == "property" {
            let attrs = parse_xml_attrs(attr_str);
            let Some(name) = attrs.get("name").filter(|n| !n.is_empty()) else {
                if !self_closing {
                    stack.push((String::new(), None));
                }
                continue;
            };
            let typ = attrs.get("type").map(String::as_str).unwrap_or("");
            let val_s = attrs.get("value").map(String::as_str).unwrap_or("");
            let mut here: Vec<String> = stack
                .iter()
                .filter(|(n, _)| !n.is_empty())
                .map(|(n, _)| n.clone())
                .collect();
            here.push(name.clone());

            if typ == "array" {
                if self_closing {
                    out.push((
                        here,
                        Val::of_gval(GVal::Array {
                            elem_sig: "v".into(),
                            items: Vec::new(),
                        }),
                    ));
                } else {
                    stack.push((name.clone(), Some(Vec::new())));
                }
            } else {
                if typ != "empty" && !typ.is_empty() {
                    if let Some(gv) = xml_scalar(typ, val_s) {
                        out.push((here, Val::of_gval(gv)));
                    }
                }
                if !self_closing {
                    stack.push((name.clone(), None));
                }
            }
        } else if tag_name == "value" {
            if let Some((_, Some(ref mut arr))) = stack.last_mut() {
                let attrs = parse_xml_attrs(attr_str);
                let typ = attrs.get("type").map(String::as_str).unwrap_or("");
                let val_s = attrs.get("value").map(String::as_str).unwrap_or("");
                if let Some(gv) = xml_scalar(typ, val_s) {
                    arr.push(gv);
                }
            }
        }
    }
    out
}

// ====================================================================== DconfStore

fn dconf_put(t: &mut TreeNode, path: &str, val: Val, prefix: &[String]) {
    let mut parts: Vec<String> = prefix.to_vec();
    parts.extend(split_prop(path));
    if parts.len() > prefix.len() {
        t.put(&parts, val);
    }
}

pub struct DconfStore {
    pub error: Option<String>,
    tree: Option<TreeNode>,
}

impl DconfStore {
    pub fn new() -> Self {
        Self {
            error: None,
            tree: None,
        }
    }

    pub fn db_path(&self) -> PathBuf {
        config_home().join("dconf").join("user")
    }

    pub fn refresh(&mut self) {
        self.tree = None;
        self.error = None;
    }

    fn ensure_loaded(&mut self) -> &TreeNode {
        if self.tree.is_none() {
            self.tree = Some(self.load());
        }
        self.tree.as_ref().unwrap()
    }

    fn load(&mut self) -> TreeNode {
        let mut t = TreeNode::default();
        let db = self.db_path();
        match gvdb::read_gvdb(&db) {
            Ok(map) => {
                for (path, gval) in map {
                    dconf_put(&mut t, &path, Val::of_gval(gval), &[]);
                }
            }
            Err(e) => {
                self.error = Some(format!(
                    "The dconf database {} cannot be read: {}",
                    db.display(),
                    e
                ));
            }
        }
        t
    }

    pub fn keys(&mut self, sub: &[String]) -> Vec<String> {
        self.ensure_loaded().sorted_keys(sub)
    }

    pub fn values(&mut self, sub: &[String]) -> BTreeMap<String, Val> {
        self.ensure_loaded().values_at(sub)
    }

    pub fn has_key(&mut self, sub: &[String]) -> bool {
        self.ensure_loaded().node(sub).is_some()
    }

    #[allow(dead_code)]
    pub fn get(&mut self, sub: &[String], name: &str) -> Option<Val> {
        self.values(sub).remove(name)
    }

    fn dconf_path(sub: &[String], name: &str) -> String {
        let mut segs: Vec<&str> = sub.iter().map(String::as_str).collect();
        segs.push(name);
        format!("/{}", segs.join("/"))
    }

    pub fn set_many(&mut self, ops: &[(Vec<String>, String, Option<Val>)]) -> Result<(), StoreError> {
        let mut changes: HashMap<String, Option<GVal>> = HashMap::new();
        for (sub, name, val) in ops {
            if name.is_empty() || name.contains('/') {
                return Err(StoreError(
                    "A dconf value name cannot be empty or contain \"/\".".into(),
                ));
            }
            let gv = match val {
                None => None,
                Some(Val::Json(_)) => {
                    return Err(StoreError("dconf cannot store a JSON value.".into()))
                }
                Some(Val::GVariant(g)) => Some(g.clone()),
            };
            changes.insert(Self::dconf_path(sub, name), gv);
        }
        if changes.is_empty() {
            return Ok(());
        }
        let blob = encode_dconf_changeset(&changes)
            .map_err(|e| StoreError(format!("dconf encoding failed: {e}")))?;
        let bus = session_bus()?;
        bus.call_method(
            Some(DC_NAME),
            DC_PATH,
            Some(DC_IFACE),
            "Change",
            &(blob.as_slice(),),
        )
        .map_err(|e| StoreError(format!("dconf did not take the change: {e}")))?;
        self.wait_written(&changes, Duration::from_secs(2));
        self.tree = None;
        Ok(())
    }

    fn wait_written(&self, changes: &HashMap<String, Option<GVal>>, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let db = self.db_path();
        while Instant::now() < deadline {
            if let Ok(data) = gvdb::read_gvdb(&db) {
                let all_ok = changes.iter().all(|(p, expected)| match expected {
                    None => !data.contains_key(p),
                    Some(v) => data.get(p) == Some(v),
                });
                if all_ok {
                    return;
                }
            }
            thread::sleep(Duration::from_millis(30));
        }
    }
}

// ====================================================================== DconfSystem (HKLM)

pub struct DconfSystem {
    pub error: Option<String>,
    pub why_readonly: String,
    folder: PathBuf,
    tree: Option<TreeNode>,
}

impl DconfSystem {
    pub fn new() -> Self {
        let folder = env::var("NFUA_REGEDIT_DCONF_SYSTEM")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/etc/dconf/db"));
        Self {
            error: None,
            why_readonly: "HKEY_LOCAL_MACHINE\\SOFTWARE\\dconf shows the system databases in /etc/dconf/db: read-only (root).".into(),
            folder,
            tree: None,
        }
    }

    pub fn refresh(&mut self) {
        self.tree = None;
        self.error = None;
    }

    fn ensure_loaded(&mut self) -> &TreeNode {
        if self.tree.is_none() {
            self.tree = Some(self.load());
        }
        self.tree.as_ref().unwrap()
    }

    fn load(&self) -> TreeNode {
        let mut t = TreeNode::default();
        let Ok(rd) = fs::read_dir(&self.folder) else {
            return t;
        };
        let mut names: Vec<String> = rd
            .flatten()
            .filter(|e| e.path().is_file())
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        names.sort();
        for fn_name in names {
            let p = self.folder.join(&fn_name);
            t.node_mut(&[fn_name.clone()]);
            if let Ok(map) = gvdb::read_gvdb(&p) {
                for (path, gval) in map {
                    dconf_put(&mut t, &path, Val::of_gval(gval), &[fn_name.clone()]);
                }
            }
        }
        t
    }

    pub fn keys(&mut self, sub: &[String]) -> Vec<String> {
        self.ensure_loaded().sorted_keys(sub)
    }

    pub fn values(&mut self, sub: &[String]) -> BTreeMap<String, Val> {
        self.ensure_loaded().values_at(sub)
    }

    pub fn has_key(&mut self, sub: &[String]) -> bool {
        self.ensure_loaded().node(sub).is_some()
    }

    #[allow(dead_code)]
    pub fn get(&mut self, sub: &[String], name: &str) -> Option<Val> {
        self.values(sub).remove(name)
    }
}

// ====================================================================== AppsStore (HKCU\Software\NFUA)

#[derive(Debug, Clone)]
pub struct AppEntry {
    pub id: String,
    pub name: String,
    pub status_argv: Vec<String>,
    pub set_argv: Vec<String>,
    pub top_keys: Option<Vec<String>>,
    pub eq_style: bool,
}

fn top_level_keys_for(id: &str) -> Option<Vec<String>> {
    match id {
        "taskmgr" => Some(
            [
                "themeMode",
                "alwaysOnTop",
                "minimizeOnUse",
                "hideWhenMinimized",
                "trayIcon",
                "keepRunning",
                "appHistory",
                "confirmEndTask",
                "font",
                "textSize",
                "netUnit",
                "updateSpeed",
                "graphSpan",
                "defaultTab",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
        ),
        "actioncenter" => Some(
            [
                "toast_ms",
                "keep_low_urgency",
                "toasts_over_fullscreen",
                "low_urgency_toasts",
                "tray_icon",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
        ),
        _ => None,
    }
}

fn expand_tilde(arg: &str) -> String {
    if let Some(rest) = arg.strip_prefix("~/") {
        home_dir().join(rest).display().to_string()
    } else {
        arg.to_string()
    }
}

fn resolve_argv(argv: &[String], base: &Path) -> Vec<String> {
    let mut out = Vec::with_capacity(argv.len());
    for (i, raw) in argv.iter().enumerate() {
        let mut a = expand_tilde(raw);
        if !a.starts_with('-') && !Path::new(&a).is_absolute() && a.contains('/') {
            a = base.join(&a).display().to_string();
        } else if i == 0 && !Path::new(&a).is_absolute() && !a.contains('/') {
            if let Some(found) = which_in_path(&a) {
                a = found.display().to_string();
            }
        }
        out.push(a);
    }
    out
}

/// Discover `apps.toml` path (test env override first, else standard NFUA locations).
fn find_apps_toml() -> Option<(PathBuf, PathBuf, bool)> {
    if let Ok(p) = env::var("NFUA_REGEDIT_APPS") {
        if !p.is_empty() {
            let base = env::var("NFUA_REGEDIT_APPS_BASE")
                .ok()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(&p).parent().unwrap_or(Path::new(".")).to_path_buf());
            return Some((PathBuf::from(p), base, true));
        }
    }
    let candidates = [
        env::var("NFUA_SHELL_DIR")
            .ok()
            .map(|d| PathBuf::from(d).join("apps.toml")),
        Some(PathBuf::from("/usr/share/nfua/apps.toml")),
        Some(PathBuf::from("/usr/lib/nfua/nfua-shell/apps.toml")),
        Some(home_dir().join(".local/share/nfua/apps.toml")),
    ];
    for cand in candidates.into_iter().flatten() {
        if cand.is_file() {
            let base = cand
                .parent()
                .and_then(Path::parent)
                .unwrap_or(Path::new("/usr/lib/nfua"))
                .to_path_buf();
            return Some((cand, base, false));
        }
    }
    None
}

/// Lightweight parser for `[[app]]` sections of `apps.toml`.
fn parse_apps_toml(text: &str, base: &Path) -> Vec<AppEntry> {
    let mut blocks: Vec<HashMap<String, String>> = Vec::new();
    let mut cur: Option<HashMap<String, String>> = None;
    let mut multiline_key: Option<(String, String)> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if let Some((ref k, ref mut acc)) = multiline_key {
            acc.push(' ');
            acc.push_str(line);
            if line.contains(']') {
                let done_k = k.clone();
                let done_v = acc.clone();
                multiline_key = None;
                if let Some(ref mut map) = cur {
                    map.insert(done_k, done_v);
                }
            }
            continue;
        }
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line == "[[app]]" {
            if let Some(prev) = cur.take() {
                blocks.push(prev);
            }
            cur = Some(HashMap::new());
            continue;
        }
        if line.starts_with('[') {
            if let Some(prev) = cur.take() {
                blocks.push(prev);
            }
            continue;
        }
        if let Some(ref mut map) = cur {
            if let Some((k, v)) = line.split_once('=') {
                let key = k.trim().to_string();
                let val = strip_toml_comment(v.trim());
                if val.starts_with('[') && !val.contains(']') {
                    multiline_key = Some((key, val));
                } else {
                    map.insert(key, val);
                }
            }
        }
    }
    if let Some(prev) = cur.take() {
        blocks.push(prev);
    }

    let mut out = Vec::new();
    for b in blocks {
        let kind = b.get("status_kind").map(|s| parse_toml_string(s)).unwrap_or_default();
        if kind != "json" {
            continue;
        }
        let Some(st_raw) = b.get("status") else {
            continue;
        };
        let st = parse_toml_string_array(st_raw);
        if st.last().map(String::as_str) != Some("--status") {
            continue;
        }
        let id = b.get("id").map(|s| parse_toml_string(s)).unwrap_or_default();
        let name = b
            .get("name")
            .map(|s| parse_toml_string(s))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| id.clone());
        let status_argv = resolve_argv(&st, base);
        let mut set_argv = status_argv[..status_argv.len() - 1].to_vec();
        set_argv.push("--set".into());
        let eq_style = id == "photoviewer";
        let top_keys = top_level_keys_for(&id);
        out.push(AppEntry {
            id,
            name,
            status_argv,
            set_argv,
            top_keys,
            eq_style,
        });
    }
    out
}

fn strip_toml_comment(v: &str) -> String {
    let mut in_str = false;
    let mut quote = '"';
    let mut esc = false;
    for (idx, ch) in v.char_indices() {
        if in_str {
            if esc {
                esc = false;
            } else if ch == '\\' && quote == '"' {
                esc = true;
            } else if ch == quote {
                in_str = false;
            }
        } else if ch == '"' || ch == '\'' {
            in_str = true;
            quote = ch;
        } else if ch == '#' {
            return v[..idx].trim().to_string();
        }
    }
    v.trim().to_string()
}

fn parse_toml_string(raw: &str) -> String {
    let t = raw.trim();
    if t.starts_with('"') && t.ends_with('"') && t.len() >= 2 {
        serde_json::from_str::<String>(t).unwrap_or_else(|_| t[1..t.len() - 1].to_string())
    } else if t.starts_with('\'') && t.ends_with('\'') && t.len() >= 2 {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

fn parse_toml_string_array(raw: &str) -> Vec<String> {
    let t = raw.trim();
    if let Ok(arr) = serde_json::from_str::<Vec<String>>(t) {
        return arr;
    }
    // Fallback for single-quoted or trailing-comma arrays
    let inner = t.trim_start_matches('[').trim_end_matches(']');
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_q: Option<char> = None;
    let mut esc = false;
    for ch in inner.chars() {
        if let Some(q) = in_q {
            if esc {
                cur.push(ch);
                esc = false;
            } else if ch == '\\' && q == '"' {
                esc = true;
            } else if ch == q {
                out.push(std::mem::take(&mut cur));
                in_q = None;
            } else {
                cur.push(ch);
            }
        } else if ch == '"' || ch == '\'' {
            in_q = Some(ch);
        }
    }
    out
}

fn run_cmd_timeout(argv: &[String], timeout: Duration) -> (i32, String, String) {
    if argv.is_empty() {
        return (-1, String::new(), "empty command".into());
    }
    let child = match Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return (-1, String::new(), e.to_string()),
    };
    let (tx, rx) = mpsc::channel();
    let pid = child.id();
    thread::spawn(move || {
        let res = child.wait_with_output();
        let _ = tx.send(res);
    });
    match rx.recv_timeout(timeout) {
        Ok(Ok(out)) => (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ),
        Ok(Err(e)) => (-1, String::new(), e.to_string()),
        Err(_) => {
            // SAFETY: kill the exact spawned child PID on timeout.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGKILL);
            }
            (
                -1,
                String::new(),
                format!("timed out after {} s", timeout.as_secs()),
            )
        }
    }
}

pub fn json_as_set_text(v: &JsonValue) -> String {
    match v {
        JsonValue::Bool(b) => if *b { "true" } else { "false" }.into(),
        JsonValue::Array(_) | JsonValue::Object(_) => serde_json::to_string(v).unwrap_or_default(),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else if let Some(f) = n.as_f64() {
                let s = format!("{f}");
                s.strip_suffix(".0").unwrap_or(&s).to_string()
            } else {
                n.to_string()
            }
        }
        JsonValue::String(s) => s.clone(),
        JsonValue::Null => "null".into(),
    }
}

pub struct AppsStore {
    pub error: Option<String>,
    pub apps: HashMap<String, AppEntry>,
    pub problems: HashMap<String, String>,
    tree: Option<TreeNode>,
}

impl AppsStore {
    pub fn new() -> Self {
        Self {
            error: None,
            apps: HashMap::new(),
            problems: HashMap::new(),
            tree: None,
        }
    }

    pub fn refresh(&mut self) {
        self.tree = None;
        self.error = None;
    }

    fn ensure_loaded(&mut self) -> &TreeNode {
        if self.tree.is_none() {
            self.tree = Some(self.load());
        }
        self.tree.as_ref().unwrap()
    }

    fn load(&mut self) -> TreeNode {
        let mut t = TreeNode::default();
        self.apps.clear();
        self.problems.clear();

        let Some((toml_path, base, _is_test)) = find_apps_toml() else {
            return t;
        };
        let Ok(raw) = fs::read_to_string(&toml_path) else {
            return t;
        };
        let entries = parse_apps_toml(&raw, &base);
        if entries.is_empty() {
            return t;
        }

        let mut handles = Vec::with_capacity(entries.len());
        for a in entries {
            handles.push(thread::spawn(move || {
                let res = run_cmd_timeout(&a.status_argv, Duration::from_secs(6));
                (a, res)
            }));
        }

        let mut collected = Vec::new();
        for h in handles {
            if let Ok(item) = h.join() {
                collected.push(item);
            }
        }
        collected.sort_by(|(a, _), (b, _)| a.name.cmp(&b.name));

        for (a, (rc, out, err)) in collected {
            let parsed = serde_json::from_str::<JsonValue>(&out).ok();
            let Some(JsonValue::Object(obj)) = parsed else {
                let msg = if !err.trim().is_empty() {
                    err.trim().lines().last().unwrap_or("").to_string()
                } else if !out.trim().is_empty() {
                    out.trim().lines().last().unwrap_or("").to_string()
                } else {
                    format!("exit code {rc}")
                };
                self.problems.insert(a.name.clone(), msg);
                continue;
            };
            let settings: serde_json::Map<String, JsonValue> = if let Some(ref top) = a.top_keys {
                let mut m = serde_json::Map::new();
                for k in top {
                    if let Some(v) = obj.get(k) {
                        m.insert(k.clone(), v.clone());
                    }
                }
                m
            } else if a.id == "copydialog" {
                obj
            } else {
                match obj.get("settings") {
                    Some(JsonValue::Object(m)) => m.clone(),
                    _ => continue,
                }
            };
            if settings.is_empty() {
                continue;
            }
            let app_name = a.name.clone();
            self.apps.insert(app_name.clone(), a);
            let node = t.node_mut(&[app_name]);
            for (k, v) in settings {
                node.vals.insert(k, Val::of_json(&v));
            }
        }
        t
    }

    pub fn keys(&mut self, sub: &[String]) -> Vec<String> {
        self.ensure_loaded().sorted_keys(sub)
    }

    pub fn values(&mut self, sub: &[String]) -> BTreeMap<String, Val> {
        self.ensure_loaded().values_at(sub)
    }

    pub fn has_key(&mut self, sub: &[String]) -> bool {
        self.ensure_loaded().node(sub).is_some()
    }

    #[allow(dead_code)]
    pub fn get(&mut self, sub: &[String], name: &str) -> Option<Val> {
        self.values(sub).remove(name)
    }

    pub fn set(&mut self, sub: &[String], name: &str, val: &Val) -> Result<(), StoreError> {
        if sub.len() != 1 {
            return Err(StoreError(
                "Each app's options are values of its own key.".into(),
            ));
        }
        self.ensure_loaded();
        let app_name = &sub[0];
        let Some(a) = self.apps.get(app_name).cloned() else {
            return Err(StoreError(format!(
                "{app_name} is not a shell app with options."
            )));
        };
        if self.get(sub, name).is_none() {
            return Err(StoreError(format!(
                "{app_name} has no option \"{name}\": the apps define their own options; new values cannot be added here."
            )));
        }
        let text = json_as_set_text(&val.json_value());
        let mut argv = a.set_argv.clone();
        if a.eq_style {
            argv.push(format!("{name}={text}"));
        } else {
            argv.push(name.to_string());
            argv.push(text);
        }
        let (rc, out, err) = run_cmd_timeout(&argv, Duration::from_secs(60));
        self.tree = None;
        if rc != 0 {
            let msg = if !err.trim().is_empty() {
                err.trim().lines().last().unwrap_or("").to_string()
            } else if !out.trim().is_empty() {
                out.trim().lines().last().unwrap_or("").to_string()
            } else {
                format!("exit code {rc}")
            };
            return Err(StoreError(format!("{app_name} refused the change: {msg}")));
        }
        Ok(())
    }

    pub fn delete(&mut self, _sub: &[String], _name: &str) -> Result<(), StoreError> {
        Err(StoreError(
            "The shell apps define their own options: they cannot be deleted or renamed here, only changed (through the app's --set)."
                .into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_xfconf_xml_parser() {
        let dir = std::env::temp_dir().join(format!("nfua-regedit-xml-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let p = dir.join("test.xml");
        fs::write(
            &p,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<channel name="test" version="1.0">
  <property name="general" type="empty">
    <property name="theme" type="string" value="NFUA &amp; Classic"/>
    <property name="count" type="int" value="-5"/>
    <property name="flag" type="bool" value="true"/>
    <property name="list" type="array">
      <value type="string" value="one"/>
      <value type="string" value="two"/>
    </property>
  </property>
</channel>"#,
        )
        .unwrap();
        let rows = parse_xfconf_xml(&p);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].0, vec!["general", "theme"]);
        assert_eq!(rows[0].1.data_text(), "NFUA & Classic");
        assert_eq!(rows[1].1.data_text(), "0xfffffffb (-5)");
        assert_eq!(rows[2].1.data_text(), "0x00000001 (1)");
        assert_eq!(rows[3].1.data_text(), "one two");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_xfconf_name_validation() {
        assert!(check_xfconf_name("New_Value_1").is_none());
        assert!(check_xfconf_name("<Super>r").is_none());
        assert!(check_xfconf_name("has space").is_some());
        assert!(check_xfconf_name("").is_some());
    }

    #[test]
    fn test_parse_apps_toml_and_set_text() {
        let toml = r#"
[[app]]
id = "taskbar"
name = "Test Taskbar"
status_kind = "json"
status = ["/usr/bin/python3", "fake.py", "--status"]

[[app]]
id = "photoviewer"
name = "Test Photo Viewer"
status_kind = "json"
status = ["/usr/bin/python3", "pv.py", "--status"]

[[app]]
id = "ignored"
name = "Plain Text App"
status_kind = "text"
status = ["/bin/true", "--status"]
"#;
        let parsed = parse_apps_toml(toml, Path::new("/tmp"));
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "Test Taskbar");
        assert!(!parsed[0].eq_style);
        assert_eq!(parsed[1].name, "Test Photo Viewer");
        assert!(parsed[1].eq_style);

        assert_eq!(json_as_set_text(&serde_json::json!(true)), "true");
        assert_eq!(json_as_set_text(&serde_json::json!(false)), "false");
        assert_eq!(json_as_set_text(&serde_json::json!(42)), "42");
        assert_eq!(json_as_set_text(&serde_json::json!(["x", "y"])), "[\"x\",\"y\"]");
    }
}
