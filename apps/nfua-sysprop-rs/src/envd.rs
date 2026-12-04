//! `environment.d` parser, systemd-compatible variable expansion, user/system variable
//! models, session sources scanner, atomic backups/writes with test-harness fencing,
//! and sign-in importer (`nfua-sysprop-signin`) matching `envd.py`, `envmodel.py`,
//! and `signin.py` 1:1.

use crate::rules;
use nfua_common_rs::paths::{self, XdgKind};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const OWN_FILE: &str = "99-nfua-sysprop.conf";
pub const SYSTEM_DIRS: &[&str] = &[
    "/etc/environment.d",
    "/run/environment.d",
    "/usr/local/lib/environment.d",
    "/usr/lib/environment.d",
];
pub const ETC_ENVIRONMENT: &str = "/etc/environment";
pub const KEEP_BACKUPS: usize = 30;

pub const OWN_HEADER: &str = concat!(
    "# User environment variables from System Properties (sysdm.cpl > Advanced > Environment Variables,\n",
    "# nfua-sysprop). systemd reads this file for user services; ~/.xsessionrc imports it\n",
    "# into the desktop session through nfua-sysprop-signin. Hand edits are kept.\n",
);

pub const SCALE_OWNER: &str = "Settings > Display > Scale and layout (~/.xsessionrc)";
pub const LOOK_OWNER: &str = "~/.xsessionrc: the Qt look (qt6ct), kept by the coordinator";

pub const LOGIN_SOURCES: &[(&str, &str)] = &[
    ("DISPLAY", "LightDM, at sign-in"),
    ("XAUTHORITY", "LightDM, at sign-in"),
    ("HOME", "your account (/etc/passwd), at sign-in"),
    ("USER", "your account, at sign-in"),
    ("LOGNAME", "your account, at sign-in"),
    ("SHELL", "your account (/etc/passwd), at sign-in"),
    ("XDG_RUNTIME_DIR", "systemd-logind, at sign-in"),
    ("XDG_SESSION_ID", "systemd-logind, at sign-in"),
    ("XDG_SESSION_TYPE", "systemd-logind, at sign-in"),
    ("XDG_SESSION_CLASS", "systemd-logind, at sign-in"),
    ("XDG_SEAT", "systemd-logind, at sign-in"),
    ("XDG_VTNR", "systemd-logind, at sign-in"),
    ("XDG_SESSION_PATH", "LightDM, at sign-in"),
    ("XDG_SEAT_PATH", "LightDM, at sign-in"),
    ("XDG_GREETER_DATA_DIR", "LightDM, at sign-in"),
    ("XDG_SESSION_DESKTOP", "LightDM (the chosen session)"),
    ("DESKTOP_SESSION", "LightDM (the chosen session)"),
    ("GDMSESSION", "LightDM (the chosen session)"),
    ("DBUS_SESSION_BUS_ADDRESS", "systemd (the user's session bus)"),
    ("SESSION_MANAGER", "xfce4-session"),
    ("XDG_CURRENT_DESKTOP", "startxfce4 / Xsession"),
    ("XDG_MENU_PREFIX", "startxfce4"),
    ("XDG_CONFIG_DIRS", "startxfce4 / Xsession (60x11-common_xdg_path)"),
    ("XDG_DATA_DIRS", "startxfce4 / Xsession"),
    ("PWD", "the shell"),
    ("SHLVL", "the shell"),
    ("_", "the shell"),
    ("OLDPWD", "the shell"),
    ("LANG", "your language setting (/etc/default/locale, ~/.pam_environment)"),
    ("LANGUAGE", "your language setting"),
    ("SSH_AUTH_SOCK", "the SSH agent (Xsession 90x11-common_ssh-agent / gnome-keyring)"),
    ("GPG_AGENT_INFO", "the GPG agent"),
];

pub fn home_dir() -> PathBuf {
    paths::home_dir()
}

pub fn user_dir() -> PathBuf {
    paths::xdg_base(XdgKind::Config).join("environment.d")
}

pub fn is_own(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(|n| n == OWN_FILE)
        .unwrap_or(false)
}

pub fn own_path(folder: Option<&Path>) -> PathBuf {
    let dir = folder
        .map(PathBuf::from)
        .unwrap_or_else(user_dir);
    dir.join(OWN_FILE)
}

pub fn managed_owner(name: &str) -> Option<&'static str> {
    if name == "QT_QPA_PLATFORMTHEME" {
        return Some(LOOK_OWNER);
    }
    if rules::SCALE_NAMES.contains(&name) {
        return Some(SCALE_OWNER);
    }
    None
}

pub fn is_list(name: &str, value: &str) -> bool {
    if matches!(
        name,
        "PATH"
            | "XDG_DATA_DIRS"
            | "XDG_CONFIG_DIRS"
            | "LD_LIBRARY_PATH"
            | "PYTHONPATH"
            | "MANPATH"
            | "INFOPATH"
            | "PKG_CONFIG_PATH"
            | "CLASSPATH"
            | "GSETTINGS_SCHEMA_DIR"
    ) {
        return true;
    }
    let parts: Vec<&str> = value.split(':').filter(|p| !p.is_empty()).collect();
    parts.len() > 1
        && parts
            .iter()
            .all(|p| p.starts_with('/') || p.starts_with('~') || p.starts_with('$') || p.starts_with('%'))
}

// ---------------------------------------------------------------------------
// systemd env-file.c parser
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assignment {
    pub key: String,
    pub value: Option<String>,
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ParseState {
    PreKey,
    Key,
    PreValue,
    Value,
    ValueEscape,
    Sq,
    Dq,
    DqEscape,
    Comment,
    CommentEscape,
}

fn is_ws(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

fn is_nl(c: char) -> bool {
    matches!(c, '\n' | '\r')
}

pub fn parse(text: &str) -> Vec<Assignment> {
    let mut out = Vec::new();
    let mut state = ParseState::PreKey;
    let mut key: Vec<char> = Vec::new();
    let mut value: Option<Vec<char>> = None;
    let mut last_key_ws: Option<usize> = None;
    let mut last_value_ws: Option<usize> = None;
    let mut line = 0usize;
    let mut start = 0usize;

    let push = |out: &mut Vec<Assignment>,
                key: &[char],
                last_key_ws: Option<usize>,
                value: &Option<Vec<char>>,
                start: usize,
                end_line: usize| {
        let k: String = match last_key_ws {
            Some(cut) => key[..cut].iter().collect(),
            None => key.iter().collect(),
        };
        let v = value.as_ref().map(|vc| vc.iter().collect());
        out.push(Assignment {
            key: k,
            value: v,
            start,
            end: end_line,
        });
    };

    for c in text.chars() {
        match state {
            ParseState::PreKey => {
                if c == '#' || c == ';' {
                    state = ParseState::Comment;
                } else if !is_ws(c) {
                    state = ParseState::Key;
                    last_key_ws = None;
                    key = vec![c];
                    value = None;
                    start = line;
                }
            }
            ParseState::Key => {
                if is_nl(c) {
                    state = ParseState::PreKey;
                    key.clear();
                } else if c == '=' {
                    state = ParseState::PreValue;
                    last_value_ws = None;
                } else {
                    if !is_ws(c) {
                        last_key_ws = None;
                    } else if last_key_ws.is_none() {
                        last_key_ws = Some(key.len());
                    }
                    key.push(c);
                }
            }
            ParseState::PreValue => {
                if is_nl(c) {
                    state = ParseState::PreKey;
                    push(&mut out, &key, last_key_ws, &value, start, line);
                    key.clear();
                    value = None;
                } else if c == '\'' {
                    state = ParseState::Sq;
                } else if c == '"' {
                    state = ParseState::Dq;
                } else if c == '\\' {
                    state = ParseState::ValueEscape;
                } else if !is_ws(c) {
                    state = ParseState::Value;
                    value.get_or_insert_with(Vec::new).push(c);
                }
            }
            ParseState::Value => {
                if is_nl(c) {
                    state = ParseState::PreKey;
                    if let (Some(cut), Some(ref mut vc)) = (last_value_ws, value.as_mut()) {
                        vc.truncate(cut);
                    }
                    push(&mut out, &key, last_key_ws, &value, start, line);
                    key.clear();
                    value = None;
                } else if c == '\\' {
                    state = ParseState::ValueEscape;
                    last_value_ws = None;
                } else {
                    if !is_ws(c) {
                        last_value_ws = None;
                    } else if last_value_ws.is_none() {
                        last_value_ws = Some(value.as_ref().map_or(0, Vec::len));
                    }
                    value.get_or_insert_with(Vec::new).push(c);
                }
            }
            ParseState::ValueEscape => {
                state = ParseState::Value;
                if !is_nl(c) {
                    value.get_or_insert_with(Vec::new).push(c);
                }
            }
            ParseState::Sq => {
                if c == '\'' {
                    state = ParseState::PreValue;
                } else {
                    value.get_or_insert_with(Vec::new).push(c);
                }
            }
            ParseState::Dq => {
                if c == '"' {
                    state = ParseState::PreValue;
                } else if c == '\\' {
                    state = ParseState::DqEscape;
                } else {
                    value.get_or_insert_with(Vec::new).push(c);
                }
            }
            ParseState::DqEscape => {
                state = ParseState::Dq;
                if matches!(c, '"' | '\\' | '`' | '$') {
                    value.get_or_insert_with(Vec::new).push(c);
                } else if c != '\n' {
                    let v = value.get_or_insert_with(Vec::new);
                    v.push('\\');
                    v.push(c);
                }
            }
            ParseState::Comment => {
                if c == '\\' {
                    state = ParseState::CommentEscape;
                } else if is_nl(c) {
                    state = ParseState::PreKey;
                }
            }
            ParseState::CommentEscape => {
                state = if is_nl(c) {
                    ParseState::PreKey
                } else {
                    ParseState::Comment
                };
            }
        }
        if c == '\n' {
            line += 1;
        }
    }

    if matches!(
        state,
        ParseState::PreValue
            | ParseState::Value
            | ParseState::ValueEscape
            | ParseState::Sq
            | ParseState::Dq
            | ParseState::DqEscape
    ) {
        if state == ParseState::Value {
            if let (Some(cut), Some(ref mut vc)) = (last_value_ws, value.as_mut()) {
                vc.truncate(cut);
            }
        }
        push(&mut out, &key, last_key_ws, &value, start, line);
    }

    out
}

// ---------------------------------------------------------------------------
// systemd replace_env expansion
// ---------------------------------------------------------------------------

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

pub fn expand(
    fmt: &str,
    env_map: &HashMap<String, String>,
    fallback: Option<&HashMap<String, String>>,
) -> String {
    let get = |name: &str| -> Option<&str> {
        if let Some(v) = env_map.get(name) {
            return Some(v.as_str());
        }
        if let Some(fb) = fallback {
            if let Some(v) = fb.get(name) {
                return Some(v.as_str());
            }
        }
        None
    };

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum St {
        Word,
        Curly,
        Variable,
        VariableRaw,
        Test,
        Default,
        Alt,
    }

    let chars: Vec<char> = fmt.chars().collect();
    let mut state = St::Word;
    let mut out = String::with_capacity(fmt.len());
    let mut word = 0usize;
    let mut nest = 0usize;
    let mut length = 0usize;
    let mut test_value = 0usize;
    let mut i = 0usize;
    let n = chars.len();

    while i < n {
        let c = chars[i];
        match state {
            St::Word => {
                if c == '$' {
                    state = St::Curly;
                }
            }
            St::Curly => {
                if c == '{' {
                    out.extend(&chars[word..i - 1]);
                    word = i - 1;
                    state = St::Variable;
                    nest += 1;
                } else if c == '$' {
                    out.extend(&chars[word..i]);
                    word = i + 1;
                    state = St::Word;
                } else if is_name_char(c) {
                    out.extend(&chars[word..i - 1]);
                    word = i - 1;
                    state = St::VariableRaw;
                } else {
                    state = St::Word;
                }
            }
            St::Variable => {
                if c == '}' {
                    let var: String = chars[word + 2..i].iter().collect();
                    if let Some(v) = get(&var) {
                        out.push_str(v);
                    }
                    word = i + 1;
                    state = St::Word;
                    nest = nest.saturating_sub(1);
                } else if c == ':' {
                    length = i - word - 2;
                    state = St::Test;
                }
            }
            St::Test => {
                if c == '-' {
                    state = St::Default;
                    test_value = i + 1;
                } else if c == '+' {
                    state = St::Alt;
                    test_value = i + 1;
                } else {
                    state = St::Word;
                    i += 1;
                    continue;
                }
            }
            St::Default | St::Alt => {
                if c == '{' {
                    nest += 1;
                } else if c == '}' {
                    nest = nest.saturating_sub(1);
                    if nest == 0 {
                        let var: String = chars[word + 2..word + 2 + length].iter().collect();
                        let t = get(&var);
                        let sub: String = chars[test_value..i].iter().collect();
                        let resolved = match (t, state) {
                            (Some(_), St::Alt) => expand(&sub, env_map, fallback),
                            (None, St::Default) => expand(&sub, env_map, fallback),
                            (Some(v), _) => v.to_string(),
                            (None, _) => String::new(),
                        };
                        out.push_str(&resolved);
                        word = i + 1;
                        state = St::Word;
                    }
                }
            }
            St::VariableRaw => {
                if !is_name_char(c) {
                    let var: String = chars[word + 1..i].iter().collect();
                    if let Some(v) = get(&var) {
                        out.push_str(v);
                    }
                    word = i;
                    state = St::Word;
                    continue;
                }
            }
        }
        i += 1;
    }

    if state == St::VariableRaw {
        let var: String = chars[word + 1..].iter().collect();
        if let Some(v) = get(&var) {
            out.push_str(v);
        }
    } else {
        out.extend(&chars[word..]);
    }
    out
}

pub fn percent_to_template(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '%' {
            if let Some(rel) = chars[i + 1..].iter().position(|&c| c == '%') {
                let end = i + 1 + rel;
                let inner: String = chars[i + 1..end].iter().collect();
                if rules::name_ok(&inner) {
                    out.push_str("${");
                    out.push_str(&inner);
                    out.push('}');
                    i = end + 1;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn is_safe_unquoted(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            '_' | '@' | '%' | '+' | '=' | ':' | ',' | '.' | '/' | '$' | '{' | '}' | '~' | '^'
                | '!' | '*' | '?' | '(' | ')' | '[' | ']' | '-'
        )
}

pub fn quote(template: &str) -> Result<String, String> {
    if template.contains('\n') || template.contains('\r') || template.contains('\0') {
        return Err("a value cannot hold a line break".into());
    }
    if !template.is_empty() && template.chars().all(is_safe_unquoted) {
        return Ok(template.to_string());
    }
    let mut out = String::with_capacity(template.len() + 2);
    out.push('"');
    for c in template.chars() {
        if matches!(c, '"' | '\\' | '`') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    Ok(out)
}

pub fn assignment(name: &str, template: &str) -> Result<String, String> {
    Ok(format!("{name}={}", quote(template)?))
}

// ---------------------------------------------------------------------------
// File discovery, merge, and in-place text edits
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileScope {
    User,
    System,
}

#[derive(Debug, Clone)]
pub struct EnvdFile {
    pub path: PathBuf,
    pub scope: FileScope,
}

fn is_masked(path: &Path) -> bool {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            if let Ok(real) = fs::canonicalize(path) {
                if real == Path::new("/dev/null") {
                    return true;
                }
            }
        }
    }
    fs::metadata(path).map(|m| m.len() == 0).unwrap_or(true)
}

pub fn files(user: Option<&Path>, system: &[&str]) -> Vec<EnvdFile> {
    let mut dirs: Vec<(PathBuf, FileScope)> = Vec::new();
    dirs.push((
        user.map(PathBuf::from).unwrap_or_else(user_dir),
        FileScope::User,
    ));
    for s in system {
        dirs.push((PathBuf::from(s), FileScope::System));
    }

    let mut found: BTreeMap<String, EnvdFile> = BTreeMap::new();
    for (dir, scope) in dirs {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".conf") && !found.contains_key(&name) {
                let p = entry.path();
                if p.is_file() || fs::symlink_metadata(&p).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
                    found.insert(
                        name,
                        EnvdFile {
                            path: p,
                            scope,
                        },
                    );
                }
            }
        }
    }

    found
        .into_values()
        .filter(|ef| !is_masked(&ef.path))
        .collect()
}

pub fn merge(
    file_list: &[EnvdFile],
    base: &HashMap<String, String>,
    fallback: Option<&HashMap<String, String>>,
) -> (
    HashMap<String, String>,
    HashMap<String, (PathBuf, FileScope)>,
    HashMap<String, String>,
) {
    let mut env_map = base.clone();
    let mut who = HashMap::new();
    let mut raw = HashMap::new();

    for ef in file_list {
        let text = rules::read_text(&ef.path);
        for a in parse(&text) {
            if let Some(val) = a.value {
                if !rules::name_ok(&a.key) {
                    continue;
                }
                let expanded = expand(&val, &env_map, fallback);
                env_map.insert(a.key.clone(), expanded);
                who.insert(a.key.clone(), (ef.path.clone(), ef.scope));
                raw.insert(a.key, val);
            }
        }
    }
    (env_map, who, raw)
}

pub fn set_in_text(text: &str, name: &str, template: &str) -> Result<String, String> {
    let mut lines: Vec<String> = text.split('\n').map(String::from).collect();
    if text.ends_with('\n') {
        lines.pop();
    }
    let spots: Vec<Assignment> = parse(text).into_iter().filter(|a| a.key == name).collect();
    let new_line = assignment(name, template)?;
    if let Some(last) = spots.last() {
        let mut drop_set: HashSet<usize> = HashSet::new();
        for a in &spots[..spots.len() - 1] {
            for ln in a.start..=a.end {
                drop_set.insert(ln);
            }
        }
        let end_idx = (last.end + 1).min(lines.len());
        let start_idx = last.start.min(end_idx);
        lines.splice(start_idx..end_idx, [new_line]);
        let shift = last.end.saturating_sub(last.start);
        let shifted_drop: HashSet<usize> = drop_set
            .into_iter()
            .map(|d| if d < last.start { d } else { d.saturating_sub(shift) })
            .collect();
        lines = lines
            .into_iter()
            .enumerate()
            .filter(|(i, _)| !shifted_drop.contains(i))
            .map(|(_, l)| l)
            .collect();
    } else {
        lines.push(new_line);
    }
    Ok(format!("{}\n", lines.join("\n")))
}

pub fn remove_in_text(text: &str, name: &str) -> String {
    let mut lines: Vec<String> = text.split('\n').map(String::from).collect();
    if text.ends_with('\n') {
        lines.pop();
    }
    let mut drop_set: HashSet<usize> = HashSet::new();
    for a in parse(text) {
        if a.key == name {
            for ln in a.start..=a.end {
                drop_set.insert(ln);
            }
        }
    }
    let kept: Vec<String> = lines
        .into_iter()
        .enumerate()
        .filter(|(i, _)| !drop_set.contains(i))
        .map(|(_, l)| l)
        .collect();
    if kept.is_empty() {
        String::new()
    } else {
        format!("{}\n", kept.join("\n"))
    }
}

// ---------------------------------------------------------------------------
// envmodel: user_rows, system_rows, sources, EnvPlan, backup & write
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvRow {
    pub name: String,
    pub template: String,
    pub value: String,
    pub source: String,
    pub path: String,
    pub scope: String,
    pub editable: bool,
    pub why: String,
    pub note: String,
    pub shadowed: Vec<String>,
}

fn last_template(path: &Path, name: &str) -> String {
    let mut t = String::new();
    for a in parse(&rules::read_text(path)) {
        if a.key == name {
            if let Some(v) = a.value {
                t = v;
            }
        }
    }
    t
}

pub fn user_rows(
    session_env: &HashMap<String, String>,
    user: Option<&Path>,
    system: &[&str],
) -> Vec<EnvRow> {
    let fl = files(user, system);
    let (merged, who, _) = merge(&fl, &HashMap::new(), Some(session_env));
    let mut setters: HashMap<String, Vec<(PathBuf, FileScope)>> = HashMap::new();
    for ef in &fl {
        for a in parse(&rules::read_text(&ef.path)) {
            if a.value.is_some() && rules::name_ok(&a.key) {
                setters
                    .entry(a.key)
                    .or_default()
                    .push((ef.path.clone(), ef.scope));
            }
        }
    }

    let mut rows = Vec::new();
    let mut have = HashSet::new();
    let mut who_keys: Vec<&String> = who.keys().collect();
    who_keys.sort();
    for name in who_keys {
        let (final_path, final_scope) = &who[name];
        let users: Vec<PathBuf> = setters
            .get(name)
            .into_iter()
            .flatten()
            .filter(|(_, s)| *s == FileScope::User)
            .map(|(p, _)| p.clone())
            .collect();
        if users.is_empty() {
            continue;
        }
        let last_user = users.last().unwrap();
        let own = is_own(last_user);
        let base_name = last_user
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut row = EnvRow {
            name: name.clone(),
            template: last_template(last_user, name),
            value: merged.get(name).cloned().unwrap_or_default(),
            source: if own {
                String::new()
            } else {
                format!("{base_name} (yours)")
            },
            path: last_user.to_string_lossy().into_owned(),
            scope: "user".to_string(),
            editable: true,
            why: String::new(),
            note: if *final_scope == FileScope::System {
                format!(
                    "{} sets it again after your file, so systemd services get that value",
                    final_path.display()
                )
            } else {
                String::new()
            },
            shadowed: users[..users.len() - 1]
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
        };
        if let Some(owner) = managed_owner(name) {
            row.editable = false;
            row.why = format!("Managed by {owner}");
        }
        have.insert(name.clone());
        rows.push(row);
    }

    let xsessionrc = home_dir().join(".xsessionrc").to_string_lossy().into_owned();
    for &name in rules::SCALE_NAMES {
        if !have.contains(name) {
            if let Some(val) = session_env.get(name) {
                rows.push(EnvRow {
                    name: name.to_string(),
                    template: val.clone(),
                    value: val.clone(),
                    source: "~/.xsessionrc".to_string(),
                    path: xsessionrc.clone(),
                    scope: "user".to_string(),
                    editable: false,
                    why: format!("Managed by {}", managed_owner(name).unwrap_or(SCALE_OWNER)),
                    note: String::new(),
                    shadowed: Vec::new(),
                });
            }
        }
    }

    rows.sort_by(|a, b| a.name.to_uppercase().cmp(&b.name.to_uppercase()));
    rows
}

pub fn system_rows(
    session_env: &HashMap<String, String>,
    environment: &Path,
    system: &[&str],
) -> Vec<EnvRow> {
    let mut rows = Vec::new();
    let mut have = HashSet::new();
    let env_str = environment.to_string_lossy().into_owned();
    for (name, value) in rules::environment_values(&rules::read_text(environment)) {
        have.insert(name.clone());
        rows.push(EnvRow {
            name,
            template: value.clone(),
            value,
            source: String::new(),
            path: env_str.clone(),
            scope: "system".to_string(),
            editable: true,
            why: String::new(),
            note: String::new(),
            shadowed: Vec::new(),
        });
    }

    let real_etc = fs::canonicalize(environment).unwrap_or_else(|_| environment.to_path_buf());
    for ef in files(Some(Path::new("/nonexistent-nfua-sysprop")), system) {
        let real_p = fs::canonicalize(&ef.path).unwrap_or_else(|_| ef.path.clone());
        if real_p == real_etc {
            continue;
        }
        for a in parse(&rules::read_text(&ef.path)) {
            let Some(val) = a.value else { continue };
            if !rules::name_ok(&a.key) || have.contains(&a.key) {
                continue;
            }
            have.insert(a.key.clone());
            let p_str = ef.path.to_string_lossy().into_owned();
            rows.push(EnvRow {
                name: a.key,
                value: expand(&val, &HashMap::new(), Some(session_env)),
                template: val,
                source: p_str.clone(),
                path: p_str.clone(),
                scope: "system".to_string(),
                editable: false,
                why: format!(
                    "From the package file {p_str}: set a system variable of the same name to override it"
                ),
                note: String::new(),
                shadowed: Vec::new(),
            });
        }
    }

    for &(name, where_str) in LOGIN_SOURCES {
        if have.contains(name)
            || !session_env.contains_key(name)
            || matches!(name, "PWD" | "SHLVL" | "_" | "OLDPWD")
        {
            continue;
        }
        if !(rules::is_session_name(name)
            || matches!(name, "DESKTOP_SESSION" | "GDMSESSION" | "LANG" | "LANGUAGE"))
        {
            continue;
        }
        let val = session_env[name].clone();
        rows.push(EnvRow {
            name: name.to_string(),
            template: val.clone(),
            value: val,
            source: where_str.to_string(),
            path: String::new(),
            scope: "session".to_string(),
            editable: false,
            why: format!("Set by {where_str}"),
            note: String::new(),
            shadowed: Vec::new(),
        });
    }

    rows.sort_by(|a, b| a.name.to_uppercase().cmp(&b.name.to_uppercase()));
    rows
}

pub fn sources(session_env: &HashMap<String, String>) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = session_env
        .keys()
        .map(|k| (k.clone(), Vec::new()))
        .collect();
    for &(n, where_str) in LOGIN_SOURCES {
        if let Some(list) = out.get_mut(n) {
            list.push(where_str.to_string());
        }
    }
    let home = home_dir();
    let home_prefix = format!("{}/", home.display());
    let mut scan_files: Vec<PathBuf> = vec![
        home.join(".xsessionrc"),
        home.join(".profile"),
        home.join(".bash_profile"),
        home.join(".bashrc"),
        PathBuf::from("/etc/profile"),
        PathBuf::from("/etc/environment"),
    ];
    let dir_globs: &[(&Path, Option<&str>)] = &[
        (Path::new("/etc/profile.d"), Some(".sh")),
        (Path::new("/etc/X11/Xsession.d"), None),
        (Path::new("/etc/environment.d"), Some(".conf")),
        (Path::new("/usr/lib/environment.d"), Some(".conf")),
    ];
    let user_envd = user_dir();
    let mut all_dirs: Vec<(PathBuf, Option<&str>)> = dir_globs
        .iter()
        .map(|(d, ext)| (d.to_path_buf(), *ext))
        .collect();
    all_dirs.push((user_envd, Some(".conf")));

    for (dir, suffix) in all_dirs {
        if let Ok(rd) = fs::read_dir(dir) {
            let mut entries: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_file()
                        && suffix
                            .map(|s| p.to_string_lossy().ends_with(s))
                            .unwrap_or(true)
                })
                .collect();
            entries.sort();
            scan_files.extend(entries);
        }
    }

    for p in scan_files {
        if !p.is_file() {
            continue;
        }
        let text = rules::read_text(&p);
        let p_str = p.to_string_lossy().into_owned();
        let shown = if let Some(rest) = p_str.strip_prefix(&home_prefix) {
            format!("~/{rest}")
        } else {
            p_str
        };
        for line in text.lines() {
            let trimmed = line.trim_start();
            if trimmed.starts_with('#') {
                continue;
            }
            for (name, list) in out.iter_mut() {
                let assign_pat = format!("{name}=");
                if trimmed.contains(&assign_pat) {
                    if !list.contains(&shown) {
                        list.push(shown.clone());
                    }
                }
            }
        }
    }

    for list in out.values_mut() {
        if list.is_empty() {
            list.push("a program started before this one (not in any sign-in file)".to_string());
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Atomic user file writes with backups + test harness fence
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct EnvPlan {
    pub user_dir: PathBuf,
    pub user_texts: BTreeMap<PathBuf, String>,
    pub sys_set: BTreeMap<String, String>,
    pub sys_remove: Vec<String>,
}

impl EnvPlan {
    pub fn new(user: Option<PathBuf>) -> Self {
        Self {
            user_dir: user.unwrap_or_else(user_dir),
            user_texts: BTreeMap::new(),
            sys_set: BTreeMap::new(),
            sys_remove: Vec::new(),
        }
    }

    fn text_for(&self, path: &Path) -> String {
        if let Some(t) = self.user_texts.get(path) {
            return t.clone();
        }
        let t = rules::read_text(path);
        if t.is_empty() && is_own(path) {
            return OWN_HEADER.to_string();
        }
        t
    }

    pub fn set_user(&mut self, name: &str, template: &str, path: Option<PathBuf>) -> Result<(), String> {
        let p = path.unwrap_or_else(|| own_path(Some(&self.user_dir)));
        let updated = set_in_text(&self.text_for(&p), name, template)?;
        self.user_texts.insert(p, updated);
        Ok(())
    }

    pub fn remove_user(&mut self, name: &str, paths_list: &[PathBuf]) {
        for p in paths_list {
            let updated = remove_in_text(&self.text_for(p), name);
            self.user_texts.insert(p.clone(), updated);
        }
    }

    pub fn set_system(&mut self, name: &str, value: &str) {
        self.sys_remove.retain(|n| n != name);
        self.sys_set.insert(name.to_string(), value.to_string());
    }

    pub fn remove_system(&mut self, name: &str) {
        self.sys_set.remove(name);
        if !self.sys_remove.iter().any(|n| n == name) {
            self.sys_remove.push(name.to_string());
        }
    }

    pub fn user_changes(&self) -> BTreeMap<PathBuf, String> {
        self.user_texts
            .iter()
            .filter(|(p, t)| *t != &rules::read_text(p))
            .map(|(p, t)| (p.clone(), t.clone()))
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.user_changes().is_empty() && self.sys_set.is_empty() && self.sys_remove.is_empty()
    }
}

fn real_passwd_home() -> Option<PathBuf> {
    // SAFETY: `getuid` and `getpwuid` return a process-local passwd pointer valid until next call.
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if pw.is_null() || (*pw).pw_dir.is_null() {
            return None;
        }
        let s = std::ffi::CStr::from_ptr((*pw).pw_dir)
            .to_string_lossy()
            .into_owned();
        Some(PathBuf::from(s))
    }
}

/// Never allow writing into the real passwd home while running inside a test harness.
pub fn fence(targets: &[PathBuf]) -> Result<(), String> {
    let in_test = env::var_os("NFUA_HIDDEN_DISPLAY").is_some()
        || env::var_os("NFUA_HARNESS").is_some()
        || env::var_os("NFUA_NO_BUS").is_some()
        || env::var_os("NFUA_COMMON_RESTART_TEST").is_some();
    if !in_test {
        return Ok(());
    }
    let Some(real_home) = real_passwd_home() else {
        return Ok(());
    };
    let r = fs::canonicalize(&real_home).unwrap_or(real_home);
    let cache = r.join(".cache");
    for p in targets {
        let q = p
            .parent()
            .and_then(|par| fs::canonicalize(par).ok())
            .map(|par| par.join(p.file_name().unwrap_or_default()))
            .unwrap_or_else(|| p.clone());
        if q.starts_with(&r) && !q.starts_with(&cache) {
            return Err(format!(
                "test harness: refusing to write {} in the real home",
                p.display()
            ));
        }
    }
    Ok(())
}

fn backups_dir() -> PathBuf {
    paths::app_dir(XdgKind::Data, "sysprop")
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Data).join("nfua").join("sysprop"))
        .join("backups")
}

fn timestamp_slug() -> String {
    let mut t: libc::time_t = 0;
    unsafe {
        libc::time(&mut t);
    }
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&t, &mut tm);
    }
    format!(
        "{:04}-{:02}-{:02}T{:02}-{:02}-{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

pub fn backup_user_file(path: &Path) -> Result<PathBuf, String> {
    let d = backups_dir();
    fs::create_dir_all(&d).map_err(|e| e.to_string())?;
    // Backups can hold tokens / passwords stored as variables: owner-only.
    let _ = fs::set_permissions(&d, fs::Permissions::from_mode(0o700));
    let base = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "env.conf".into());
    let stamp = timestamp_slug();
    let mut dest = d.join(format!("{base}.{stamp}"));
    let mut n = 1usize;
    while dest.exists() {
        n += 1;
        dest = d.join(format!("{base}.{stamp}-{n}"));
    }
    fs::copy(path, &dest).map_err(|e| e.to_string())?;
    let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o600));

    let prefix = format!("{base}.");
    if let Ok(rd) = fs::read_dir(&d) {
        let mut olds: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|s| s.to_str())
                    .map(|s| s.starts_with(&prefix))
                    .unwrap_or(false)
            })
            .collect();
        olds.sort();
        if olds.len() > KEEP_BACKUPS {
            for old in &olds[..olds.len() - KEEP_BACKUPS] {
                let _ = fs::remove_file(old);
            }
        }
    }
    Ok(dest)
}

pub fn write_user(changes: &BTreeMap<PathBuf, String>) -> Result<Vec<(PathBuf, Option<PathBuf>)>, String> {
    let keys: Vec<PathBuf> = changes.keys().cloned().collect();
    fence(&keys)?;
    let mut done = Vec::new();
    for (path, text) in changes {
        let bk = if path.exists() {
            Some(backup_user_file(path)?)
        } else {
            None
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let tmp = PathBuf::from(format!("{}.nfua-sysprop-tmp", path.display()));
        if text.trim().is_empty() {
            if path.exists() && is_own(path) {
                fs::remove_file(path).map_err(|e| e.to_string())?;
            } else if path.exists() {
                fs::write(&tmp, text).map_err(|e| e.to_string())?;
                fs::rename(&tmp, path).map_err(|e| e.to_string())?;
            }
            done.push((path.clone(), bk));
            continue;
        }
        write_atomic(path, &tmp, text)?;
        done.push((path.clone(), bk));
    }
    Ok(done)
}

/// Replace `path` with `text` through `tmp` + rename. New files are owner-only (they may hold
/// tokens or passwords); an existing file keeps its mode. The temp file is created fresh with
/// `O_NOFOLLOW`, so a planted symlink at the temp path is never written through.
fn write_atomic(path: &Path, tmp: &Path, text: &str) -> Result<(), String> {
    let mode = fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o777)
        .unwrap_or(0o600);
    {
        // Never follow a planted symlink at the temp path, and never expose the text
        // through a wider mode while it is being written.
        let _ = fs::remove_file(tmp);
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(tmp)
            .map_err(|e| e.to_string())?;
        f.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
    }
    let _ = fs::set_permissions(tmp, fs::Permissions::from_mode(mode));
    fs::rename(tmp, path).map_err(|e| e.to_string())?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Sign-in importer (signin.py 1:1)
// ---------------------------------------------------------------------------

const PATH_SENTINEL: &str = "\x01nfua-sysprop-current-path\x01";

#[derive(Debug, Clone, Serialize)]
pub struct SigninImport {
    pub import_all: bool,
    pub export: Vec<String>,
    pub exports_map: BTreeMap<String, String>,
    pub skipped: BTreeMap<String, String>,
    pub path_before: Vec<String>,
    pub path_after: Vec<String>,
}

fn skip_reason(name: &str) -> Option<&'static str> {
    if rules::is_session_name(name) {
        return Some("session");
    }
    if rules::SCALE_NAMES.contains(&name) {
        return Some("scale");
    }
    None
}

fn in_signin_scope(path: &Path, scope: FileScope, import_all: bool) -> bool {
    scope == FileScope::User && (import_all || is_own(path))
}

pub fn signin_compute(
    session_env: &HashMap<String, String>,
    import_all: bool,
    user: Option<&Path>,
) -> SigninImport {
    let fl = files(user, SYSTEM_DIRS);
    let (merged, who, _) = merge(&fl, &HashMap::new(), Some(session_env));
    let mut exports_map = BTreeMap::new();
    let mut skipped = BTreeMap::new();

    for (name, (path, scope)) in &who {
        if !in_signin_scope(path, *scope, import_all) {
            continue;
        }
        if let Some(why) = skip_reason(name) {
            skipped.insert(name.clone(), why.to_string());
            continue;
        }
        if name == "PATH" {
            continue;
        }
        if let Some(val) = merged.get(name) {
            if session_env.get(name) != Some(val) {
                exports_map.insert(name.clone(), val.clone());
            }
        }
    }

    // PATH handling: never replace current PATH
    let mut cur = PATH_SENTINEL.to_string();
    let mut seen_path = false;
    for ef in &fl {
        if !in_signin_scope(&ef.path, ef.scope, import_all) {
            continue;
        }
        for a in parse(&rules::read_text(&ef.path)) {
            if a.key != "PATH" {
                continue;
            }
            let Some(val) = a.value else { continue };
            seen_path = true;
            let mut single = HashMap::new();
            single.insert("PATH".to_string(), cur.clone());
            let mut expanded = expand(&val, &single, Some(session_env));
            if !expanded.contains(PATH_SENTINEL) {
                expanded = format!("{cur}:{expanded}");
            }
            cur = expanded;
        }
    }

    let mut path_before = Vec::new();
    let mut path_after = Vec::new();
    if seen_path {
        let (b_raw, a_raw) = cur.split_once(PATH_SENTINEL).unwrap_or(("", ""));
        let current: Vec<String> = session_env
            .get("PATH")
            .map(|p| p.split(':').filter(|s| !s.is_empty()).map(String::from).collect())
            .unwrap_or_default();
        let have: BTreeSet<&str> = current.iter().map(String::as_str).collect();
        let mut seen_b = HashSet::new();
        for p in b_raw.split(':').filter(|s| !s.is_empty()) {
            if !have.contains(p) && seen_b.insert(p.to_string()) {
                path_before.push(p.to_string());
            }
        }
        let mut seen_a = HashSet::new();
        for p in a_raw.split(':').filter(|s| !s.is_empty()) {
            if !have.contains(p) && !seen_b.contains(p) && seen_a.insert(p.to_string()) {
                path_after.push(p.to_string());
            }
        }
        if !path_before.is_empty() || !path_after.is_empty() {
            let mut joined = Vec::new();
            joined.extend(path_before.iter().cloned());
            joined.extend(current);
            joined.extend(path_after.iter().cloned());
            exports_map.insert("PATH".to_string(), joined.join(":"));
        }
    }

    let export = exports_map.keys().cloned().collect();
    SigninImport {
        import_all,
        export,
        exports_map,
        skipped,
        path_before,
        path_after,
    }
}

pub fn sh_quote(v: &str) -> String {
    format!("'{}'", v.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_and_expand_systemd_rules() {
        let text = "# comment\nFOO=bar\nQUOTED=\"hello \\\"world\\\"\"\nEMPTY=\nPATH=${PATH}:/opt/bin\n";
        let parsed = parse(text);
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[0].key, "FOO");
        assert_eq!(parsed[0].value.as_deref(), Some("bar"));
        assert_eq!(parsed[1].value.as_deref(), Some("hello \"world\""));
        assert_eq!(parsed[2].value, None);
        assert_eq!(parsed[3].value.as_deref(), Some("${PATH}:/opt/bin"));

        let mut fb = HashMap::new();
        fb.insert("PATH".into(), "/usr/bin:/bin".into());
        assert_eq!(
            expand("${PATH}:/opt/bin:$$:${UNSET:-fallback}", &HashMap::new(), Some(&fb)),
            "/usr/bin:/bin:/opt/bin:$:fallback"
        );
    }

    #[test]
    fn test_percent_to_template_and_quote_roundtrip() {
        assert_eq!(percent_to_template("%HOME%/bin"), "${HOME}/bin");
        let q = quote("hello world").unwrap();
        let parsed = parse(&format!("X={q}\n"));
        assert_eq!(parsed[0].value.as_deref(), Some("hello world"));
    }

    #[test]
    fn test_set_and_remove_in_text() {
        let orig = "# header\nA=1\nB=2\n";
        let updated = set_in_text(orig, "A", "42").unwrap();
        assert_eq!(updated, "# header\nA=42\nB=2\n");
        let added = set_in_text(&updated, "C", "three").unwrap();
        assert_eq!(added, "# header\nA=42\nB=2\nC=three\n");
        let removed = remove_in_text(&added, "B");
        assert_eq!(removed, "# header\nA=42\nC=three\n");
    }

    #[test]
    fn test_signin_never_replaces_path_and_skips_session() {
        let tmp = env::temp_dir().join(format!("nfua-sysprop-envd-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        fs::write(
            tmp.join(OWN_FILE),
            "MY_VAR=hello\nDISPLAY=:99\nPATH=/my/before:${PATH}:/my/after\n",
        )
        .unwrap();

        let mut env_map = HashMap::new();
        env_map.insert("PATH".into(), "/usr/bin:/bin".into());
        env_map.insert("DISPLAY".into(), ":1".into());
        let imp = signin_compute(&env_map, true, Some(&tmp));
        assert_eq!(imp.exports_map.get("MY_VAR").map(String::as_str), Some("hello"));
        assert_eq!(
            imp.exports_map.get("PATH").map(String::as_str),
            Some("/my/before:/usr/bin:/bin:/my/after")
        );
        assert_eq!(imp.skipped.get("DISPLAY").map(String::as_str), Some("session"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn user_files_are_written_owner_only_and_never_through_a_symlink() {
        let tmp = env::temp_dir().join(format!("nfua-sysprop-envd-atomic-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let target = tmp.join("50-test.conf");
        let staging = tmp.join("50-test.conf.nfua-sysprop-tmp");
        // A planted symlink at the temp path must not redirect the write.
        let victim = tmp.join("victim");
        fs::write(&victim, "keep").unwrap();
        std::os::unix::fs::symlink(&victim, &staging).unwrap();
        write_atomic(&target, &staging, "API_TOKEN=abc\n").unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
        assert_eq!(fs::read_to_string(&target).unwrap(), "API_TOKEN=abc\n");
        assert_eq!(fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o600);
        // An existing file keeps the mode its owner chose.
        fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
        write_atomic(&target, &staging, "A=1\n").unwrap();
        assert_eq!(fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o640);
        assert!(!staging.exists());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn hostile_env_files_parse_without_panics() {
        let long = "X".repeat(200_000);
        let cases = [
            String::new(),
            "=\n".into(),
            "A\n".into(),
            "A=\"unterminated\n".into(),
            "A=${\n".into(),
            "A=$\n".into(),
            "A=${B:-${C\n".into(),
            "A=\\\n".into(),
            "\u{0}\u{1}=\u{7f}\n".into(),
            format!("{long}={long}\n"),
            "A='x\nB=2\n".into(),
            "ПРИВІТ=ґ\n".into(),
        ];
        for text in &cases {
            let parsed = parse(text);
            for a in &parsed {
                let _ = set_in_text(text, &a.key, "v");
                let _ = remove_in_text(text, &a.key);
            }
            let _ = set_in_text(text, "NEW", "value with spaces $HOME");
        }
    }
}
