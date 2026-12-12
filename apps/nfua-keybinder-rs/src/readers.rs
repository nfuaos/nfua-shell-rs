//! Readers: collects every key binding of the desktop (xfconf commands + xfwm4, XKB options,
//! own key remaps, raw-key watchers, shell apps.toml expectations) and detects conflicts.
//! 1:1 port of `nfua_keybinder/readers.py`.

use crate::catalog::{self, DesktopProgram};
use crate::combo::{self, Mods};
use crate::keyboard;
use crate::model::{Binding, Conflict, SourceRef, APP, VERSION};
use crate::{names, session_keys, store, xkb};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

pub const CHANNEL: &str = "xfce4-keyboard-shortcuts";
pub const ENV_XFCONF: &str = "NFUA_KEYBINDER_XFCONF";
pub const ENV_APPS_TOML: &str = "NFUA_KEYBINDER_APPS_TOML";

pub fn source_label(id: &str) -> &'static str {
    match id {
        "xfconf-commands" => "Keyboard shortcuts (commands)",
        "xfconf-wm" => "Window manager shortcuts",
        "xkb" => "Keyboard map option",
        "shell" => "Shell app (expected key)",
        "remaps" => "Key Binder key remap",
        _ => "Unknown",
    }
}

pub fn parse_query_output(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in text.lines() {
        if !line.starts_with('/') {
            continue;
        }
        let mut parts = line.splitn(2, |c: char| c.is_whitespace());
        if let Some(p) = parts.next() {
            let v = parts.next().map(|s| s.trim()).unwrap_or("");
            out.insert(p.to_string(), v.to_string());
        }
    }
    out
}

pub fn query_channel(channel: &str) -> Option<BTreeMap<String, String>> {
    if let Some(v) = store::zbus_xf_all(channel) {
        return Some(v);
    }
    if env::var("DBUS_SESSION_BUS_ADDRESS")
        .map(|s| s.is_empty())
        .unwrap_or(true)
    {
        return None;
    }
    let exe = names::which_bin("xfconf-query")?;
    let out = crate::xkbapply::run_cmd(
        &exe.to_string_lossy(),
        &["-c".into(), channel.into(), "-lv".into()],
        None,
    )
    .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(parse_query_output(&String::from_utf8_lossy(&out.stdout)))
}

pub fn channel_files(channel: &str) -> Vec<PathBuf> {
    let rel = PathBuf::from("xfce4")
        .join("xfconf")
        .join("xfce-perchannel-xml")
        .join(format!("{channel}.xml"));
    let sys_dirs: Vec<String> = env::var("XDG_CONFIG_DIRS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/etc/xdg".into())
        .split(':')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    let user = env::var_os("XDG_CONFIG_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/tmp"))
                .join(".config")
        });
    let mut out = Vec::new();
    for d in sys_dirs.into_iter().rev() {
        let p = PathBuf::from(d).join(&rel);
        if p.is_file() {
            out.push(p);
        }
    }
    let up = user.join(&rel);
    if up.is_file() {
        out.push(up);
    }
    out
}

fn xml_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp + 1..];
        if let Some(semi) = rest.find(';') {
            let ent = &rest[..semi];
            let decoded = match ent {
                "lt" => Some('<'),
                "gt" => Some('>'),
                "amp" => Some('&'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                    u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32)
                }
                _ if ent.starts_with('#') => ent[1..].parse::<u32>().ok().and_then(char::from_u32),
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &rest[semi + 1..];
                continue;
            }
        }
        out.push('&');
    }
    out.push_str(rest);
    out
}

fn parse_xml_attrs(tag_body: &str) -> HashMap<String, String> {
    let mut attrs = HashMap::new();
    let bytes = tag_body.as_bytes();
    let mut i = 0usize;
    // skip tag name
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'/' {
        i += 1;
    }
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let k_start = i;
        while i < bytes.len() && bytes[i] != b'=' && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let key = &tag_body[k_start..i];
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
            let v_start = i;
            while i < bytes.len() && bytes[i] != q {
                i += 1;
            }
            let val = xml_unescape(&tag_body[v_start..i]);
            if i < bytes.len() {
                i += 1;
            }
            attrs.insert(key.to_string(), val);
        }
    }
    attrs
}

/// Parse Xfce perchannel XML text into `out` (nodes with `type="empty"` never hide a value).
pub fn parse_channel_xml_str(raw: &str, out: &mut BTreeMap<String, String>) {
    let mut stack: Vec<String> = Vec::new();
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        if raw[i..].starts_with("<!--") {
            if let Some(end) = raw[i + 4..].find("-->") {
                i = i + 4 + end + 3;
                continue;
            } else {
                break;
            }
        }
        if raw[i..].starts_with("<?") || raw[i..].starts_with("<!") {
            if let Some(end) = raw[i..].find('>') {
                i += end + 1;
                continue;
            } else {
                break;
            }
        }
        // Find matching '>' outside quotes
        let mut j = i + 1;
        let mut quote: Option<u8> = None;
        while j < bytes.len() {
            let b = bytes[j];
            if let Some(q) = quote {
                if b == q {
                    quote = None;
                }
            } else if b == b'"' || b == b'\'' {
                quote = Some(b);
            } else if b == b'>' {
                break;
            }
            j += 1;
        }
        if j >= bytes.len() {
            break;
        }
        let inner = raw[i + 1..j].trim();
        i = j + 1;

        if let Some(rest) = inner.strip_prefix('/') {
            let tag = rest.split_whitespace().next().unwrap_or("");
            if tag == "property" {
                stack.pop();
            }
            continue;
        }
        let self_closing = inner.ends_with('/');
        let tag = inner
            .split(|c: char| c.is_ascii_whitespace() || c == '/')
            .next()
            .unwrap_or("");
        if tag == "property" {
            let attrs = parse_xml_attrs(inner);
            if let Some(name) = attrs.get("name") {
                let prefix = stack.last().map(String::as_str).unwrap_or("");
                let full_path = format!("{prefix}/{name}");
                let typ = attrs.get("type").map(String::as_str).unwrap_or("empty");
                if typ != "empty" && typ != "array" {
                    let val = attrs.get("value").cloned().unwrap_or_default();
                    out.insert(full_path.clone(), val);
                }
                if !self_closing {
                    stack.push(full_path);
                }
            } else if !self_closing {
                let prefix = stack.last().cloned().unwrap_or_default();
                stack.push(prefix);
            }
        }
    }
}

/// Merge an xfconf XML channel file into `out` (nodes with `type="empty"` never hide a value).
pub fn parse_channel_xml(path: &Path, out: &mut BTreeMap<String, String>) {
    if let Ok(raw) = fs::read_to_string(path) {
        parse_channel_xml_str(&raw, out);
    }
}

pub fn file_channel(channel: &str) -> (BTreeMap<String, String>, Vec<String>) {
    let mut vals = BTreeMap::new();
    let files = channel_files(channel);
    let mut names = Vec::with_capacity(files.len());
    for f in files {
        parse_channel_xml(&f, &mut vals);
        names.push(f.to_string_lossy().into_owned());
    }
    (vals, names)
}

pub fn read_channel() -> (BTreeMap<String, String>, String, Vec<String>) {
    if session_keys::active() {
        return match session_keys::all() {
            Ok(v) => (v, "nfua-sessiond".into(), vec![session_keys::origin()]),
            Err(e) => (BTreeMap::new(), e, vec![session_keys::origin()]),
        };
    }
    let mode = env::var(ENV_XFCONF)
        .unwrap_or_else(|_| "auto".into())
        .to_ascii_lowercase();
    if mode == "auto" || mode == "query" {
        if let Some(v) = query_channel(CHANNEL) {
            return (v, "xfconf-query".into(), Vec::new());
        }
        if mode == "query" {
            return (BTreeMap::new(), "xfconf-query failed".into(), Vec::new());
        }
    }
    let (vals, files) = file_channel(CHANNEL);
    (vals, "files".into(), files)
}

type GroupBindings = BTreeMap<String, BTreeMap<String, String>>;

fn split_sets(values: &BTreeMap<String, String>, group: &str) -> (GroupBindings, GroupBindings) {
    let mut custom: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut default: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for (path, v) in values {
        let parts: Vec<&str> = path.split('/').collect();
        if parts.len() < 4 || parts[1] != group {
            continue;
        }
        let target = match parts[2] {
            "custom" => &mut custom,
            "default" => &mut default,
            _ => continue,
        };
        let accel = parts[3];
        if parts.len() == 4 {
            if accel == "override" {
                continue;
            }
            target
                .entry(accel.to_string())
                .or_default()
                .insert("value".into(), v.clone());
        } else if parts.len() == 5 {
            target
                .entry(accel.to_string())
                .or_default()
                .insert(parts[4].to_string(), v.clone());
        }
    }
    custom.retain(|_, d| d.contains_key("value"));
    default.retain(|_, d| d.contains_key("value"));
    (custom, default)
}

fn command_binding(
    entry: &BTreeMap<String, String>,
    programs: &[DesktopProgram],
) -> (&'static str, String, Value) {
    let v = entry.get("value").map(String::as_str).unwrap_or("");
    let mut act = serde_json::Map::new();
    act.insert("type".into(), json!("command"));
    act.insert("value".into(), json!(v));
    if let Some(sn) = entry.get("startup-notify") {
        act.insert("startup_notify".into(), json!(sn.eq_ignore_ascii_case("true")));
    }
    if v.is_empty() {
        return (
            "disabled",
            "Does nothing (disabled)".into(),
            Value::Object(act),
        );
    }
    if let Some(a) = catalog::shell_action(v) {
        act.insert("shell".into(), json!(a.id));
        return ("shell", a.label.clone(), Value::Object(act));
    }
    let (lbl, did) = catalog::program_label(v, programs);
    if let Some(id) = did {
        act.insert("desktop".into(), json!(id));
    }
    ("program", lbl, Value::Object(act))
}

fn wm_binding(v: &str) -> (&'static str, String, Value, String) {
    let action = json!({"type": "wm", "value": v});
    if v.is_empty() || v == "none" {
        return ("disabled", "Does nothing (disabled)".into(), action, String::new());
    }
    let note = if catalog::wm_modal(v) {
        "only while moving, resizing or switching windows".into()
    } else {
        String::new()
    };
    ("window", catalog::wm_label(v), action, note)
}

pub fn xfconf_bindings(
    values: &BTreeMap<String, String>,
    programs: &[DesktopProgram],
) -> Vec<Binding> {
    let mut out = Vec::new();
    for (group, src) in [("commands", "xfconf-commands"), ("xfwm4", "xfconf-wm")] {
        let over_key = format!("/{group}/custom/override");
        let override_on = values
            .get(&over_key)
            .map(|s| s.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let (custom, default_set) = split_sets(values, group);
        let (live_name, other_name, live, other) = if override_on {
            ("custom", "default", &custom, &default_set)
        } else {
            ("default", "custom", &default_set, &custom)
        };

        let other_filtered: BTreeMap<String, BTreeMap<String, String>> = other
            .iter()
            .filter(|(a, _)| !live.contains_key(*a))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        for (setname, entries, state) in [
            (live_name, live, "active"),
            (other_name, &other_filtered, "inactive"),
        ] {
            for (accel, entry) in entries {
                let where_from = format!("{CHANNEL} /{group}/{setname}/{accel}");
                let mut note = String::new();
                let (kind, label, action) = if group == "commands" {
                    command_binding(entry, programs)
                } else {
                    let (k, l, a, n) = wm_binding(entry.get("value").map(String::as_str).unwrap_or(""));
                    note = n;
                    (k, l, a)
                };
                let (mods, keysym) = match combo::parse_accel(accel) {
                    Some((m, k)) => (m, k),
                    None => {
                        if !note.is_empty() {
                            note.push_str("; ");
                        }
                        note.push_str("shortcut text not understood");
                        (Mods::new(), accel.clone())
                    }
                };
                let mut default_val: Option<Value> = None;
                let mut changed = false;
                if state == "active" && setname == "custom" {
                    match default_set.get(accel) {
                        None => changed = true,
                        Some(d) => {
                            if d.get("value") != entry.get("value") {
                                changed = true;
                                let (dk, dl, da) = if group == "commands" {
                                    command_binding(d, programs)
                                } else {
                                    let (k, l, a, _) =
                                        wm_binding(d.get("value").map(String::as_str).unwrap_or(""));
                                    (k, l, a)
                                };
                                default_val = Some(json!({"kind": dk, "label": dl, "action": da}));
                            }
                        }
                    }
                }
                if state == "inactive" {
                    if !note.is_empty() {
                        note.push_str("; ");
                    }
                    note.push_str(if setname == "default" {
                        "a default: your own list replaces the defaults"
                    } else {
                        "your own list is switched off (override = false)"
                    });
                }
                let mut b = Binding::new(
                    format!("{src}:{setname}:{accel}"),
                    mods,
                    Some(keysym),
                    kind,
                    label,
                    SourceRef::new(src, source_label(src)),
                    where_from,
                    action,
                );
                b.state = state.to_string();
                b.default = default_val;
                b.changed = changed;
                b.editable = true;
                b.note = note;
                b.accel = Some(accel.clone());
                out.push(b);
            }
        }
    }
    out
}

pub fn physical_name(km: Option<&xkb::Keymap>, key: &str) -> String {
    let special = match key {
        "CAPS" => Some("Caps Lock"),
        "COMP" | "MENU" => Some("Menu key"),
        "LWIN" => Some("Left Super"),
        "RWIN" => Some("Right Super"),
        "LALT" => Some("Left Alt"),
        "RALT" => Some("Right Alt"),
        "LCTL" => Some("Left Ctrl"),
        "RCTL" => Some("Right Ctrl"),
        "LFSH" => Some("Left Shift"),
        "RTSH" => Some("Right Shift"),
        "ESC" => Some("Esc"),
        "BKSP" => Some("Backspace"),
        "TAB" => Some("Tab"),
        "RTRN" => Some("Enter"),
        "SPCE" => Some("Space"),
        "PRSC" => Some("Print Screen"),
        "SCLK" => Some("Scroll Lock"),
        "PAUS" => Some("Pause"),
        "INS" => Some("Insert"),
        "DELE" => Some("Delete"),
        "HOME" => Some("Home"),
        "END" => Some("End"),
        "PGUP" => Some("Page Up"),
        "PGDN" => Some("Page Down"),
        "NMLK" => Some("Num Lock"),
        "LSGT" => Some("< > key"),
        _ => None,
    };
    if let Some(s) = special {
        return s.to_string();
    }
    if let Some(k) = km {
        if let Some(sym) = k.sym(key, 0, 0) {
            return combo::key_text(Some(sym));
        }
    }
    key.to_string()
}

pub fn xkb_bindings(spec: &xkb::Spec, km: &xkb::Keymap) -> Vec<Binding> {
    let desc = xkb::option_descriptions(&spec.rules);
    let mut changed_keys: HashSet<(String, String)> = HashSet::new();
    let mut out = Vec::new();
    for ch in xkb::option_changes(spec) {
        let Some(key) = ch.key else {
            continue;
        };
        if ch.level == 1 && changed_keys.contains(&(ch.option.clone(), key.clone())) {
            continue;
        }
        changed_keys.insert((ch.option.clone(), key.clone()));
        let mods = if ch.level > 0 {
            Mods::from_names(["shift"])
        } else {
            Mods::new()
        };
        let keysym = ch.before.clone().or_else(|| ch.after.clone());
        let after_txt = ch
            .after
            .as_deref()
            .map(|a| combo::key_text(Some(a)))
            .unwrap_or_else(|| "nothing".into());
        let p_name = physical_name(Some(km), &key);
        let mut b = Binding::new(
            format!("xkb:{}:{}:{}", ch.option, key, ch.level),
            mods,
            keysym,
            "remap",
            format!("{p_name} gives {after_txt}"),
            SourceRef::new("xkb", source_label("xkb")),
            format!("XKB option {}", ch.option),
            json!({
                "type": "remap",
                "option": ch.option,
                "key": key,
                "from": ch.before,
                "to": ch.after,
            }),
        );
        b.editable = true;
        b.note = desc.get(&ch.option).cloned().unwrap_or_default();
        b.keys = vec![key];
        b.display = Some(if ch.level > 0 {
            format!("{p_name} (with Shift)")
        } else {
            p_name
        });
        b.accel = None;
        out.push(b);
    }
    out
}

pub fn own_remap_bindings(km: Option<&xkb::Keymap>) -> Vec<Binding> {
    let mut out = Vec::new();
    let rf = store::remaps_file().to_string_lossy().into_owned();
    for (key, sym) in store::read_remaps() {
        let base_sym = km
            .and_then(|k| k.sym(&key, 0, 0).map(String::from))
            .unwrap_or_else(|| key.clone());
        let p_name = physical_name(km, &key);
        let mut b = Binding::new(
            format!("remaps:{key}"),
            Mods::new(),
            Some(base_sym),
            "remap",
            format!("{p_name} gives {}", combo::key_text(Some(&sym))),
            SourceRef::new("remaps", source_label("remaps")),
            rf.clone(),
            json!({"type": "remap", "key": key, "to": sym, "own": true}),
        );
        b.editable = true;
        b.note = "applied by Key Binder at sign-in, after the keyboard setup".into();
        b.keys = vec![key];
        b.display = Some(p_name);
        b.accel = None;
        out.push(b);
    }
    out
}

fn autostart_dirs() -> Vec<PathBuf> {
    let user = env::var_os("XDG_CONFIG_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/tmp"))
                .join(".config")
        });
    let sys_dirs: Vec<String> = env::var("XDG_CONFIG_DIRS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/etc/xdg".into())
        .split(':')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    let mut out = vec![user.join("autostart")];
    for d in sys_dirs {
        out.push(PathBuf::from(d).join("autostart"));
    }
    out
}

fn autostart_state(program: &str) -> Option<(&'static str, String)> {
    let aliases = names::aliases(program);
    for d in autostart_dirs() {
        for alias in &aliases {
            let p = d.join(format!("{alias}.desktop"));
            if p.is_file() {
                let mut hidden = false;
                if let Ok(raw) = fs::read_to_string(&p) {
                    for line in raw.lines() {
                        if line.trim().replace(' ', "").eq_ignore_ascii_case("hidden=true") {
                            hidden = true;
                        }
                    }
                }
                return Some((
                    if hidden { "inactive" } else { "active" },
                    p.to_string_lossy().into_owned(),
                ));
            }
        }
    }
    None
}

pub fn watcher_bindings() -> Vec<Binding> {
    let mut out = Vec::new();
    for w in catalog::watchers_list() {
        let (state, path) = match autostart_state(&w.program) {
            Some(st) => st,
            None => {
                if !w.planned || names::command(&w.program).0.is_some() {
                    continue;
                }
                ("planned", format!("planned: {} is not installed yet", w.program))
            }
        };
        for (i, bs) in w.bindings.iter().enumerate() {
            let shell = bs.shell.as_deref().and_then(catalog::action_by_id);
            let kind = w.kind.as_deref().unwrap_or("shell");
            let label = bs
                .label
                .clone()
                .or_else(|| shell.map(|a| a.label.clone()))
                .unwrap_or_default();
            let mut act = serde_json::Map::new();
            act.insert("type".into(), json!("watcher"));
            act.insert("value".into(), json!(w.program));
            act.insert("watcher".into(), json!(w.id));
            if let Some(sh) = shell {
                act.insert("shell".into(), json!(sh.id));
            }
            let mut note = bs.note.clone().unwrap_or_default();
            if state == "inactive" {
                if !note.is_empty() {
                    note.push_str("; ");
                }
                note.push_str("its autostart entry is hidden");
            } else if state == "planned" {
                if !note.is_empty() {
                    note.push_str("; ");
                }
                note.push_str(&format!("planned: reserved until {} is installed", w.program));
            }
            let src = SourceRef::new(format!("watcher:{}", w.id), w.source.clone());
            if let Some(ref chord_list) = bs.chord {
                let chord = Mods::from_names(chord_list.iter().map(String::as_str));
                for m in combo::MODS {
                    if !chord.contains(m) {
                        continue;
                    }
                    let syms = combo::mod_keysyms(m);
                    let mut b = Binding::new(
                        format!("watcher:{}:{i}:{m}", w.id),
                        chord.without(m),
                        syms.first().map(|s| (*s).to_string()),
                        kind,
                        label.clone(),
                        src.clone(),
                        path.clone(),
                        Value::Object(act.clone()),
                    );
                    b.trigger = bs.trigger.clone();
                    b.state = state.to_string();
                    b.note = note.clone();
                    b.chord = Some(chord.clone());
                    b.place_syms = Some(syms.iter().map(|s| (*s).to_string()).collect());
                    out.push(b);
                }
            } else if let Some(ref ks) = bs.keysym {
                let mods = bs
                    .mods
                    .as_ref()
                    .map(|ms| Mods::from_names(ms.iter().map(String::as_str)))
                    .unwrap_or_default();
                let mut b = Binding::new(
                    format!("watcher:{}:{i}", w.id),
                    mods,
                    Some(ks.clone()),
                    kind,
                    label,
                    src,
                    path.clone(),
                    Value::Object(act),
                );
                b.trigger = bs.trigger.clone();
                b.state = state.to_string();
                b.note = note;
                out.push(b);
            }
        }
    }
    out
}

pub fn apps_toml_path() -> Option<PathBuf> {
    if let Ok(p) = env::var(ENV_APPS_TOML) {
        if !p.is_empty() {
            return Some(PathBuf::from(p));
        }
    }
    names::shell_dir().map(|d| d.join("apps.toml"))
}

/// Lightweight parser for `[[app]]` entries with `id = "..."` and `hotkeys = [...]` in `apps.toml`.
pub fn shell_expectations() -> Vec<(String, String)> {
    let Some(p) = apps_toml_path() else {
        return Vec::new();
    };
    let Ok(raw) = fs::read_to_string(&p) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut in_app = false;
    let mut cur_id = "?".to_string();
    let mut cur_hks: Vec<String> = Vec::new();
    let mut collecting_array = false;
    let mut arr_buf = String::new();

    let flush = |in_app: bool, id: &str, hks: &mut Vec<String>, out: &mut Vec<(String, String)>| {
        if in_app {
            for hk in hks.drain(..) {
                out.push((id.to_string(), hk));
            }
        }
    };

    let parse_str_array = |s: &str| -> Vec<String> {
        let mut items = Vec::new();
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '"' || c == '\'' {
                let q = c;
                let mut val = String::new();
                while let Some(ch) = chars.next() {
                    if ch == '\\' && q == '"' {
                        if let Some(esc) = chars.next() {
                            val.push(esc);
                        }
                    } else if ch == q {
                        break;
                    } else {
                        val.push(ch);
                    }
                }
                items.push(val);
            }
        }
        items
    };

    for line in raw.lines() {
        let trimmed = line.trim();
        if collecting_array {
            let clean = trimmed.split('#').next().unwrap_or("");
            arr_buf.push_str(clean);
            if clean.contains(']') {
                cur_hks.extend(parse_str_array(&arr_buf));
                arr_buf.clear();
                collecting_array = false;
            }
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed == "[[app]]" {
            flush(in_app, &cur_id, &mut cur_hks, &mut out);
            in_app = true;
            cur_id = "?".into();
            continue;
        }
        if trimmed.starts_with('[') {
            flush(in_app, &cur_id, &mut cur_hks, &mut out);
            in_app = false;
            continue;
        }
        if !in_app {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            let k = k.trim();
            let v = v.trim();
            if k == "id" {
                let parsed = parse_str_array(v);
                if let Some(first) = parsed.into_iter().next() {
                    cur_id = first;
                }
            } else if k == "hotkeys" {
                if v.contains(']') {
                    cur_hks.extend(parse_str_array(v));
                } else {
                    arr_buf = v.to_string();
                    collecting_array = true;
                }
            }
        }
    }
    flush(in_app, &cur_id, &mut cur_hks, &mut out);
    out
}

fn accel_key(accel: &str) -> Option<(Mods, String)> {
    let (mods, k) = combo::parse_accel(accel)?;
    let norm = if k.len() == 1 {
        k.to_ascii_lowercase()
    } else {
        k
    };
    Some((mods, norm))
}

fn apply_expectations(bindings: &mut [Binding], exps: &[(String, String)]) -> Vec<Binding> {
    let mut extra = Vec::new();
    let where_path = apps_toml_path()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    for (app, hk) in exps {
        let want = accel_key(hk);
        let mut matched = false;
        for b in bindings.iter_mut() {
            if b.state == "active"
                && b.source.id == "xfconf-commands"
                && b.accel.as_deref().and_then(accel_key) == want
                && want.is_some()
            {
                b.expected_by.push(app.clone());
                matched = true;
            }
        }
        if !matched {
            if let Some((mods, keysym)) = want {
                let mut b = Binding::new(
                    format!("shell:{app}:{hk}"),
                    mods,
                    Some(keysym),
                    "shell",
                    format!("Expected by the shell app '{app}', but not bound"),
                    SourceRef::new("shell", source_label("shell")),
                    where_path.clone(),
                    json!({"type": "expected", "value": hk}),
                );
                b.state = "missing".into();
                b.expected_by.push(app.clone());
                extra.push(b);
            }
        }
    }
    extra
}

pub fn place(bindings: &mut [Binding], km: Option<&xkb::Keymap>, known_keys: &HashSet<String>) {
    for b in bindings.iter_mut() {
        if !b.keys.is_empty() {
            continue;
        }
        let syms: Vec<String> = if let Some(ref ps) = b.place_syms {
            ps.clone()
        } else if let Some(ref ks) = b.keysym {
            vec![ks.clone()]
        } else {
            Vec::new()
        };
        let mut keys = BTreeSet::new();
        for s in syms {
            let mut ks = km.map(|k| k.find(&s)).unwrap_or_default();
            if ks.is_empty() && !s.starts_with("XF86") {
                if let Some(k) = km {
                    ks = k.find(&format!("XF86{s}"));
                }
            }
            let inside: Vec<String> = ks.iter().filter(|k| known_keys.contains(*k)).cloned().collect();
            let chosen = if !inside.is_empty() { inside } else { ks };
            for c in chosen {
                keys.insert(c);
            }
        }
        if keys.is_empty() {
            b.keys = vec![format!("sym:{}", b.keysym.as_deref().unwrap_or("?"))];
        } else {
            b.keys = keys.into_iter().collect();
        }
    }
}

pub fn detect_conflicts(bindings: &[Binding]) -> Vec<Conflict> {
    let mut groups: BTreeMap<(String, Mods, String), Vec<&Binding>> = BTreeMap::new();
    for b in bindings {
        if (b.state != "active" && b.state != "planned")
            || b.source.id == "xkb"
            || b.source.id == "remaps"
        {
            continue;
        }
        let trig = b.trigger.clone().unwrap_or_default();
        for k in &b.keys {
            groups
                .entry((k.clone(), b.mods.clone(), trig.clone()))
                .or_default()
                .push(b);
        }
    }
    let mut out = Vec::new();
    for ((k, mods, _trig), bs) in groups {
        if bs.len() <= 1 {
            continue;
        }
        let mut meanings: HashSet<String> = HashSet::new();
        for b in &bs {
            if let Some(sh) = b.action.get("shell").and_then(Value::as_str) {
                meanings.insert(format!("shell:{sh}"));
            } else {
                let t = b.action.get("type").and_then(Value::as_str).unwrap_or("");
                let v = b.action.get("value").and_then(Value::as_str).unwrap_or("");
                meanings.insert(format!("{t}:{v}"));
            }
        }
        if meanings.len() > 1 {
            out.push(Conflict {
                key: k,
                layer: combo::layer_name(&mods),
                combo: bs[0].combo_text(),
                bindings: bs.iter().map(|b| b.id.clone()).collect(),
                labels: bs.iter().map(|b| b.label.clone()).collect(),
                planned: bs.iter().any(|b| b.state == "planned"),
            });
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct CollectResult {
    pub spec: xkb::Spec,
    pub keymap: Option<xkb::Keymap>,
    pub bindings: Vec<Binding>,
    pub sources: Vec<Value>,
    pub conflicts: Vec<Conflict>,
    pub errors: Vec<String>,
    pub values: BTreeMap<String, String>,
    pub programs: Vec<DesktopProgram>,
}

impl CollectResult {
    pub fn active(&self) -> Vec<&Binding> {
        self.bindings
            .iter()
            .filter(|b| b.state == "active")
            .collect()
    }

    pub fn on_key(&self, key: &str, layer: Option<&Mods>, states: &[&str]) -> Vec<&Binding> {
        self.bindings
            .iter()
            .filter(|b| {
                b.keys.iter().any(|k| k == key)
                    && states.contains(&b.state.as_str())
                    && layer.map(|l| &b.mods == l).unwrap_or(true)
            })
            .collect()
    }

    pub fn as_json(&self) -> Value {
        let mut by_state: BTreeMap<String, usize> = BTreeMap::new();
        for b in &self.bindings {
            *by_state.entry(b.state.clone()).or_insert(0) += 1;
        }
        let mut active_by_kind: BTreeMap<String, usize> = BTreeMap::new();
        for b in self.active() {
            *active_by_kind.entry(b.kind.clone()).or_insert(0) += 1;
        }
        json!({
            "app": APP,
            "version": VERSION,
            "xkb": self.spec.as_json(),
            "layouts": self.keymap.as_ref().map(|k| k.layout_names.clone()).unwrap_or_default(),
            "sources": self.sources,
            "counts": {
                "bindings": self.bindings.len(),
                "by_state": by_state,
                "active_by_kind": active_by_kind,
                "conflicts": self.conflicts.len(),
            },
            "bindings": self.bindings.iter().map(Binding::as_json).collect::<Vec<_>>(),
            "conflicts": self.conflicts.iter().map(Conflict::as_json).collect::<Vec<_>>(),
            "errors": self.errors,
        })
    }
}

pub fn collect() -> CollectResult {
    let known = keyboard::all_keys();
    let spec = xkb::query_names(None);
    let mut errors = Vec::new();
    let keymap = match xkb::keymap(&spec) {
        Ok(km) => Some(km),
        Err(e) => {
            errors.push(format!("keymap: {e}"));
            xkb::keymap(&xkb::Spec::default()).ok()
        }
    };

    let programs = catalog::scan_programs();
    let (values, how, files) = read_channel();
    if session_keys::active() {
        // Each notice already carries its `hotkeys: ` prefix.
        errors.extend(session_keys::notices());
    }
    let mut xb = xfconf_bindings(&values, &programs);
    if session_keys::active() {
        let origin = session_keys::origin();
        for b in &mut xb {
            b.where_from = b.where_from.replacen(CHANNEL, &origin, 1);
        }
    }
    let mut sources = Vec::new();
    sources.push(json!({
        "id": "xfconf-commands",
        "label": source_label("xfconf-commands"),
        "how": how,
        "files": files,
        "count": xb.iter().filter(|b| b.source.id == "xfconf-commands").count(),
    }));
    sources.push(json!({
        "id": "xfconf-wm",
        "label": source_label("xfconf-wm"),
        "how": how,
        "files": files,
        "count": xb.iter().filter(|b| b.source.id == "xfconf-wm").count(),
    }));

    let kb = keymap
        .as_ref()
        .map(|km| xkb_bindings(&spec, km))
        .unwrap_or_default();
    sources.push(json!({
        "id": "xkb",
        "label": source_label("xkb"),
        "how": spec.origin,
        "options": spec.option_list(),
        "count": kb.len(),
    }));

    let wb = watcher_bindings();
    let mut seen_w: BTreeMap<String, (String, String, usize)> = BTreeMap::new();
    for b in &wb {
        let e = seen_w
            .entry(b.source.id.clone())
            .or_insert_with(|| (b.source.label.clone(), b.where_from.clone(), 0));
        e.2 += 1;
    }
    for (sid, (lbl, where_f, n)) in seen_w {
        sources.push(json!({
            "id": sid,
            "label": lbl,
            "how": "autostart",
            "files": [where_f],
            "count": n,
        }));
    }

    let ob = own_remap_bindings(keymap.as_ref());
    if !ob.is_empty() {
        sources.push(json!({
            "id": "remaps",
            "label": source_label("remaps"),
            "how": "own file",
            "files": [ob[0].where_from],
            "count": ob.len(),
        }));
    }

    let mut bindings = Vec::new();
    bindings.extend(xb);
    bindings.extend(kb);
    bindings.extend(ob);
    bindings.extend(wb);

    let exps = shell_expectations();
    let missing = apply_expectations(&mut bindings, &exps);
    let missing_n = missing.len();
    bindings.extend(missing);
    let toml_files: Vec<String> = apps_toml_path()
        .map(|p| vec![p.to_string_lossy().into_owned()])
        .unwrap_or_default();
    sources.push(json!({
        "id": "shell",
        "label": source_label("shell"),
        "how": "apps.toml",
        "files": toml_files,
        "count": exps.len(),
        "missing": missing_n,
    }));

    place(&mut bindings, keymap.as_ref(), &known);
    let conflicts = detect_conflicts(&bindings);

    CollectResult {
        spec,
        keymap,
        bindings,
        sources,
        conflicts,
        errors,
        values,
        programs,
    }
}
