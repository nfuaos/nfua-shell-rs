//! Full 1:1 command resolver & detached launcher matching `nfua-run/resolver.py` and `launch.py`.
//!
//! Resolution order:
//! 1. `%NAME%` variable expansion, drive-letter guard, SMB UNC (`\\server\share`), `file://`, `scheme:`
//! 2. Paths (whole line with spaces allowed, `~` / `$VAR` expansion, `\` -> `/` fallback)
//! 3. Power-word interception (never runs raw poweroff/reboot — opens Shut Down box)
//! 4. Familiar names (`names.toml` + `~/.config/nfua/run/names.toml`: `ms-settings:`, `shell:`,
//!    `cmd`, `calc`, `notepad`, `mspaint`/`paint`, `taskmgr`, `regedit`, `*.msc`, `*.cpl`, `control ...`)
//! 5. URLs (`http://`, `https://`, `www.*`, `localhost`, IPv4, known TLDs)
//! 6. Shell lines (pipes, `&&`, `;`, redirects, globs)
//! 7. `.desktop` launchers (`id`, `Name=`, plain `Exec`)
//! 8. Commands on `$PATH` (GUI vs console auto-detection -> terminal wrapping)
//! 9. Bare file or folder inside `$HOME`
//! 10. Not found error result (`'<name>' was not found. Check the spelling of the name and try again.`)

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::toml_mini;

pub const SHIPPED_NAMES_TOML: &str = include_str!("../assets/names.toml");

const POWER_WORDS: &[&str] = &[
    "shutdown",
    "poweroff",
    "reboot",
    "halt",
    "xfce4-session-logout",
    "pm-suspend",
    "pm-hibernate",
    "pm-suspend-hybrid",
    "telinit",
    "logoff",
    "restart",
];

const POWER_VERBS: &[&str] = &[
    "poweroff",
    "reboot",
    "halt",
    "suspend",
    "hibernate",
    "hybrid-sleep",
    "kexec",
    "soft-reboot",
    "suspend-then-hibernate",
    "terminate-user",
    "terminate-session",
    "kill-user",
    "kill-session",
    "isolate",
    "rescue",
    "emergency",
    "default",
    "exit",
];

const POWER_CTL: &[&str] = &["systemctl", "loginctl"];

const WRAPPERS: &[&str] = &[
    "sudo",
    "doas",
    "env",
    "nohup",
    "exec",
    "setsid",
    "nice",
    "ionice",
    "time",
    "command",
    "builtin",
    "timeout",
    "systemd-run",
    "pkexec",
    "stdbuf",
    "chrt",
    "taskset",
    "xargs",
    "watch",
    "flatpak-spawn",
    "run0",
];

const SHELLS: &[&str] = &["sh", "bash", "dash", "zsh", "fish", "ksh"];

const SHELL_WORDS: &[&str] = &[
    "cd", "export", "for", "if", "while", "until", "case", "source", ".", "eval", "set", "unset",
    "read", "echo", "printf", "test", "[", "{", "(", "!", "true", "false", "sleep", "alias",
    "type", "ulimit", "umask", "wait", "trap", "let", "declare", "local",
];

const OPERATORS: &[&str] = &[
    "|", "||", "&&", ";", "&", ";;", "(", ")", "<", ">", ">>", "<<", "<&", ">&", "|&", "&>", "&>>",
    "<<<", ">|",
];

const GUI_LIBS: &[&[u8]] = &[
    b"libX11.so",
    b"libxcb.so",
    b"libgtk-",
    b"libgdk-",
    b"libQt5",
    b"libQt6",
    b"libQt4",
    b"libwayland-client",
    b"libSDL2",
    b"libSDL3",
    b"libSDL-",
    b"libglfw",
    b"libgdk_pixbuf",
    b"libelectron",
    b"libwx_",
];

const GUI_MARKS: &[&[u8]] = &[
    b"PyQt5",
    b"PyQt6",
    b"PySide",
    b"gi.require_version",
    b"from gi.repository",
    b"import tkinter",
    b"from tkinter",
    b"QApplication",
    b"Gtk.",
    b"import wx",
    b"zenity",
    b"yad ",
    b"notify-send",
    b"xdotool",
    b"electron",
    b"QGuiApplication",
    b"java -jar",
    b"wine ",
];

const RESTART_WORDS: &[&str] = &["reboot", "--reboot", "soft-reboot", "kexec", "restart"];
const SIGNOUT_WORDS: &[&str] = &[
    "--logout",
    "logoff",
    "logout",
    "terminate-user",
    "terminate-session",
    "kill-user",
    "kill-session",
    "signout",
];

#[derive(Debug, Clone)]
pub struct DesktopEntry {
    pub id: String,
    pub name: String,
    pub generic_name: String,
    pub keywords: String,
    pub exec: String,
    pub path: String,
    pub terminal: bool,
    pub no_display: bool,
    pub mime_type: String,
}

#[derive(Debug, Clone)]
pub struct ResolveResult {
    pub ok: bool,
    pub kind: String,
    pub text: String,
    pub argv: Vec<String>,
    pub cwd: String,
    pub terminal: bool,
    pub title: String,
    pub message: String,
    pub extra: Map<String, Value>,
}

impl ResolveResult {
    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("ok".into(), json!(self.ok));
        m.insert("kind".into(), json!(self.kind));
        m.insert("text".into(), json!(self.text));
        if self.ok {
            m.insert("argv".into(), json!(self.argv));
            m.insert("cwd".into(), json!(self.cwd));
            m.insert("terminal".into(), json!(self.terminal));
        } else {
            m.insert("title".into(), json!(self.title));
            m.insert("message".into(), json!(self.message));
        }
        for (k, v) in &self.extra {
            m.insert(k.clone(), v.clone());
        }
        Value::Object(m)
    }
}

pub fn real_home_and_user() -> (String, String) {
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null() {
            let dir = if !(*pw).pw_dir.is_null() {
                std::ffi::CStr::from_ptr((*pw).pw_dir)
                    .to_string_lossy()
                    .into_owned()
            } else {
                "/".to_string()
            };
            let name = if !(*pw).pw_name.is_null() {
                std::ffi::CStr::from_ptr((*pw).pw_name)
                    .to_string_lossy()
                    .into_owned()
            } else {
                "user".to_string()
            };
            return (dir, name);
        }
    }
    (
        env::var("HOME").unwrap_or_else(|_| "/".into()),
        env::var("USER").unwrap_or_else(|_| "user".into()),
    )
}

pub struct Context {
    pub env: HashMap<String, String>,
    pub home: String,
    pub app_home: String,
    pub username: String,
    pub table: Map<String, Value>,
    pub fstab: String,
    pub ssh_config: String,
    pub timeout: Duration,
    desktop_cache: Option<Vec<DesktopEntry>>,
    apps_cache: HashMap<String, Option<Vec<String>>>,
}

impl Context {
    pub fn new() -> Self {
        let env_map: HashMap<String, String> = env::vars().collect();
        Self::from_env(env_map, None)
    }

    pub fn from_env(env_map: HashMap<String, String>, names_path: Option<&Path>) -> Self {
        let (real_home, username) = real_home_and_user();
        let home = env_map
            .get("HOME")
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| real_home.clone());

        let shipped_src = names_path
            .and_then(|p| fs::read_to_string(p).ok())
            .or_else(|| {
                env_map
                    .get("NFUA_RUN_NAMES")
                    .filter(|s| !s.is_empty())
                    .and_then(|p| fs::read_to_string(p).ok())
            });
        let mut table = shipped_src
            .as_deref()
            .and_then(|raw| toml_mini::parse_toml(raw).ok())
            .unwrap_or_else(|| {
                toml_mini::parse_toml(SHIPPED_NAMES_TOML).unwrap_or_default()
            });

        // Overlay user ~/.config/nfua/run/names.toml if present
        let xdg_cfg = env_map
            .get("XDG_CONFIG_HOME")
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| format!("{home}/.config"));
        let user_names = PathBuf::from(&xdg_cfg).join("nfua/run/names.toml");
        if let Ok(raw) = fs::read_to_string(&user_names) {
            if let Ok(over) = toml_mini::parse_toml(&raw) {
                toml_mini::merge_tables(&mut table, over);
            }
        }

        // Also add `"paint"` alias for `"paint"` if user types `paint` directly
        if let Some(Value::Object(names_map)) = table.get_mut("names") {
            names_map
                .entry("paint".to_string())
                .or_insert_with(|| json!({"app": "paint", "args": "files"}));
        }

        let fstab = env_map
            .get("NFUA_RUN_FSTAB")
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| "/etc/fstab".into());
        let ssh_config = format!("{home}/.ssh/config");

        Self {
            env: env_map,
            home,
            app_home: real_home,
            username,
            table,
            fstab,
            ssh_config,
            timeout: Duration::from_secs(3),
            desktop_cache: None,
            apps_cache: HashMap::new(),
        }
    }

    pub fn section(&self, name: &str) -> Option<&Map<String, Value>> {
        self.table.get(name).and_then(Value::as_object)
    }

    pub fn xdg_config(&self) -> String {
        self.env
            .get("XDG_CONFIG_HOME")
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| format!("{}/.config", self.home))
    }

    pub fn xdg_data(&self) -> String {
        self.env
            .get("XDG_DATA_HOME")
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| format!("{}/.local/share", self.home))
    }

    pub fn data_dirs(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut add = |d: &str| {
            let norm = normalize_path_str(d);
            if !norm.is_empty() && !out.contains(&norm) {
                out.push(norm);
            }
        };
        add(&self.xdg_data());
        let dirs = self
            .env
            .get("XDG_DATA_DIRS")
            .filter(|s| !s.is_empty())
            .map(String::as_str)
            .unwrap_or("/usr/local/share:/usr/share");
        for d in dirs.split(':') {
            if !d.is_empty() {
                add(d);
            }
        }
        out
    }

    pub fn which(&self, name: &str) -> Option<String> {
        if name.is_empty() {
            return None;
        }
        if name.contains('/') {
            return is_exe(Path::new(name)).then(|| name.to_string());
        }
        let path_var = self
            .env
            .get("PATH")
            .map(String::as_str)
            .unwrap_or("/usr/local/bin:/usr/bin:/bin");
        for dir in path_var.split(':') {
            let d = if dir.is_empty() { "." } else { dir };
            let cand = Path::new(d).join(name);
            if is_exe(&cand) {
                return Some(cand.to_string_lossy().into_owned());
            }
        }
        None
    }

    pub fn user_dir(&self, name: &str) -> Option<String> {
        let p = PathBuf::from(self.xdg_config()).join("user-dirs.dirs");
        if let Ok(raw) = fs::read_to_string(&p) {
            let key = format!("XDG_{name}_DIR");
            for line in raw.lines() {
                if let Some((k, v)) = line.trim().split_once('=') {
                    if k == key {
                        let v = v.trim().trim_matches('"').replace("$HOME", &self.home);
                        if !v.is_empty() {
                            return Some(v);
                        }
                    }
                }
            }
        }
        let default = match name {
            "DESKTOP" => "Desktop",
            "DOWNLOAD" => "Downloads",
            "DOCUMENTS" => "Documents",
            "MUSIC" => "Music",
            "PICTURES" => "Pictures",
            "VIDEOS" => "Videos",
            "TEMPLATES" => "Templates",
            "PUBLICSHARE" => "Public",
            _ => return None,
        };
        Some(format!("{}/{default}", self.home))
    }

    /// Resolve `@cmd:<name>`, `@dir:<name>/<rest>`, or `~/...` words inside `[apps]`.
    fn word(&self, a: &str) -> Option<String> {
        if let Some(rest) = a.strip_prefix("~/") {
            return Some(format!("{}/{}", self.app_home, rest));
        }
        if let Some(cmd) = a.strip_prefix("@cmd:") {
            if let Some(found) = self.which(cmd) {
                return Some(found);
            }
            // Fallback to ~/.local/bin/<cmd> in real home when PATH is minimal
            let local = PathBuf::from(&self.app_home).join(".local/bin").join(cmd);
            if is_exe(&local) {
                return Some(local.to_string_lossy().into_owned());
            }
            return None;
        }
        if let Some(dir_spec) = a.strip_prefix("@dir:") {
            let (app_name, rest) = dir_spec.split_once('/').unwrap_or((dir_spec, ""));
            // Search standard NFUA install locations in real home or /usr/share/nfua
            let bases = [
                PathBuf::from(&self.app_home).join(".local/lib/nfua"),
                PathBuf::from("/usr/lib/nfua"),
                PathBuf::from("/usr/share/nfua"),
            ];
            for base in &bases {
                let p = if rest.is_empty() {
                    base.join(app_name)
                } else {
                    base.join(app_name).join(rest)
                };
                if p.exists() {
                    return Some(p.to_string_lossy().into_owned());
                }
            }
            // Also resolve sibling symlink from ~/.local/bin/<app_name> if it points to a script folder
            let bin_cand = self
                .which(app_name)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(&self.app_home).join(".local/bin").join(app_name));
            if let Ok(real) = fs::canonicalize(&bin_cand) {
                if let Some(parent) = real.parent() {
                    let p = if rest.is_empty() {
                        parent.to_path_buf()
                    } else {
                        parent.join(rest)
                    };
                    if p.exists() {
                        return Some(p.to_string_lossy().into_owned());
                    }
                }
            }
            return None;
        }
        Some(a.to_string())
    }

    pub fn app(&mut self, key: &str) -> Option<Vec<String>> {
        if let Some(cached) = self.apps_cache.get(key) {
            return cached.clone();
        }
        let candidates: Vec<Vec<String>> = self
            .section("apps")
            .and_then(|m| m.get(key))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|row| {
                        row.as_array().map(|items| {
                            items
                                .iter()
                                .filter_map(|x| x.as_str().map(String::from))
                                .collect()
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let mut found: Option<Vec<String>> = None;
        for cand in candidates {
            let mut argv = Vec::with_capacity(cand.len());
            let mut valid = !cand.is_empty();
            for a in &cand {
                if let Some(w) = self.word(a) {
                    argv.push(w);
                } else {
                    valid = false;
                    break;
                }
            }
            if !valid {
                continue;
            }
            let prog = &argv[0];
            let mut ok = if prog.contains('/') {
                is_exe(Path::new(prog))
            } else {
                self.which(prog).is_some()
            };
            if ok && argv.len() > 1 {
                let base = Path::new(prog)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("");
                if base.starts_with("python") && argv[1].ends_with(".py") {
                    ok = Path::new(&argv[1]).is_file();
                }
            }
            if ok {
                found = Some(argv);
                break;
            }
        }
        self.apps_cache.insert(key.to_string(), found.clone());
        found
    }

    pub fn desktop_entries(&mut self) -> &[DesktopEntry] {
        if self.desktop_cache.is_none() {
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            let dirs = self.data_dirs();
            for d in dirs {
                let base = PathBuf::from(&d).join("applications");
                collect_desktop_dir(&base, &base, &mut seen, &mut out, self);
            }
            self.desktop_cache = Some(out);
        }
        self.desktop_cache.as_deref().unwrap_or(&[])
    }

    pub fn entry_for_command(&mut self, name: &str) -> Option<DesktopEntry> {
        let base_name = Path::new(name)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(name);
        let entries = self.desktop_entries().to_vec();
        for e in entries {
            let argv = exec_argv(&e.exec, &[]);
            if let Some(first) = argv.first() {
                let b0 = Path::new(first)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(first);
                if b0 == base_name {
                    return Some(e);
                }
                if b0.starts_with("python") && argv.len() > 1 {
                    let b1 = Path::new(&argv[1])
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or(&argv[1]);
                    if b1 == base_name {
                        return Some(e);
                    }
                }
            }
        }
        None
    }
}

impl Default for Context {
    fn default() -> Self {
        Self::new()
    }
}

fn collect_desktop_dir(
    root: &Path,
    dir: &Path,
    seen: &mut HashSet<String>,
    out: &mut Vec<DesktopEntry>,
    ctx: &Context,
) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            collect_desktop_dir(root, &p, seen, out, ctx);
            continue;
        }
        if p.extension().and_then(|s| s.to_str()) != Some("desktop") {
            continue;
        }
        let Ok(rel) = p.strip_prefix(root) else {
            continue;
        };
        let rel_str = rel.to_string_lossy();
        let Some(stem) = rel_str.strip_suffix(".desktop") else {
            continue;
        };
        let did = stem.replace('/', "-");
        if !seen.insert(did.clone()) {
            continue;
        }
        if let Some(e) = read_desktop(&p, &did, ctx) {
            out.push(e);
        }
    }
}

fn read_desktop(path: &Path, did: &str, ctx: &Context) -> Option<DesktopEntry> {
    let raw = fs::read_to_string(path).ok()?;
    let mut inside = false;
    let mut map: HashMap<String, String> = HashMap::new();
    for line in raw.lines() {
        let l = line.trim();
        if l.starts_with('[') {
            if inside {
                break;
            }
            inside = l == "[Desktop Entry]";
            continue;
        }
        if inside && !l.starts_with('#') {
            if let Some((k, v)) = l.split_once('=') {
                let k = k.trim();
                if !k.contains('[') {
                    map.entry(k.to_string())
                        .or_insert_with(|| v.trim().to_string());
                }
            }
        }
    }
    if map.is_empty() {
        return None;
    }
    if map.get("Type").map(String::as_str).unwrap_or("Application") != "Application" {
        return None;
    }
    if map
        .get("Hidden")
        .map(|s| s.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        return None;
    }
    let exec = map.get("Exec").filter(|s| !s.is_empty())?.clone();
    if let Some(only) = map.get("OnlyShowIn") {
        let items: Vec<&str> = only.split(';').filter(|s| !s.is_empty()).collect();
        if !items.is_empty() && !items.contains(&"XFCE") {
            return None;
        }
    }
    if let Some(not_in) = map.get("NotShowIn") {
        if not_in.split(';').any(|s| s == "XFCE") {
            return None;
        }
    }
    if let Some(tryexec) = map.get("TryExec").filter(|s| !s.is_empty()) {
        ctx.which(tryexec)?;
    }
    Some(DesktopEntry {
        id: did.to_string(),
        name: map.get("Name").cloned().unwrap_or_default(),
        generic_name: map.get("GenericName").cloned().unwrap_or_default(),
        keywords: map.get("Keywords").cloned().unwrap_or_default(),
        exec,
        path: map.get("Path").cloned().unwrap_or_default(),
        terminal: map
            .get("Terminal")
            .map(|s| s.eq_ignore_ascii_case("true"))
            .unwrap_or(false),
        no_display: map
            .get("NoDisplay")
            .map(|s| s.eq_ignore_ascii_case("true"))
            .unwrap_or(false),
        mime_type: map.get("MimeType").cloned().unwrap_or_default(),
    })
}

pub fn is_exe(p: &Path) -> bool {
    fs::metadata(p)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

fn executable_file(p: &Path) -> bool {
    if !is_exe(p) {
        return false;
    }
    let Ok(mut f) = fs::File::open(p) else {
        return false;
    };
    let mut head = [0u8; 4];
    let Ok(n) = f.read(&mut head) else {
        return false;
    };
    (n >= 4 && &head == b"\x7fELF") || (n >= 2 && &head[..2] == b"#!")
}

fn normalize_path_str(p: &str) -> String {
    if p == "/" {
        return "/".into();
    }
    let mut out = PathBuf::new();
    for comp in Path::new(p).components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    let s = out.to_string_lossy().into_owned();
    if s.is_empty() {
        ".".into()
    } else {
        s
    }
}

pub fn expand_percent(line: &str, ctx: &Context) -> String {
    let lower_env: HashMap<String, &str> = ctx
        .env
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.as_str()))
        .collect();
    let vars = ctx.section("variables");

    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if let Some(rel_end) = bytes[i + 1..].iter().position(|&b| b == b'%') {
                let name = &line[i + 1..i + 1 + rel_end];
                if !name.is_empty()
                    && (name.as_bytes()[0].is_ascii_alphabetic() || name.as_bytes()[0] == b'_')
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'(' | b')'))
                {
                    let low = name.to_ascii_lowercase();
                    let repl = vars
                        .and_then(|m| m.get(&low))
                        .and_then(Value::as_str)
                        .and_then(|spec| value_spec(spec, ctx))
                        .or_else(|| ctx.env.get(name).cloned())
                        .or_else(|| lower_env.get(&low).map(|s| (*s).to_string()));
                    if let Some(val) = repl {
                        out.push_str(&val);
                    } else {
                        out.push_str(&line[i..i + 2 + rel_end]);
                    }
                    i += 2 + rel_end;
                    continue;
                }
            }
        }
        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

pub fn value_spec(spec: &str, ctx: &Context) -> Option<String> {
    for alt in spec.split('|') {
        if alt.is_empty() {
            return Some(String::new());
        }
        if alt == "~" {
            return Some(ctx.home.clone());
        }
        if let Some(rest) = alt.strip_prefix("~/") {
            return Some(format!("{}/{rest}", ctx.home));
        }
        if let Some(xdg) = alt.strip_prefix("xdg:") {
            if let Some(v) = ctx.user_dir(xdg) {
                return Some(v);
            }
            continue;
        }
        if let Some(var) = alt.strip_prefix('$') {
            if let Some(v) = ctx.env.get(var).filter(|s| !s.is_empty()) {
                return Some(v.clone());
            }
            continue;
        }
        return Some(alt.to_string());
    }
    None
}

pub fn expand_env_vars(s: &str, ctx: &Context) -> String {
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '$' && i + 1 < chars.len() {
            if chars[i + 1] == '{' {
                if let Some(end) = chars[i + 2..].iter().position(|&c| c == '}') {
                    let name: String = chars[i + 2..i + 2 + end].iter().collect();
                    if valid_env_ident(&name) {
                        if let Some(val) = ctx.env.get(&name) {
                            out.push_str(val);
                        } else {
                            out.push_str(&format!("${{{name}}}"));
                        }
                        i += 3 + end;
                        continue;
                    }
                }
            } else if chars[i + 1].is_ascii_alphabetic() || chars[i + 1] == '_' {
                let mut j = i + 2;
                while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                    j += 1;
                }
                let name: String = chars[i + 1..j].iter().collect();
                if let Some(val) = ctx.env.get(&name) {
                    out.push_str(val);
                } else {
                    out.push('$');
                    out.push_str(&name);
                }
                i = j;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn valid_env_ident(s: &str) -> bool {
    let mut it = s.chars();
    match it.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {
            it.all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        _ => false,
    }
}

pub fn expand_path(word: &str, ctx: &Context) -> String {
    let mut w = word.to_string();
    if w == "~" {
        w = ctx.home.clone();
    } else if let Some(rest) = w.strip_prefix("~/") {
        w = format!("{}/{rest}", ctx.home);
    } else if let Some(rest) = w.strip_prefix('~') {
        let (user, tail) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, ""),
        };
        if let Ok(c_user) = std::ffi::CString::new(user) {
            unsafe {
                let pw = libc::getpwnam(c_user.as_ptr());
                if !pw.is_null() && !(*pw).pw_dir.is_null() {
                    let dir = std::ffi::CStr::from_ptr((*pw).pw_dir).to_string_lossy();
                    w = format!("{dir}{tail}");
                }
            }
        }
    }
    w = expand_env_vars(&w, ctx);
    if !w.starts_with('/') {
        w = format!("{}/{w}", ctx.home);
    }
    normalize_path_str(&w)
}

pub fn expand_arg(a: &str, ctx: &Context) -> String {
    let w = if a == "~" {
        ctx.home.clone()
    } else if let Some(rest) = a.strip_prefix("~/") {
        format!("{}/{rest}", ctx.home)
    } else {
        a.to_string()
    };
    expand_env_vars(&w, ctx)
}

pub fn looks_like_path(word: &str) -> bool {
    word.starts_with('/')
        || word.starts_with('~')
        || word.starts_with("./")
        || word.starts_with("../")
        || word.starts_with('$')
        || word == "."
        || word == ".."
        || word.contains('/')
}

fn unquote(s: &str) -> &str {
    let t = s.trim();
    if t.len() >= 2 {
        let bytes = t.as_bytes();
        if bytes[0] == bytes[bytes.len() - 1] && (bytes[0] == b'"' || bytes[0] == b'\'') {
            return &t[1..t.len() - 1];
        }
    }
    t
}

/// Shell-like tokenizer separating POSIX quotes and shell operators (`|`, `&&`, `;`, `>`, `<`, etc.).
pub fn split_line(line: &str) -> (Vec<String>, Vec<String>) {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0usize;

    while i < chars.len() {
        let c = chars[i];
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if q == '"' && c == '\\' && i + 1 < chars.len() {
                i += 1;
                cur.push(chars[i]);
            } else {
                cur.push(c);
            }
            i += 1;
            continue;
        }
        match c {
            ' ' | '\t' | '\n' | '\r' => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
                i += 1;
            }
            '\'' | '"' => {
                quote = Some(c);
                in_word = true;
                i += 1;
            }
            '\\' if i + 1 < chars.len() => {
                i += 1;
                cur.push(chars[i]);
                in_word = true;
                i += 1;
            }
            '(' | ')' | ';' | '<' | '>' | '|' | '&' => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
                let mut op = String::new();
                while i < chars.len() && "();<>|&".contains(chars[i]) {
                    op.push(chars[i]);
                    i += 1;
                }
                words.push(op);
            }
            _ => {
                cur.push(c);
                in_word = true;
                i += 1;
            }
        }
    }
    if in_word {
        words.push(cur);
    }
    // Unbalanced quote fallback matches Python `line.split()`
    if quote.is_some() {
        words = line.split_whitespace().map(String::from).collect();
    }
    let ops: Vec<String> = words
        .iter()
        .filter(|w| !w.is_empty() && w.chars().all(|c| "();<>|&".contains(c)))
        .cloned()
        .collect();
    (words, ops)
}

fn is_var_assign(word: &str) -> bool {
    if let Some((lhs, _)) = word.split_once('=') {
        valid_env_ident(lhs)
    } else {
        false
    }
}

fn needs_shell(line: &str, words: &[String], ops: &[String]) -> bool {
    if !ops.is_empty()
        || line.contains('`')
        || line.contains("$(")
        || line.contains("${")
        || line.contains(['\n', '\r'])
    {
        return true;
    }
    if let Some(first) = words.first() {
        if is_var_assign(first) {
            return true;
        }
    }
    // Strip quoted spans before checking for unquoted globs in arguments
    let mut stripped = String::with_capacity(line.len());
    let mut q: Option<char> = None;
    for c in line.chars() {
        if let Some(qc) = q {
            if c == qc {
                q = None;
            }
        } else if c == '\'' || c == '"' {
            q = Some(c);
        } else {
            stripped.push(c);
        }
    }
    stripped
        .split_whitespace()
        .skip(1)
        .any(|w| w.contains('*') || w.contains('?'))
}

fn command_words(words: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut expect = true;
    for w in words {
        if OPERATORS.contains(&w.as_str())
            || (!w.is_empty() && w.chars().all(|c| "();<>|&".contains(c)))
        {
            expect = true;
            continue;
        }
        if expect {
            let base = Path::new(w)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(w);
            let prev_base = out
                .last()
                .and_then(|p| Path::new(p).file_name())
                .and_then(|s| s.to_str())
                .unwrap_or("");
            if is_var_assign(w) || (w.starts_with('-') && WRAPPERS.contains(&prev_base)) {
                continue;
            }
            if prev_base == "timeout" && looks_like_duration(w) {
                continue;
            }
            out.push(w.clone());
            if !WRAPPERS.contains(&base) {
                expect = false;
            }
        }
    }
    out
}

fn looks_like_duration(w: &str) -> bool {
    let trimmed = w.trim_end_matches(['s', 'm', 'h', 'd']);
    !trimmed.is_empty() && trimmed.chars().all(|c| c.is_ascii_digit() || c == '.')
}

fn normalize_shell_token(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        if !matches!(c, '\'' | '"' | '\\') {
            out.push(c.to_ascii_lowercase());
        }
    }
    Path::new(&out)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&out)
        .to_string()
}

fn is_shell_c_flag(flag: &str) -> bool {
    if flag == "-c" {
        return true;
    }
    flag.starts_with('-')
        && !flag.starts_with("--")
        && flag.len() >= 2
        && flag[1..].bytes().all(|b| b.is_ascii_alphabetic())
        && flag[1..].contains('c')
}

fn shell_line_has_power(line: &str, depth: usize) -> bool {
    if depth >= 4 {
        return false;
    }
    let (words, _) = split_line(line);
    if power_hit(&words, depth + 1) {
        return true;
    }
    // Scan raw command-like segments including backticks, $(...), ${...}, and \quoted commands
    for seg in line.split(['`', '(', ')', '{', '}', ';', '|', '&', '\n', '\r', '$']) {
        let trimmed = seg.trim();
        if trimmed.is_empty() {
            continue;
        }
        let seg_words: Vec<String> = trimmed.split_whitespace().map(normalize_shell_token).collect();
        if seg_words.is_empty() {
            continue;
        }
        if seg_words.iter().any(|w| POWER_WORDS.contains(&w.as_str())) {
            let head = seg_words[0].as_str();
            if POWER_WORDS.contains(&head)
                || seg_words
                    .iter()
                    .any(|w| WRAPPERS.contains(&w.as_str()) || SHELLS.contains(&w.as_str()))
            {
                return true;
            }
        }
        if seg_words.iter().any(|w| POWER_CTL.contains(&w.as_str()))
            && seg_words.iter().any(|w| POWER_VERBS.contains(&w.as_str()))
        {
            return true;
        }
        if seg_words.iter().any(|w| w == "init")
            && seg_words.iter().any(|w| w == "0" || w == "6")
        {
            return true;
        }
    }
    false
}

fn power_hit(words: &[String], depth: usize) -> bool {
    let cmds = command_words(words);
    let names: Vec<String> = cmds
        .iter()
        .map(|w| normalize_shell_token(w))
        .collect();
    let lowered: Vec<String> = words.iter().map(|w| normalize_shell_token(w)).collect();

    for n in &names {
        if POWER_WORDS.contains(&n.as_str()) {
            return true;
        }
        if POWER_CTL.contains(&n.as_str())
            && lowered.iter().any(|v| POWER_VERBS.contains(&v.as_str()))
        {
            return true;
        }
        if n == "init" && lowered.iter().any(|v| v == "0" || v == "6") {
            return true;
        }
    }
    let any_power_word = words
        .iter()
        .any(|w| POWER_WORDS.contains(&normalize_shell_token(w).as_str()));
    if any_power_word
        && names
            .iter()
            .any(|n| WRAPPERS.contains(&n.as_str()) || SHELLS.contains(&n.as_str()))
    {
        return true;
    }
    if depth < 3 {
        for i in 0..words.len() {
            let b = normalize_shell_token(&words[i]);
            if SHELLS.contains(&b.as_str()) {
                for j in (i + 1)..words.len() {
                    if is_shell_c_flag(&words[j]) {
                        for arg in &words[j + 1..] {
                            if arg != "--" && !arg.starts_with('-') {
                                if shell_line_has_power(arg, depth + 1) {
                                    return true;
                                }
                                break;
                            }
                        }
                        break;
                    }
                    if !words[j].starts_with('-') {
                        break;
                    }
                }
            }
        }
    }
    false
}

fn power_target(path: &Path) -> bool {
    let base = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let real = fs::canonicalize(path)
        .ok()
        .and_then(|p| p.file_name().map(|s| s.to_string_lossy().to_ascii_lowercase()))
        .unwrap_or_default();
    POWER_WORDS.contains(&base.as_str()) || POWER_WORDS.contains(&real.as_str())
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn gui_program(path: &str, ctx: &mut Context, depth: usize) -> bool {
    let name = Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(path);
    if let Some(cmds) = ctx
        .section("gui")
        .and_then(|m| m.get("commands"))
        .and_then(Value::as_array)
    {
        if cmds.iter().any(|v| v.as_str() == Some(name)) {
            return true;
        }
    }
    if let Some(e) = ctx.entry_for_command(name) {
        return !e.terminal;
    }
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    let mut head = vec![0u8; 2 * 1024 * 1024];
    let Ok(n) = f.read(&mut head) else {
        return false;
    };
    head.truncate(n);
    if head.starts_with(b"\x7fELF") {
        return GUI_LIBS.iter().any(|lib| contains_subslice(&head, lib));
    }
    if !head.starts_with(b"#!") {
        return false;
    }
    let text = &head[..head.len().min(256 * 1024)];
    if GUI_MARKS.iter().any(|m| contains_subslice(text, m)) {
        return true;
    }
    if depth < 2 {
        let s = String::from_utf8_lossy(text);
        for line in s.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("exec ") {
                let mut toks = rest.split_whitespace();
                let mut first = toks.next().unwrap_or("");
                while is_var_assign(first) {
                    first = toks.next().unwrap_or("");
                }
                let a = first.trim_matches(|c| c == '"' || c == '\'');
                let b = toks
                    .next()
                    .unwrap_or("")
                    .trim_matches(|c| c == '"' || c == '\'');
                let abase = Path::new(a)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("");
                if abase.starts_with("python") && b.ends_with(".py") && Path::new(b).is_file() {
                    if gui_program(b, ctx, depth + 1) {
                        return true;
                    }
                } else if a.starts_with('/') && Path::new(a).is_file() && a != path {
                    if gui_program(a, ctx, depth + 1) {
                        return true;
                    }
                } else if !a.is_empty() && !a.contains('/') && !a.contains('$') {
                    if let Some(full) = ctx.which(a) {
                        if full != path && gui_program(&full, ctx, depth + 1) {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

fn with_terminal(argv: Vec<String>, ctx: &mut Context, key: &str) -> Vec<String> {
    if let Some(mut t) = ctx.app(key) {
        t.extend(argv);
        t
    } else {
        argv
    }
}

fn ok_res(
    kind: &str,
    argv: Vec<String>,
    ctx: &Context,
    text: &str,
    terminal: bool,
    extra: Map<String, Value>,
) -> ResolveResult {
    ResolveResult {
        ok: true,
        kind: kind.into(),
        text: text.into(),
        argv,
        cwd: ctx.home.clone(),
        terminal,
        title: String::new(),
        message: String::new(),
        extra,
    }
}

fn fail_res(kind: &str, text: &str, message: String, title: Option<&str>) -> ResolveResult {
    ResolveResult {
        ok: false,
        kind: kind.into(),
        text: text.into(),
        argv: Vec::new(),
        cwd: String::new(),
        terminal: false,
        title: title.unwrap_or(text).into(),
        message,
        extra: Map::new(),
    }
}

fn not_found(text: &str, name: Option<&str>) -> ResolveResult {
    let n = name.unwrap_or(text);
    fail_res(
        "notfound",
        text,
        format!("'{n}' was not found. Check the spelling of the name and try again."),
        Some(n),
    )
}

fn program_res(
    kind: &str,
    full: String,
    args: Vec<String>,
    ctx: &mut Context,
    text: &str,
    via: Option<&str>,
) -> ResolveResult {
    let mut extra = Map::new();
    extra.insert("target".into(), json!(full));
    if let Some(v) = via {
        extra.insert("via".into(), json!(v));
    }
    let mut argv = vec![full.clone()];
    argv.extend(args);
    if gui_program(&full, ctx, 0) {
        ok_res(kind, argv, ctx, text, false, extra)
    } else {
        let wrapped = with_terminal(argv, ctx, "terminal_run");
        ok_res(kind, wrapped, ctx, text, true, extra)
    }
}

fn open_path(p: &str, ctx: &mut Context, text: &str, via: &str) -> ResolveResult {
    let path = Path::new(p);
    if path.is_dir() {
        let mut extra = Map::new();
        extra.insert("target".into(), json!(p));
        extra.insert("via".into(), json!(via));
        if let Some(mut ex) = ctx.app("explorer") {
            ex.push(p.to_string());
            extra.insert("app".into(), json!("nfua-explorer"));
            return ok_res("folder", ex, ctx, text, false, extra);
        }
        if let Some(mut opener) = ctx.app("opener") {
            opener.push(p.to_string());
            extra.insert("app".into(), json!("xdg-open"));
            return ok_res("folder", opener, ctx, text, false, extra);
        }
        return fail_res(
            "notfound",
            text,
            format!("There is no file manager to open '{p}'."),
            None,
        );
    }
    if executable_file(path) {
        if power_target(path) {
            return power_res("box", ctx, text, &[]);
        }
        return program_res("program", p.to_string(), Vec::new(), ctx, text, Some(via));
    }
    if let Some(mut opener) = ctx.app("opener") {
        opener.push(p.to_string());
        let mut extra = Map::new();
        extra.insert("target".into(), json!(p));
        extra.insert("via".into(), json!(via));
        return ok_res("file", opener, ctx, text, false, extra);
    }
    fail_res(
        "notfound",
        text,
        format!("There is no program to open '{p}'."),
        None,
    )
}

fn power_choice(mode: &str, text: &str, args: &[String]) -> Option<&'static str> {
    let a: Vec<String> = args
        .iter()
        .map(|x| x.to_ascii_lowercase().trim_start_matches(['/', '-']).to_string())
        .collect();
    if mode == "restart" {
        return Some("restart");
    }
    if mode == "signout" {
        return Some("signout");
    }
    if mode == "shutdown" {
        if a.iter().any(|x| x == "r" || x == "g") {
            return Some("restart");
        }
        if a.iter().any(|x| x == "l") {
            return Some("signout");
        }
        return None;
    }
    let (words, _) = split_line(text);
    for w in words {
        let b = Path::new(&w)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&w)
            .to_ascii_lowercase();
        if RESTART_WORDS.contains(&b.as_str()) {
            return Some("restart");
        }
        if SIGNOUT_WORDS.contains(&b.as_str()) {
            return Some("signout");
        }
    }
    None
}

fn power_res(mode: &str, ctx: &mut Context, text: &str, args: &[String]) -> ResolveResult {
    let a: Vec<String> = args
        .iter()
        .map(|x| x.to_ascii_lowercase().trim_start_matches(['/', '-']).to_string())
        .collect();
    if mode == "shutdown" && a.first().is_some_and(|x| x == "a" || x == "abort") {
        return fail_res(
            "unavailable",
            text,
            "Nothing is cancelled from here: click Cancel on the shutdown notice, or press Alt+Pause again.".into(),
            Some("shutdown"),
        );
    }
    if mode == "shutdown"
        && a.iter().any(|x| x == "s")
        && !a
            .iter()
            .any(|x| matches!(x.as_str(), "r" | "l" | "h" | "g" | "i" | "p" | "fw"))
    {
        if let Some(argv) = ctx.app("shutdown_now") {
            let mut extra = Map::new();
            extra.insert("power".into(), json!("shutdown"));
            extra.insert(
                "note".into(),
                json!("shuts down after a 5 second notice with Cancel"),
            );
            return ok_res("power", argv, ctx, text, false, extra);
        }
    }
    let Some(mut argv) = ctx.app("shutdown_box") else {
        let title = text.split_whitespace().next().unwrap_or(text);
        return fail_res(
            "unavailable",
            text,
            "The Shut Down box is not installed, and power commands are never run directly from Run.".into(),
            Some(title),
        );
    };
    let choice = power_choice(mode, text, args);
    if let Some(c) = choice {
        argv.push(c.to_string());
    }
    let mut extra = Map::new();
    extra.insert("power".into(), json!("box"));
    extra.insert("choice".into(), json!(choice));
    extra.insert(
        "note".into(),
        json!("the Shut Down box: nothing happens until you choose"),
    );
    ok_res("power", argv, ctx, text, false, extra)
}

fn settings_res(
    page: Option<&str>,
    ctx: &mut Context,
    text: &str,
    note: Option<String>,
) -> Option<ResolveResult> {
    let mut argv = ctx.app("settings")?;
    let mut final_page = page.map(String::from);
    if let Some(p) = page {
        if let Some(app_key) = p.strip_prefix('@') {
            if let Some(other) = ctx.app(app_key) {
                let mut extra = Map::new();
                extra.insert("via".into(), json!("alias"));
                return Some(ok_res("program", other, ctx, text, false, extra));
            }
            final_page = None;
        } else {
            argv.push("--page".into());
            argv.push(p.to_string());
        }
    }
    let mut extra = Map::new();
    extra.insert("page".into(), json!(final_page));
    if let Some(n) = note {
        extra.insert("note".into(), json!(n));
    }
    Some(ok_res("settings", argv, ctx, text, false, extra))
}

fn settings_page(name: &str, ctx: &Context) -> Option<String> {
    let n = name.trim().to_ascii_lowercase();
    if let Some(mapped) = ctx
        .section("ms_settings")
        .and_then(|m| m.get(&n))
        .and_then(Value::as_str)
    {
        return Some(mapped.to_string());
    }
    if let Some(pages) = ctx
        .section("settings")
        .and_then(|m| m.get("pages"))
        .and_then(Value::as_array)
    {
        if pages.iter().any(|v| v.as_str() == Some(n.as_str())) {
            return Some(n);
        }
    }
    None
}

fn shell_folder(name: &str, ctx: &mut Context, text: &str) -> ResolveResult {
    let spec = ctx
        .section("shell")
        .and_then(|m| m.get(name))
        .and_then(Value::as_str)
        .map(String::from);
    let Some(spec) = spec else {
        return not_found(text, None);
    };
    if let Some(app_key) = spec.strip_prefix('@') {
        return match ctx.app(app_key) {
            Some(argv) => {
                let mut extra = Map::new();
                extra.insert("name".into(), json!(format!("shell:{name}")));
                ok_res("alias", argv, ctx, text, false, extra)
            }
            None => not_found(text, None),
        };
    }
    if spec.is_empty() {
        return match ctx.app("explorer") {
            Some(ex) => {
                let mut extra = Map::new();
                extra.insert("target".into(), json!(""));
                extra.insert("app".into(), json!("nfua-explorer"));
                ok_res("folder", ex, ctx, text, false, extra)
            }
            None => not_found(text, None),
        };
    }
    let Some(p) = value_spec(&spec, ctx) else {
        return not_found(text, None);
    };
    if !Path::new(&p).is_dir() {
        return not_found(text, None);
    }
    open_path(&p, ctx, text, "shell")
}

fn known_name(line: &str, words: &[String], ctx: &mut Context, text: &str) -> Option<ResolveResult> {
    let low = line.trim().to_ascii_lowercase();
    if let Some(page) = low.strip_prefix("ms-settings:") {
        let page = page.trim();
        if page.is_empty() {
            return settings_res(None, ctx, text, None);
        }
        let p = settings_page(page, ctx);
        let note = if p.is_none() {
            Some(format!("no page '{page}' here: the Settings home page"))
        } else {
            None
        };
        return settings_res(p.as_deref(), ctx, text, note);
    }
    if let Some(folder) = low.strip_prefix("shell:") {
        return Some(shell_folder(folder.trim(), ctx, text));
    }
    let first = words.first()?.to_ascii_lowercase();
    let mut spec_obj: Option<Map<String, Value>> = {
        let table = ctx.section("names")?;
        if let Some(v) = table.get(&first).and_then(Value::as_object) {
            Some(v.clone())
        } else {
            let mut hit = None;
            for ext in [".exe", ".msc", ".cpl", ".com", ".bat"] {
                if let Some(stem) = first.strip_suffix(ext) {
                    if let Some(v) = table.get(stem).and_then(Value::as_object) {
                        hit = Some(v.clone());
                        break;
                    }
                }
            }
            hit
        }
    };
    let mut spec = spec_obj.take()?;
    let mut args: Vec<String> = words[1..].to_vec();

    if let Some(sub) = spec.get("with").and_then(Value::as_object) {
        let joined_args = args.join(" ").to_ascii_lowercase();
        if let Some(app_override) = sub.get(&joined_args).and_then(Value::as_str) {
            let mut m = Map::new();
            m.insert("app".into(), json!(app_override));
            spec = m;
            args.clear();
        }
    }

    if let Some(reason) = spec.get("unavailable").and_then(Value::as_str) {
        return Some(fail_res(
            "unavailable",
            text,
            format!("'{}' is not available here. {reason}", words[0]),
            Some(&words[0]),
        ));
    }
    if let Some(pmode) = spec.get("power").and_then(Value::as_str) {
        return Some(power_res(pmode, ctx, text, &args));
    }
    if spec.get("applet").and_then(Value::as_bool).unwrap_or(false) {
        if args.is_empty() {
            return settings_res(Some("@controlpanel"), ctx, text, None);
        }
        let applet = args.join(" ").to_ascii_lowercase();
        let mut page = ctx
            .section("control")
            .and_then(|m| m.get(&applet))
            .and_then(Value::as_str)
            .map(String::from)
            .or_else(|| settings_page(&applet, ctx));
        if page.is_none() {
            if let Some(stem) = applet.strip_suffix(".cpl") {
                page = ctx
                    .section("control")
                    .and_then(|m| m.get(stem))
                    .and_then(Value::as_str)
                    .map(String::from);
            }
        }
        let note = if page.is_none() {
            Some(format!("no page for '{applet}' here: the Settings home page"))
        } else {
            None
        };
        return settings_res(page.as_deref(), ctx, text, note);
    }
    if let Some(page) = spec.get("page").and_then(Value::as_str) {
        return settings_res(Some(page), ctx, text, None);
    }
    let app_key = spec.get("app").and_then(Value::as_str).unwrap_or("");
    let mut argv = ctx.app(app_key)?;
    let mode = spec.get("args").and_then(Value::as_str).unwrap_or("none");
    match mode {
        "files" => {
            for a in &args {
                argv.push(expand_path(a, ctx));
            }
        }
        "path" if !args.is_empty() => {
            let joined = args.join(" ");
            let lowj = joined.to_ascii_lowercase();
            if let Some(sf) = lowj.strip_prefix("shell:") {
                return Some(shell_folder(sf, ctx, text));
            }
            if joined.starts_with("\\\\") || joined.starts_with("//") {
                match smb_path(&joined, ctx) {
                    Ok(p) => argv.push(p),
                    Err(fail) => return Some(*fail),
                }
            } else {
                argv.push(expand_path(unquote(&joined), ctx));
            }
        }
        "raw" => argv.extend(args),
        _ => {}
    }
    let mut extra = Map::new();
    extra.insert("name".into(), json!(first));
    Some(ok_res("alias", argv, ctx, text, false, extra))
}

fn smb_mounts(ctx: &Context) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    let Ok(raw) = fs::read_to_string(&ctx.fstab) else {
        return out;
    };
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() < 3 || !matches!(parts[2], "cifs" | "smb3" | "smbfs") {
            continue;
        }
        let src = parts[0].replace("\\040", " ");
        let mnt = parts[1].replace("\\040", " ");
        if let Some(rest) = src.strip_prefix("//") {
            if let Some((host, share)) = rest.split_once('/') {
                let share = share.trim_matches('/');
                if !host.is_empty() && !share.is_empty() {
                    out.push((host.to_ascii_lowercase(), share.to_string(), mnt));
                }
            }
        }
    }
    out
}

fn host_names(ctx: &Context) -> HashMap<String, String> {
    let mut names = HashMap::new();
    if let Some(aliases) = ctx
        .section("smb")
        .and_then(|m| m.get("aliases"))
        .and_then(Value::as_object)
    {
        for (k, v) in aliases {
            if let Some(vs) = v.as_str() {
                names.insert(k.to_ascii_lowercase(), vs.to_ascii_lowercase());
            }
        }
    }
    if let Ok(raw) = fs::read_to_string(&ctx.ssh_config) {
        let mut hosts: Vec<String> = Vec::new();
        for line in raw.lines() {
            let trimmed = line.trim();
            let mut it = trimmed.splitn(2, |c: char| c.is_whitespace());
            let Some(k) = it.next() else { continue };
            let Some(v) = it.next() else { continue };
            let kl = k.to_ascii_lowercase();
            let vt = v.trim();
            if kl == "host" {
                hosts = vt
                    .split_whitespace()
                    .filter(|h| !h.contains('*') && !h.contains('?'))
                    .map(|h| h.to_ascii_lowercase())
                    .collect();
            } else if kl == "hostname" {
                let vl = vt.to_ascii_lowercase();
                for h in &hosts {
                    names.entry(h.clone()).or_insert_with(|| vl.clone());
                }
            }
        }
    }
    names
}

fn smb_path(text: &str, ctx: &Context) -> Result<String, Box<ResolveResult>> {
    let t = unquote(text).replace('\\', "/");
    let stripped = t.trim_start_matches('/');
    if stripped.is_empty() || !t.starts_with("//") {
        return Err(Box::new(not_found(text, None)));
    }
    let mut segs = stripped.splitn(3, '/');
    let host = segs.next().unwrap_or("").to_ascii_lowercase();
    let share_opt = segs.next().filter(|s| !s.is_empty());
    let rest_opt = segs.next().map(|s| s.trim_matches('/')).filter(|s| !s.is_empty());

    let aliases = host_names(ctx);
    let address = aliases.get(&host).cloned().unwrap_or_else(|| host.clone());
    let mounts: Vec<_> = smb_mounts(ctx)
        .into_iter()
        .filter(|(h, _, _)| {
            h == &host
                || h == &address
                || aliases.get(h).is_some_and(|a| a == &address)
        })
        .collect();
    if mounts.is_empty() {
        return Err(Box::new(not_found(text, None)));
    }
    let Some(share) = share_opt else {
        let parents: HashSet<String> = mounts
            .iter()
            .filter_map(|(_, _, mnt)| {
                Path::new(mnt)
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned())
            })
            .collect();
        if parents.len() == 1 {
            return Ok(parents.into_iter().next().unwrap());
        }
        return Err(Box::new(not_found(text, None)));
    };
    let share_low = share.to_ascii_lowercase();
    for (_h, s, mnt) in mounts {
        if s.to_ascii_lowercase() == share_low {
            return Ok(match rest_opt {
                Some(r) => format!("{mnt}/{r}"),
                None => mnt,
            });
        }
    }
    Err(Box::new(not_found(text, None)))
}

fn scheme_handler(scheme: &str, ctx: &mut Context) -> bool {
    let needle = format!("x-scheme-handler/{scheme};");
    ctx.desktop_entries()
        .iter()
        .any(|e| format!("{};", e.mime_type).contains(&needle))
}

pub fn url_of(line: &str, ctx: &mut Context) -> Option<String> {
    let s = line.trim();
    if s.is_empty() || s.contains(' ') {
        return None;
    }
    let schemes: Vec<String> = ctx
        .section("url")
        .and_then(|m| m.get("schemes"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_else(|| vec!["http".into(), "https".into(), "ftp".into(), "mailto".into()]);

    if let Some((sch, rest)) = s.split_once(':') {
        if !sch.is_empty()
            && sch.as_bytes()[0].is_ascii_alphabetic()
            && sch
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
            && !rest.starts_with(|c: char| c.is_ascii_digit())
        {
            if sch.len() == 1 {
                return None;
            }
            let sch_low = sch.to_ascii_lowercase();
            if schemes.iter().any(|x| x == &sch_low) {
                return Some(s.to_string());
            }
            if rest.starts_with("//") && scheme_handler(&sch_low, ctx) {
                return Some(s.to_string());
            }
            return None;
        }
    }

    if s.to_ascii_lowercase().starts_with("www.") {
        let after = &s[4..];
        if let Some(dot) = after.find('.') {
            if dot > 0 && dot + 1 < after.len() && !after[..dot].contains('/') {
                return Some(format!("http://{s}"));
            }
        }
    }

    // Bare host[:port][/path]
    let host_port = s
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(s);
    let (host, has_port) = match host_port.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit()) => {
            (h, true)
        }
        _ => (host_port, false),
    };
    if host == "localhost" {
        return Some(format!("http://{s}"));
    }
    // IPv4 check
    let octets: Vec<&str> = host.split('.').collect();
    if octets.len() == 4
        && octets
            .iter()
            .all(|o| !o.is_empty() && o.len() <= 3 && o.parse::<u16>().is_ok_and(|n| n < 256))
    {
        return Some(format!("http://{s}"));
    }
    // Domain + known TLD
    if octets.len() >= 2
        && octets.iter().all(|o| {
            !o.is_empty() && o.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    {
        let tld = octets.last().unwrap().to_ascii_lowercase();
        if tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_alphabetic()) {
            let local_ok = matches!(tld.as_str(), "local" | "lan" | "internal")
                || host.to_ascii_lowercase().ends_with(".home.arpa");
            let tld_ok = local_ok
                || ctx
                    .section("url")
                    .and_then(|m| m.get("tlds"))
                    .and_then(Value::as_array)
                    .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(tld.as_str())));
            if tld_ok {
                return Some(if has_port {
                    format!("http://{s}")
                } else {
                    format!("https://{s}")
                });
            }
        }
    }
    None
}

pub fn exec_argv(exec_line: &str, args: &[String]) -> Vec<String> {
    let sentinel = exec_line.replace("%%", "\x00");
    let (parts, _) = split_line(&sentinel);
    let mut out = Vec::new();
    let mut used = false;
    for p in parts {
        if p == "%f" || p == "%u" {
            if let Some(a0) = args.first() {
                out.push(a0.clone());
            }
            used = true;
            continue;
        }
        if p == "%F" || p == "%U" {
            out.extend(args.iter().cloned());
            used = true;
            continue;
        }
        if p.len() == 2 && p.starts_with('%') && "icdDnNvmk".contains(&p[1..]) {
            continue;
        }
        let mut cleaned = String::with_capacity(p.len());
        let bytes = p.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%'
                && i + 1 < bytes.len()
                && b"fFuUicdDnNvmk".contains(&bytes[i + 1])
            {
                i += 2;
                continue;
            }
            let ch = p[i..].chars().next().unwrap();
            cleaned.push(if ch == '\x00' { '%' } else { ch });
            i += ch.len_utf8();
        }
        if !cleaned.is_empty() {
            out.push(cleaned);
        }
    }
    if !args.is_empty() && !used {
        out.extend(args.iter().cloned());
    }
    out
}

fn plain_exec(e: &DesktopEntry) -> Option<String> {
    let argv = exec_argv(&e.exec, &[]);
    if argv.len() == 1 {
        Path::new(&argv[0])
            .file_name()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
    } else {
        None
    }
}

fn launcher(line: &str, words: &[String], ctx: &mut Context, text: &str) -> Option<ResolveResult> {
    let entries = ctx.desktop_entries().to_vec();
    let low = line.trim().to_ascii_lowercase();
    let first = words.first()?.to_ascii_lowercase();
    let mut args: Vec<String> = words[1..]
        .iter()
        .map(|a| {
            if looks_like_path(a) {
                expand_path(a, ctx)
            } else {
                a.clone()
            }
        })
        .collect();

    let pick = |pred: &dyn Fn(&DesktopEntry) -> bool| -> Option<DesktopEntry> {
        let hits: Vec<&DesktopEntry> = entries.iter().filter(|e| pred(e)).collect();
        if hits.is_empty() {
            return None;
        }
        if let Some(vis) = hits.iter().find(|e| !e.no_display) {
            Some((*vis).clone())
        } else {
            Some(hits[0].clone())
        }
    };

    let mut matched: Option<DesktopEntry> = None;
    if low.contains(' ') {
        if let Some(e) = pick(&|e| e.name.to_ascii_lowercase() == low) {
            args.clear();
            matched = Some(e);
        }
    }
    if matched.is_none() {
        matched = pick(&|e| e.id.to_ascii_lowercase() == first)
            .or_else(|| pick(&|e| e.name.to_ascii_lowercase() == first))
            .or_else(|| pick(&|e| plain_exec(e).as_deref() == Some(first.as_str())))
            .or_else(|| {
                pick(&|e| {
                    e.id.to_ascii_lowercase()
                        .rsplit(['-', '.'])
                        .next()
                        == Some(first.as_str())
                })
            });
    }
    if matched.is_none() && words.len() == 1 {
        let word_hits: Vec<&DesktopEntry> = entries
            .iter()
            .filter(|e| {
                !e.no_display
                    && e.name
                        .to_ascii_lowercase()
                        .split_whitespace()
                        .any(|w| w == first)
            })
            .collect();
        if word_hits.len() == 1 {
            matched = Some(word_hits[0].clone());
        }
    }
    let e = matched?;
    let mut argv = exec_argv(&e.exec, &args);
    if argv.is_empty() {
        return None;
    }
    let prog = ctx.which(&argv[0])?;
    argv[0] = prog;
    if power_hit(&argv, 0) {
        return Some(power_res("box", ctx, text, &[]));
    }
    if e.terminal {
        argv = with_terminal(argv, ctx, "terminal_app");
    }
    let mut extra = Map::new();
    extra.insert("desktop".into(), json!(e.id));
    extra.insert("name".into(), json!(e.name));
    let mut res = ok_res("launcher", argv, ctx, text, e.terminal, extra);
    if !e.path.is_empty() {
        res.cwd = e.path;
    }
    Some(res)
}

fn percent_decode_file_url(s: &str) -> String {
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

fn looks_like_drive_letter(line: &str) -> bool {
    let s = line.strip_prefix('"').unwrap_or(line);
    let b = s.as_bytes();
    b.len() >= 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b.len() == 2 || b[2] == b'\\' || b[2] == b'/')
}

/// Resolve a Run dialog input line into an executable action or descriptive error.
pub fn resolve(text: &str, ctx: &mut Context) -> ResolveResult {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return fail_res(
            "empty",
            text,
            "Enter the name of a program, folder, document or web address, and it opens.".into(),
            None,
        );
    }
    let mut line = expand_percent(trimmed, ctx);

    // Drive letters guard (e.g. C:\foo)
    if looks_like_drive_letter(&line) {
        let shown = if line.starts_with('"') {
            unquote(&line)
        } else {
            line.split_whitespace().next().unwrap_or(&line)
        };
        let msg = format!(
            "'{shown}' was not found. Check the spelling of the name and try again.\n\n\
             Drive letters are not used here: type a path such as / or ~/Documents. \
             Drives are under /run/media/{}, network shares under //server/<share>.",
            ctx.username
        );
        return fail_res("unavailable", text, msg, Some(unquote(&line)));
    }

    // SMB UNC paths (\\server\share or //server/share)
    if line.starts_with("\\\\")
        || line.starts_with("//")
        || line.starts_with("\"\\\\")
        || line.starts_with("\"//")
    {
        return match smb_path(&line, ctx) {
            Ok(p) => {
                let timeout = ctx.timeout;
                let p_clone = p.clone();
                let (tx, rx) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    let _ = tx.send(Path::new(&p_clone).exists());
                });
                match rx.recv_timeout(timeout) {
                    Ok(true) => open_path(&p, ctx, text, "smb"),
                    Ok(false) => not_found(text, None),
                    Err(_) => {
                        let mut argv = ctx
                            .app("explorer")
                            .or_else(|| ctx.app("opener"))
                            .unwrap_or_default();
                        argv.push(p.clone());
                        let mut extra = Map::new();
                        extra.insert("target".into(), json!(p));
                        extra.insert("via".into(), json!("smb"));
                        ok_res("folder", argv, ctx, text, false, extra)
                    }
                }
            }
            Err(fail) => *fail,
        };
    }

    // file:// URLs
    if line.len() >= 7 && line[..7].eq_ignore_ascii_case("file://") {
        let dec = percent_decode_file_url(&line[7..]);
        line = if dec.is_empty() { "/".into() } else { dec };
    }

    // scheme:... (excluding ms-settings: and shell:)
    if let Some((sch, rest)) = line.split_once(':') {
        if sch.len() >= 2
            && sch.as_bytes()[0].is_ascii_alphabetic()
            && sch
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
            && !rest.starts_with(|c: char| c.is_ascii_digit())
        {
            let sl = sch.to_ascii_lowercase();
            if sl != "ms-settings" && sl != "shell" {
                if let Some(u) = url_of(&line, ctx) {
                    if let Some(mut opener) = ctx.app("opener") {
                        opener.push(u.clone());
                        let mut extra = Map::new();
                        extra.insert("target".into(), json!(u));
                        return ok_res("url", opener, ctx, text, false, extra);
                    }
                }
                return not_found(text, Some(&line));
            }
        }
    }

    // 1. Whole-line path check (allows spaces without quotes)
    let whole = unquote(&line).to_string();
    if looks_like_path(&whole) || whole.contains('\\') {
        let mut p = expand_path(&whole, ctx);
        if fs::symlink_metadata(&p).is_err() && whole.contains('\\') {
            let p2 = expand_path(&whole.replace('\\', "/"), ctx);
            if fs::symlink_metadata(&p2).is_ok() {
                p = p2;
            }
        }
        if Path::new(&p).exists() {
            return open_path(&p, ctx, text, "path");
        }
    }

    let (words, ops) = split_line(&line);
    if words.is_empty() {
        return not_found(text, None);
    }
    let shell = needs_shell(&line, &words, &ops);

    // Power-word interception (even inside sudo / sh -c / shell pipelines / substitutions)
    let first_low = Path::new(&words[0])
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&words[0])
        .to_ascii_lowercase();
    let first_stem = first_low.rsplit_once('.').map(|(a, _)| a).unwrap_or(&first_low);
    let allow_known_power_alias = !shell && matches!(first_stem, "shutdown" | "logoff" | "restart");
    if !allow_known_power_alias && (power_hit(&words, 0) || (shell && shell_line_has_power(&line, 0))) {
        return power_res("box", ctx, text, &[]);
    }

    // 1b. Path with arguments
    if !shell && looks_like_path(&words[0]) {
        let p = expand_path(&words[0], ctx);
        if words.len() > 1 && Path::new(&p).exists() && executable_file(Path::new(&p)) {
            if power_target(Path::new(&p)) {
                return power_res("box", ctx, text, &[]);
            }
            let args: Vec<String> = words[1..].iter().map(|a| expand_arg(a, ctx)).collect();
            return program_res("program", p, args, ctx, text, Some("path"));
        }
        if words.len() == 1 && Path::new(&p).exists() {
            return open_path(&p, ctx, text, "path");
        }
        if let Some(u) = url_of(&line, ctx) {
            if let Some(mut opener) = ctx.app("opener") {
                opener.push(u.clone());
                let mut extra = Map::new();
                extra.insert("target".into(), json!(u));
                return ok_res("url", opener, ctx, text, false, extra);
            }
        }
        let shown = if looks_like_path(&whole) {
            whole.as_str()
        } else {
            words[0].as_str()
        };
        return not_found(text, Some(shown));
    }

    // 2. Familiar names (names.toml)
    let low_line = line.to_ascii_lowercase();
    if !shell || low_line.starts_with("ms-settings:") || low_line.starts_with("shell:") {
        if let Some(r) = known_name(&line, &words, ctx, text) {
            return r;
        }
    }

    // 3. URLs
    if let Some(u) = url_of(&line, ctx) {
        if let Some(mut opener) = ctx.app("opener") {
            opener.push(u.clone());
            let mut extra = Map::new();
            extra.insert("target".into(), json!(u));
            return ok_res("url", opener, ctx, text, false, extra);
        }
    }

    // Shell line
    if shell {
        if shell_line_has_power(&line, 0) {
            return power_res("box", ctx, text, &[]);
        }
        let cmds = command_words(&words);
        let head = cmds.first().map(String::as_str).unwrap_or(&words[0]);
        if SHELL_WORDS.contains(&head) || head.starts_with('(') || is_var_assign(head) {
            let argv = with_terminal(
                vec!["sh".into(), "-c".into(), line.clone()],
                ctx,
                "terminal_run",
            );
            return ok_res("shell", argv, ctx, text, true, Map::new());
        }
        let lookup = if looks_like_path(head) {
            expand_path(head, ctx)
        } else {
            head.to_string()
        };
        let Some(full) = ctx.which(&lookup) else {
            return not_found(text, Some(head));
        };
        if gui_program(&full, ctx, 0) {
            return ok_res(
                "shell",
                vec!["sh".into(), "-c".into(), line],
                ctx,
                text,
                false,
                Map::new(),
            );
        }
        let argv = with_terminal(
            vec!["sh".into(), "-c".into(), line],
            ctx,
            "terminal_run",
        );
        return ok_res("shell", argv, ctx, text, true, Map::new());
    }

    // 4. Launchers (.desktop)
    if let Some(r) = launcher(&line, &words, ctx, text) {
        return r;
    }

    // 5. Commands on PATH
    if let Some(full) = ctx.which(&words[0]) {
        if power_target(Path::new(&full)) {
            return power_res("box", ctx, text, &[]);
        }
        let args: Vec<String> = words[1..].iter().map(|a| expand_arg(a, ctx)).collect();
        return program_res("command", full, args, ctx, text, None);
    }

    // 6. Bare file or folder in $HOME
    let in_home = format!("{}/{whole}", ctx.home);
    if Path::new(&in_home).exists() {
        return open_path(&in_home, ctx, text, "home");
    }

    let shown = if words.len() > 1 {
        words[0].as_str()
    } else {
        whole.as_str()
    };
    not_found(text, Some(shown))
}

/// Export the resolved names table as JSON (`--table` contract for Search).
pub fn table_json(ctx: &mut Context) -> Value {
    let mut out = Map::new();
    for (k, v) in &ctx.table {
        if k != "apps" {
            out.insert(k.clone(), v.clone());
        }
    }
    let app_keys: Vec<String> = ctx
        .section("apps")
        .map(|m| {
            let mut ks: Vec<String> = m.keys().cloned().collect();
            ks.sort();
            ks
        })
        .unwrap_or_default();
    let mut resolved_apps = Map::new();
    for k in app_keys {
        let v = match ctx.app(&k) {
            Some(argv) => json!(argv),
            None => Value::Null,
        };
        resolved_apps.insert(k, v);
    }
    out.insert("apps".into(), Value::Object(resolved_apps));
    Value::Object(out)
}

/// Quote a file path returned by Browse... (matching `app.py::quote_path`).
pub fn quote_path(p: &str) -> String {
    const SPECIAL: &str = " \t\"'$&;|<>()`*?#!\\{}[]";
    if !p.chars().any(|c| SPECIAL.contains(c)) {
        return p.to_string();
    }
    if p.contains('"') || p.contains('$') || p.contains('`') || p.contains('\\') {
        let escaped = p.replace('\'', "'\"'\"'");
        return format!("'{escaped}'");
    }
    format!("\"{p}\"")
}

fn is_elevated_result(res: &ResolveResult) -> bool {
    if res.extra.get("elevated").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    const ELEVATION_TOOLS: &[&str] = &["pkexec", "sudo", "doas", "run0"];
    const TERMINALS: &[&str] = &[
        "nfua-terminal", "xfce4-terminal", "gnome-terminal", "konsole", "xterm",
        "alacritty", "kitty", "wezterm", "foot", "tilix", "terminator",
    ];
    let mut i = 0usize;
    while i < res.argv.len() {
        let base = Path::new(&res.argv[i])
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&res.argv[i])
            .to_ascii_lowercase();
        if ELEVATION_TOOLS.contains(&base.as_str()) {
            return true;
        }
        if SHELLS.contains(&base.as_str()) {
            for j in (i + 1)..res.argv.len() {
                if is_shell_c_flag(&res.argv[j]) {
                    if let Some(script) = res.argv.get(j + 1) {
                        let (w, _) = split_line(script);
                        if command_words(&w).iter().any(|c| {
                            let cb = normalize_shell_token(c);
                            ELEVATION_TOOLS.contains(&cb.as_str())
                        }) {
                            return true;
                        }
                    }
                    break;
                }
            }
            break;
        }
        if WRAPPERS.contains(&base.as_str()) || TERMINALS.contains(&base.as_str()) {
            i += 1;
            while i < res.argv.len()
                && (res.argv[i].starts_with('-')
                    || is_var_assign(&res.argv[i])
                    || (base == "timeout" && looks_like_duration(&res.argv[i])))
            {
                i += 1;
            }
            continue;
        }
        break;
    }
    false
}

/// Launch a resolved result detached in a new session, honoring `NFUA_RUN_DRYRUN` / `force_dry_run`.
pub fn launch_result(res: &ResolveResult, force_dry_run: bool) -> Result<(), String> {
    if res.argv.is_empty() {
        return Err("nothing to run".into());
    }
    let cwd = if !res.cwd.is_empty() && Path::new(&res.cwd).is_dir() {
        res.cwd.clone()
    } else {
        real_home_and_user().0
    };

    let dry_target = env::var("NFUA_RUN_DRYRUN").ok().filter(|s| !s.is_empty());
    if force_dry_run || dry_target.is_some() {
        if let Some(target) = dry_target {
            if target != "1" {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0);
                let line = json!({
                    "argv": res.argv,
                    "cwd": cwd,
                    "kind": res.kind,
                    "text": res.text,
                    "time": now,
                });
                if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&target) {
                    let _ = writeln!(f, "{line}");
                }
            }
        }
        return Ok(());
    }

    if nfua_common_rs::paths::in_automation() && is_elevated_result(res) {
        return Err(crate::elevate::AUTOMATION_REFUSAL.into());
    }

    let mut cmd = Command::new(&res.argv[0]);
    cmd.args(&res.argv[1..])
        .current_dir(&cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // Strip our own internal NFUA_RUN_* vars from child environment
    for (k, _) in env::vars() {
        if k.starts_with("NFUA_RUN_") {
            cmd.env_remove(&k);
        }
    }

    // Start in its own session so closing Run never kills the launched app
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }

    nfua_common_rs::paths::spawn_reaped(&mut cmd)
        .map(|_| {
            nfua_common_rs::x11::notify_app_starting(nfua_common_rs::x11::app_starting_timeout_ms(&res.argv[0]));
        })
        .map_err(|e| format!("{}: {e}", res.argv[0]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_urls_paths_and_power_safety() {
        let mut ctx = Context::new();

        let r_url = resolve("https://example.com", &mut ctx);
        assert!(r_url.ok);
        assert_eq!(r_url.kind, "url");
        assert_eq!(r_url.argv.last().map(String::as_str), Some("https://example.com"));

        let r_bare = resolve("example.org", &mut ctx);
        assert!(r_bare.ok);
        assert_eq!(r_bare.kind, "url");
        assert_eq!(r_bare.argv.last().map(String::as_str), Some("https://example.org"));

        let r_tmp = resolve("/tmp", &mut ctx);
        assert!(r_tmp.ok);
        assert_eq!(r_tmp.kind, "folder");

        // Power commands must NEVER resolve to raw poweroff/reboot!
        let r_pow = resolve("sudo poweroff", &mut ctx);
        if r_pow.ok {
            assert_eq!(r_pow.kind, "power");
            assert!(!r_pow.argv.iter().any(|a| a == "poweroff"));
        } else {
            assert_eq!(r_pow.kind, "unavailable");
        }

        // Group policy unavailable message matches Python
        let r_gp = resolve("gpedit.msc", &mut ctx);
        assert!(!r_gp.ok);
        assert_eq!(r_gp.kind, "unavailable");
        assert!(r_gp.message.contains("Group Policy"));

        // Unknown command returns exact notfound message
        let r_miss = resolve("totally_nonexistent_cmd_99999", &mut ctx);
        assert!(!r_miss.ok);
        assert_eq!(r_miss.kind, "notfound");
        assert_eq!(
            r_miss.message,
            "'totally_nonexistent_cmd_99999' was not found. Check the spelling of the name and try again."
        );
    }

    #[test]
    fn test_quote_path() {
        assert_eq!(quote_path("/usr/bin/ls"), "/usr/bin/ls");
        assert_eq!(quote_path("/home/u/My Docs/a.txt"), "\"/home/u/My Docs/a.txt\"");
        assert_eq!(quote_path("/tmp/a$b"), "'/tmp/a$b'");
    }

    #[test]
    fn test_laser41_shell_poweroff_and_launch_elevation_block() {
        let mut ctx = Context::new();
        for sneaky in [
            "shutdown; true",
            "reboot && echo hi",
            "restart && echo hi",
            "echo $(poweroff)",
            "echo \"$(reboot)\"",
            "echo `poweroff`",
            "bash -ec 'poweroff'",
            "sh -e -c 'systemctl poweroff'",
            "FOO=${BAR:-1} && /sbin/shutdown -h now",
        ] {
            let r = resolve(sneaky, &mut ctx);
            if r.ok {
                assert_eq!(r.kind, "power", "must intercept {sneaky:?}, got {r:?}");
                assert!(!r.argv.iter().any(|a| a.contains("poweroff") || a.contains("reboot")), "{sneaky:?}: {:?}", r.argv);
            } else {
                assert_eq!(r.kind, "unavailable", "must intercept {sneaky:?}, got {r:?}");
            }
        }

        // Direct elevation / pkexec inside launch_result MUST fail in automation when not dry-run
        let prev_dry = env::var("NFUA_RUN_DRYRUN").ok();
        let prev_auto = env::var("NFUA_AUTOMATION").ok();
        env::remove_var("NFUA_RUN_DRYRUN");
        env::set_var("NFUA_AUTOMATION", "1");
        let elev = ok_res(
            "command",
            vec!["pkexec".into(), "true".into()],
            &ctx,
            "pkexec true",
            false,
            Map::new(),
        );
        assert_eq!(launch_result(&elev, false).unwrap_err(), crate::elevate::AUTOMATION_REFUSAL);
        let sh_sudo = ok_res(
            "shell",
            vec!["sh".into(), "-c".into(), "sudo true".into()],
            &ctx,
            "sh -c 'sudo true'",
            false,
            Map::new(),
        );
        assert_eq!(launch_result(&sh_sudo, false).unwrap_err(), crate::elevate::AUTOMATION_REFUSAL);
        match prev_dry { Some(v) => env::set_var("NFUA_RUN_DRYRUN", v), None => env::remove_var("NFUA_RUN_DRYRUN") }
        match prev_auto { Some(v) => env::set_var("NFUA_AUTOMATION", v), None => env::remove_var("NFUA_AUTOMATION") }
    }
}
