//! Shell action catalog, window manager action labels, watchers list, and installed `.desktop`
//! program lookup. 1:1 port of `nfua_keybinder/catalog.py`.

use crate::names;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const ACTIONS_JSON: &str = include_str!("../data/actions.json");
const WM_ACTIONS_JSON: &str = include_str!("../data/wm-actions.json");
const WATCHERS_JSON: &str = include_str!("../data/watchers.json");

#[derive(Debug, Clone, Deserialize)]
pub struct ShellAction {
    pub id: String,
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub label: String,
}

#[derive(Debug, Deserialize)]
struct ActionsFile {
    actions: Vec<ShellAction>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WmActionsFile {
    pub actions: BTreeMap<String, String>,
    #[serde(default)]
    pub modal: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WatcherBindingSpec {
    pub mods: Option<Vec<String>>,
    pub chord: Option<Vec<String>>,
    pub keysym: Option<String>,
    pub trigger: Option<String>,
    pub shell: Option<String>,
    pub label: Option<String>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WatcherSpec {
    pub id: String,
    pub program: String,
    pub source: String,
    pub kind: Option<String>,
    #[serde(default)]
    pub planned: bool,
    pub bindings: Vec<WatcherBindingSpec>,
}

#[derive(Debug, Deserialize)]
struct WatchersFile {
    watchers: Vec<WatcherSpec>,
}

pub fn actions_list() -> &'static [ShellAction] {
    static LIST: OnceLock<Vec<ShellAction>> = OnceLock::new();
    LIST.get_or_init(|| {
        serde_json::from_str::<ActionsFile>(ACTIONS_JSON)
            .map(|f| f.actions)
            .unwrap_or_default()
    })
}

pub fn wm_data() -> &'static WmActionsFile {
    static DATA: OnceLock<WmActionsFile> = OnceLock::new();
    DATA.get_or_init(|| {
        serde_json::from_str::<WmActionsFile>(WM_ACTIONS_JSON).unwrap_or(WmActionsFile {
            actions: BTreeMap::new(),
            modal: Vec::new(),
        })
    })
}

pub fn watchers_list() -> &'static [WatcherSpec] {
    static LIST: OnceLock<Vec<WatcherSpec>> = OnceLock::new();
    LIST.get_or_init(|| {
        serde_json::from_str::<WatchersFile>(WATCHERS_JSON)
            .map(|f| f.watchers)
            .unwrap_or_default()
    })
}

/// POSIX-like shell splitter (`shlex.split` compatible).
pub fn shlex_split(cmd: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some('\'') => {
                if c == '\'' {
                    quote = None;
                } else {
                    cur.push(c);
                }
            }
            Some('"') => {
                if c == '"' {
                    quote = None;
                } else if c == '\\' {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                } else {
                    cur.push(c);
                }
            }
            None => {
                if c.is_whitespace() {
                    if in_word {
                        words.push(std::mem::take(&mut cur));
                        in_word = false;
                    }
                } else if c == '\'' || c == '"' {
                    quote = Some(c);
                    in_word = true;
                } else if c == '\\' {
                    in_word = true;
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                } else {
                    in_word = true;
                    cur.push(c);
                }
            }
            _ => {}
        }
    }
    if in_word {
        words.push(cur);
    }
    words
}

pub fn shlex_join(parts: &[String]) -> String {
    parts
        .iter()
        .map(|s| {
            if s.is_empty() {
                "''".to_string()
            } else if s
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c))
            {
                s.clone()
            } else {
                format!("'{}'", s.replace('\'', "'\"'\"'"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_env_assign(w: &str) -> bool {
    if let Some((k, _)) = w.split_once('=') {
        let mut chars = k.chars();
        if let Some(first) = chars.next() {
            return (first.is_ascii_alphabetic() || first == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
        }
    }
    false
}

fn is_skip_wrapper(base: &str) -> bool {
    if matches!(base, "env" | "nice" | "ionice" | "setsid" | "exec" | "nohup" | "bash" | "sh") {
        return true;
    }
    if let Some(rest) = base.strip_prefix("python") {
        return rest.chars().all(|c| c.is_ascii_digit() || c == '.');
    }
    false
}

pub fn program_and_args(command: &str) -> (Option<String>, Vec<String>) {
    let words = shlex_split(command);
    let mut i = 0usize;
    let mut wrapper = false;
    while i < words.len() {
        let w = &words[i];
        if is_env_assign(w) {
            i += 1;
            continue;
        }
        let base = Path::new(w)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(w);
        if is_skip_wrapper(base) {
            wrapper = true;
            i += 1;
            continue;
        }
        if wrapper && w.starts_with('-') {
            i += 1;
            continue;
        }
        break;
    }
    if i >= words.len() {
        return (None, Vec::new());
    }
    let w = &words[i];
    let mut base = Path::new(w)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(w)
        .to_string();
    if matches!(base.as_str(), "run.py" | "main.py" | "app.py") && w.contains('/') {
        if let Some(parent) = Path::new(w).parent().and_then(|p| p.file_name()).and_then(|s| s.to_str()) {
            base = parent.to_string();
        }
    } else if let Some(stripped) = base.strip_suffix(".py") {
        base = stripped.to_string();
    }
    let canon = names::canonical(&base);
    (Some(canon), words[i + 1..].to_vec())
}

pub fn shell_action(command: &str) -> Option<&'static ShellAction> {
    let (Some(prog), args) = program_and_args(command) else {
        return None;
    };
    let mut best: Option<&ShellAction> = None;
    let mut best_len: isize = -1;
    for a in actions_list() {
        if a.program != prog {
            continue;
        }
        if args.len() >= a.args.len()
            && args[..a.args.len()] == a.args[..]
            && (a.args.len() as isize) > best_len
        {
            best = Some(a);
            best_len = a.args.len() as isize;
        }
    }
    best
}

pub fn action_by_id(aid: &str) -> Option<&'static ShellAction> {
    actions_list().iter().find(|a| a.id == aid)
}

pub fn wm_label(action: &str) -> String {
    let d = wm_data();
    if let Some(lbl) = d.actions.get(action) {
        return lbl.clone();
    }
    if let Some(rest) = action.strip_prefix("workspace_") {
        if let Some(num) = rest.strip_suffix("_key") {
            if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) {
                return format!("Go to desktop {num}");
            }
        }
    }
    if let Some(rest) = action.strip_prefix("move_window_workspace_") {
        if let Some(num) = rest.strip_suffix("_key") {
            if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) {
                return format!("Move window to desktop {num}");
            }
        }
    }
    let clean = action.replace("_key", "").replace('_', " ");
    let mut chars = clean.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

pub fn wm_modal(action: &str) -> bool {
    wm_data().modal.iter().any(|m| m == action)
}

#[derive(Debug, Clone)]
pub struct DesktopProgram {
    pub id: String,
    pub name: String,
    pub exec: String,
    pub program: Option<String>,
    pub hidden: bool,
}

fn application_dirs() -> Vec<PathBuf> {
    let data_home = env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/tmp"))
                .join(".local/share")
        });
    let data_dirs_raw = env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    let mut dirs = vec![data_home];
    for d in data_dirs_raw.split(':').filter(|s| !s.is_empty()) {
        dirs.push(PathBuf::from(d));
    }
    dirs.into_iter().map(|d| d.join("applications")).collect()
}

fn read_desktop_entry(path: &Path) -> Option<HashMap<String, String>> {
    let raw = fs::read_to_string(path).ok()?;
    let mut out = HashMap::new();
    let mut group = String::new();
    for line in raw.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            group = t.to_string();
            continue;
        }
        if group == "[Desktop Entry]" {
            if let Some((k, v)) = t.split_once('=') {
                out.entry(k.trim().to_string())
                    .or_insert_with(|| v.trim().to_string());
            }
        }
    }
    Some(out)
}

fn strip_field_codes(exec: &str) -> String {
    let mut out = String::with_capacity(exec.len());
    let chars: Vec<char> = exec.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '%'
            && i + 1 < chars.len()
            && "fFuUdDnNickvm".contains(chars[i + 1])
        {
            while out.ends_with(' ') {
                out.pop();
            }
            i += 2;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out.trim().to_string()
}

fn collect_desktop_files(base: &Path, dir: &Path, seen: &mut HashSet<String>, out: &mut Vec<DesktopProgram>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            collect_desktop_files(base, &p, seen, out);
        } else if p.extension().and_then(|s| s.to_str()) == Some("desktop") {
            let rel = p.strip_prefix(base).unwrap_or(&p);
            let did = rel.to_string_lossy().replace('/', "-");
            if !seen.insert(did.clone()) {
                continue;
            }
            let Some(e) = read_desktop_entry(&p) else {
                continue;
            };
            if e.get("Type").map(String::as_str).unwrap_or("Application") != "Application" {
                continue;
            }
            let Some(raw_exec) = e.get("Exec").filter(|s| !s.is_empty()) else {
                continue;
            };
            let exe = strip_field_codes(raw_exec);
            let (prog, _) = program_and_args(&exe);
            let hidden = e.get("NoDisplay").map(String::as_str) == Some("true")
                || e.get("Hidden").map(String::as_str) == Some("true");
            out.push(DesktopProgram {
                name: e.get("Name").cloned().unwrap_or_else(|| did.clone()),
                id: did,
                exec: exe,
                program: prog,
                hidden,
            });
        }
    }
}

pub fn scan_programs() -> Vec<DesktopProgram> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for d in application_dirs() {
        if d.is_dir() {
            collect_desktop_files(&d, &d, &mut seen, &mut out);
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn norm_cmd(cmd: &str) -> String {
    shlex_split(cmd).join(" ")
}

pub fn program_label(command: &str, programs: &[DesktopProgram]) -> (String, Option<String>) {
    let n = norm_cmd(command);
    let (prog, args) = program_and_args(command);
    if matches!(
        prog.as_deref(),
        Some("xdg-open" | "gio" | "kde-open" | "exo-open")
    ) && !args.is_empty()
    {
        let target = percent_decode(args.last().unwrap());
        let shown = if target.chars().count() <= 60 {
            target
        } else {
            let cut: String = target.chars().take(57).collect();
            format!("{cut}...")
        };
        return (format!("Open {shown}"), None);
    }

    let mut same_prog: Vec<&DesktopProgram> = Vec::new();
    for p in programs {
        if norm_cmd(&p.exec) == n {
            return (p.name.clone(), Some(p.id.clone()));
        }
        if prog.is_some() && p.program == prog {
            same_prog.push(p);
        }
    }

    let visible: Vec<&DesktopProgram> = {
        let v: Vec<&DesktopProgram> = same_prog.iter().copied().filter(|p| !p.hidden).collect();
        if v.is_empty() {
            same_prog
        } else {
            v
        }
    };
    let plain: Vec<&DesktopProgram> = {
        let p: Vec<&DesktopProgram> = visible
            .iter()
            .copied()
            .filter(|pr| program_and_args(&pr.exec).1.is_empty())
            .collect();
        if p.is_empty() {
            visible.clone()
        } else {
            p
        }
    };
    if !plain.is_empty() && args.is_empty() {
        return (plain[0].name.clone(), Some(plain[0].id.clone()));
    }
    let strictly_plain: Vec<&DesktopProgram> = visible
        .iter()
        .copied()
        .filter(|pr| program_and_args(&pr.exec).1.is_empty())
        .collect();
    if strictly_plain.len() == 1 {
        return (
            format!("{} {}", strictly_plain[0].name, args.join(" ")),
            Some(strictly_plain[0].id.clone()),
        );
    }
    match prog {
        None => (command.to_string(), None),
        Some(p) => {
            if args.is_empty() {
                (p, None)
            } else {
                (format!("{p} {}", args.join(" ")).trim().to_string(), None)
            }
        }
    }
}
