//! Exact drop-in settings & CLI control contract matching `nfua-notepad/ctl.py` & `notepad.py`.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use nfua_common_rs::config;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::theme::{self, ThemeMode};
use serde_json::{json, Map, Value};

use crate::doc::Eol;

pub const APP_VERSION: &str = "1.0";

pub const PAPER_NAMES: [&str; 6] = ["A4", "Letter", "Legal", "A3", "A5", "B5"];

#[derive(Debug, Clone, PartialEq)]
pub struct PageSetup {
    pub paper: String,
    pub landscape: bool,
    pub left_mm: f32,
    pub right_mm: f32,
    pub top_mm: f32,
    pub bottom_mm: f32,
    pub header: String,
    pub footer: String,
}

impl Default for PageSetup {
    fn default() -> Self {
        Self {
            paper: "A4".to_string(),
            landscape: false,
            left_mm: 20.0,
            right_mm: 20.0,
            top_mm: 25.0,
            bottom_mm: 25.0,
            header: "&f".to_string(),
            footer: "Page &p".to_string(),
        }
    }
}

impl PageSetup {
    /// Returns `(width_mm, height_mm)` taking `landscape` orientation into account.
    pub fn size_mm(&self) -> (f32, f32) {
        let (w, h) = match self.paper.as_str() {
            "Letter" => (215.9, 279.4),
            "Legal" => (215.9, 355.6),
            "A3" => (297.0, 420.0),
            "A5" => (148.0, 210.0),
            "B5" => (176.0, 250.0),
            _ => (210.0, 297.0), // A4
        };
        if self.landscape { (h, w) } else { (w, h) }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "paper": self.paper,
            "landscape": self.landscape,
            "left": self.left_mm,
            "right": self.right_mm,
            "top": self.top_mm,
            "bottom": self.bottom_mm,
            "header": self.header,
            "footer": self.footer,
        })
    }

    pub fn from_json(v: &Value) -> Self {
        let mut p = Self::default();
        if let Some(o) = v.as_object() {
            if let Some(s) = o.get("paper").and_then(Value::as_str) {
                if PAPER_NAMES.contains(&s) {
                    p.paper = s.to_string();
                }
            }
            if let Some(b) = o.get("landscape").and_then(Value::as_bool) {
                p.landscape = b;
            }
            if let Some(x) = o.get("left").and_then(Value::as_f64) {
                p.left_mm = (x as f32).clamp(0.0, 100.0);
            }
            if let Some(x) = o.get("right").and_then(Value::as_f64) {
                p.right_mm = (x as f32).clamp(0.0, 100.0);
            }
            if let Some(x) = o.get("top").and_then(Value::as_f64) {
                p.top_mm = (x as f32).clamp(0.0, 100.0);
            }
            if let Some(x) = o.get("bottom").and_then(Value::as_f64) {
                p.bottom_mm = (x as f32).clamp(0.0, 100.0);
            }
            if let Some(s) = o.get("header").and_then(Value::as_str) {
                p.header = s.to_string();
            }
            if let Some(s) = o.get("footer").and_then(Value::as_str) {
                p.footer = s.to_string();
            }
        }
        p
    }
}

/// Expand Notepad header/footer codes (`&f`, `&p`, `&d`, `&t`, `&l`, `&c`, `&r`, `&&`)
/// into `(left, center, right)` segments.
pub fn expand_header_footer(fmt: &str, doc_name: &str, page_no: usize) -> (String, String, String) {
    let mut left = String::new();
    let mut center = String::new();
    let mut right = String::new();
    let mut slot = 'c';
    let mut cur = String::new();
    let chars: Vec<char> = fmt.chars().collect();
    let (date_str, time_str) = current_date_time_parts();

    let flush = |slot: char, cur: &mut String, l: &mut String, c: &mut String, r: &mut String| {
        match slot {
            'l' => l.push_str(cur),
            'r' => r.push_str(cur),
            _ => c.push_str(cur),
        }
        cur.clear();
    };

    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '&' && i + 1 < chars.len() {
            let code = chars[i + 1].to_ascii_lowercase();
            i += 2;
            match code {
                'f' => cur.push_str(doc_name),
                'p' => cur.push_str(&page_no.to_string()),
                'd' => cur.push_str(&date_str),
                't' => cur.push_str(&time_str),
                'l' | 'c' | 'r' => {
                    flush(slot, &mut cur, &mut left, &mut center, &mut right);
                    slot = code;
                }
                '&' => cur.push('&'),
                _ => {}
            }
        } else {
            cur.push(chars[i]);
            i += 1;
        }
    }
    flush(slot, &mut cur, &mut left, &mut center, &mut right);
    (left, center, right)
}

fn current_date_time_parts() -> (String, String) {
    unsafe {
        let mut t: libc::time_t = 0;
        libc::time(&mut t);
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        (
            format!(
                "{:04}-{:02}-{:02}",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday
            ),
            format!("{:02}:{:02}", tm.tm_hour, tm.tm_min),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeModePref {
    Plain,
    Code,
    Auto,
}

impl CodeModePref {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Code => "code",
            Self::Auto => "auto",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "plain" | "simple" | "classic" | "false" | "0" | "no" | "off" => Some(Self::Plain),
            "code" | "true" | "1" | "yes" | "on" => Some(Self::Code),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct NotepadSettings {
    pub width: i32,
    pub height: i32,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub maximized: bool,
    pub wrap: bool,
    pub statusbar: bool,
    pub zoom: i32,
    pub theme: String, // "follow" | "dark" | "light"
    pub super_mode: bool,
    pub code_mode: CodeModePref,
    pub restore_unsaved: bool,
    pub keep_on_close: bool,
    pub font_family: Option<String>,
    pub font_style: String,
    pub font_pt: f32,
    pub new_eol: Eol,
    pub find_what: String,
    pub find_repl: String,
    pub find_case: bool,
    pub find_wrap: bool,
    pub last_dir: String,
    pub page: PageSetup,
}

impl Default for NotepadSettings {
    fn default() -> Self {
        Self {
            width: 1000,
            height: 640,
            x: None,
            y: None,
            maximized: false,
            wrap: false,
            statusbar: true,
            zoom: 100,
            theme: "follow".to_string(),
            super_mode: false,
            code_mode: CodeModePref::Plain,
            restore_unsaved: true,
            keep_on_close: false,
            font_family: None,
            font_style: String::new(),
            font_pt: 11.0,
            new_eol: Eol::Lf,
            find_what: String::new(),
            find_repl: String::new(),
            find_case: false,
            find_wrap: false,
            last_dir: String::new(),
            page: PageSetup::default(),
        }
    }
}

pub fn settings_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_NOTEPAD_SETTINGS") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("notepad")
        .join("settings.json")
}

fn rundir_env_override() -> Option<PathBuf> {
    env::var("NFUA_NOTEPAD_RUNDIR")
        .ok()
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
}

pub fn rundir() -> PathBuf {
    if let Some(d) = rundir_env_override() {
        return d;
    }
    let uid = unsafe { libc::geteuid() };
    if let Ok(base) = env::var("XDG_RUNTIME_DIR") {
        let p = PathBuf::from(base);
        if paths::verify_private_dir(&p, uid) {
            return p.join("nfua").join("notepad");
        }
    }
    // Never fall back to a predictable world-writable `/tmp/nfua-notepad-<uid>` directory;
    // keep runtime state inside the user's private state hierarchy.
    paths::xdg_base(XdgKind::State)
        .join("nfua")
        .join("notepad")
        .join("run")
}

fn ensure_private_rundir(d: &Path) -> bool {
    let uid = unsafe { libc::geteuid() };
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    if builder.create(d).is_err() {
        return false;
    }
    let _ = fs::set_permissions(d, fs::Permissions::from_mode(0o700));
    paths::verify_private_dir(d, uid)
}

fn rundir_is_safe(d: &Path, allow_lax_test_perms: bool) -> bool {
    let uid = unsafe { libc::geteuid() };
    if paths::verify_private_dir(d, uid) {
        return true;
    }
    if allow_lax_test_perms {
        if let Ok(meta) = fs::symlink_metadata(d) {
            return meta.file_type().is_dir() && meta.uid() == uid;
        }
    }
    false
}

/// Verify `pid` belongs to the current user and its `/proc/<pid>/exe` is NFUA Notepad.
pub fn is_notepad_pid(pid: i32) -> bool {
    if pid <= 1 {
        return false;
    }
    let uid = unsafe { libc::geteuid() };
    let Ok(pmeta) = fs::metadata(format!("/proc/{pid}")) else {
        return false;
    };
    if pmeta.uid() != uid {
        return false;
    }
    let exe_link = format!("/proc/{pid}/exe");
    let Ok(target) = fs::read_link(&exe_link) else {
        return false;
    };
    if let (Ok(my_meta), Ok(t_meta)) = (
        env::current_exe().and_then(fs::metadata),
        fs::metadata(&exe_link),
    ) {
        if my_meta.dev() == t_meta.dev() && my_meta.ino() == t_meta.ino() {
            return true;
        }
    }
    let fname = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .trim_end_matches(" (deleted)");
    matches!(fname, "nfua-notepad" | "nfua-notepad-rs")
}

fn proc_start_time(pid: i32) -> Option<String> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = stat.rfind(')')?;
    let fields: Vec<&str> = stat[rparen + 2..].split_whitespace().collect();
    fields.get(19).map(|s| (*s).to_string())
}

pub fn register_pid() {
    let d = rundir();
    if !ensure_private_rundir(&d) {
        return;
    }
    let pid = std::process::id() as i32;
    if let Some(st) = proc_start_time(pid) {
        let p = d.join(pid.to_string());
        if let Ok(mut f) = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&p)
        {
            let _ = f.write_all(st.as_bytes());
        }
    }
}

pub fn unregister_pid() {
    let pid = std::process::id();
    let d = rundir();
    if rundir_is_safe(&d, rundir_env_override().is_some()) {
        let _ = fs::remove_file(d.join(pid.to_string()));
    }
}

pub fn running_pids() -> Vec<i32> {
    let mut out = Vec::new();
    let d = rundir();
    if !rundir_is_safe(&d, rundir_env_override().is_some()) {
        return out;
    }
    let Ok(rd) = fs::read_dir(&d) else {
        return out;
    };
    for ent in rd.flatten() {
        let name = ent.file_name();
        let Some(ns) = name.to_str() else { continue };
        let Ok(pid) = ns.parse::<i32>() else { continue };
        let p = ent.path();
        let Ok(saved) = fs::read_to_string(&p) else {
            continue;
        };
        if proc_start_time(pid).as_deref() == Some(saved.trim()) && is_notepad_pid(pid) {
            out.push(pid);
        } else {
            let _ = fs::remove_file(&p);
        }
    }
    out.sort_unstable();
    out
}

fn send_signal_to_running(sig: libc::c_int) {
    let self_pid = std::process::id() as i32;
    for pid in running_pids() {
        if pid != self_pid && is_notepad_pid(pid) {
            unsafe {
                libc::kill(pid, sig);
            }
        }
    }
}

impl NotepadSettings {
    pub fn load() -> Self {
        Self::load_from(&settings_path())
    }

    pub fn load_from(path: &Path) -> Self {
        let mut s = Self::default();
        let raw = config::read(path);
        if let Some(v) = raw.get("width").and_then(Value::as_i64) {
            s.width = (v as i32).clamp(320, 3840);
        }
        if let Some(v) = raw.get("height").and_then(Value::as_i64) {
            s.height = (v as i32).clamp(240, 2160);
        }
        if let Some(v) = raw.get("x").and_then(Value::as_i64) {
            s.x = Some(v as i32);
        }
        if let Some(v) = raw.get("y").and_then(Value::as_i64) {
            s.y = Some(v as i32);
        }
        if let Some(v) = raw.get("maximized").and_then(Value::as_bool) {
            s.maximized = v;
        }
        if let Some(v) = raw.get("wrap").and_then(Value::as_bool) {
            s.wrap = v;
        }
        if let Some(v) = raw.get("statusbar").and_then(Value::as_bool) {
            s.statusbar = v;
        }
        if let Some(v) = raw.get("zoom").and_then(Value::as_i64) {
            s.zoom = (v as i32).clamp(10, 500);
        }
        if let Some(v) = raw.get("theme").and_then(Value::as_str) {
            if matches!(v, "follow" | "dark" | "light") {
                s.theme = v.to_string();
            }
        } else if raw.get("dark").and_then(Value::as_bool) == Some(true) {
            s.theme = "dark".to_string();
        }
        if let Some(v) = raw.get("super").and_then(Value::as_bool) {
            s.super_mode = v;
            if v {
                s.code_mode = CodeModePref::Code;
            }
        }
        if let Some(v) = raw.get("code_mode") {
            match v {
                Value::Bool(b) => {
                    s.code_mode = if *b { CodeModePref::Code } else { CodeModePref::Plain };
                    s.super_mode = *b;
                }
                Value::String(st) => {
                    if let Some(cm) = CodeModePref::from_str_opt(st) {
                        s.code_mode = cm;
                        s.super_mode = cm == CodeModePref::Code;
                    }
                }
                _ => {}
            }
        }
        if let Some(v) = raw.get("restore_unsaved").and_then(Value::as_bool) {
            s.restore_unsaved = v;
        }
        if let Some(v) = raw.get("keep_on_close").and_then(Value::as_bool) {
            s.keep_on_close = v;
        }
        if let Some(v) = raw.get("font_family") {
            s.font_family = match v {
                Value::String(st) if !st.is_empty() && st != "default" => Some(st.clone()),
                _ => None,
            };
        }
        if let Some(v) = raw.get("font_style").and_then(Value::as_str) {
            s.font_style = v.to_string();
        }
        if let Some(v) = raw.get("font_pt").and_then(Value::as_f64) {
            s.font_pt = (v as f32).clamp(1.0, 200.0);
        }
        if let Some(v) = raw.get("new_eol").and_then(Value::as_str) {
            if let Some(e) = Eol::from_setting(v) {
                s.new_eol = e;
            }
        }
        if let Some(f) = raw.get("find").and_then(Value::as_object) {
            if let Some(w) = f.get("what").and_then(Value::as_str) {
                s.find_what = w.to_string();
            }
            if let Some(r) = f.get("repl").and_then(Value::as_str) {
                s.find_repl = r.to_string();
            }
            if let Some(c) = f.get("case").and_then(Value::as_bool) {
                s.find_case = c;
            }
            if let Some(w) = f.get("wrap").and_then(Value::as_bool) {
                s.find_wrap = w;
            }
        }
        if let Some(v) = raw.get("last_dir").and_then(Value::as_str) {
            s.last_dir = v.to_string();
        }
        if let Some(pv) = raw.get("page") {
            s.page = PageSetup::from_json(pv);
        }
        s
    }

    pub fn effective_dark(&self) -> bool {
        self.dark_for(&theme::current_theme())
    }

    /// Dark mode for this settings' theme preference against an already-read shell theme.
    pub fn dark_for(&self, th: &theme::ThemeSnapshot) -> bool {
        match self.theme.as_str() {
            "dark" => true,
            "light" => false,
            _ => th.apps_mode != ThemeMode::Light,
        }
    }

    pub fn save_changes(&self, changes: Map<String, Value>) {
        let path = settings_path();
        let _ = config::merge_write(&path, &changes, &[], true);
    }

    pub fn initial_code_mode(&self, is_code_file: bool) -> bool {
        match self.code_mode {
            CodeModePref::Code => true,
            CodeModePref::Auto => is_code_file || self.super_mode,
            CodeModePref::Plain => self.super_mode,
        }
    }

    pub fn view_json(&self) -> Value {
        json!({
            "wrap": self.wrap,
            "statusbar": self.statusbar,
            "zoom": self.zoom,
            "theme": self.theme,
            "super": self.super_mode,
            "code_mode": self.code_mode.as_str(),
            "restore_unsaved": self.restore_unsaved,
            "keep_on_close": self.keep_on_close,
            "font_family": self.font_family,
            "font_style": self.font_style,
            "font_pt": self.font_pt,
            "new_eol": self.new_eol.key_name(),
            "dark": self.theme == "dark",
        })
    }
}

const KEY_HELP: &[(&str, &str, &str, &str)] = &[
    ("wrap", "on/off", "false", "Format > Word Wrap"),
    ("statusbar", "on/off", "true", "View > Status Bar"),
    ("zoom", "10..500", "100", "zoom percent"),
    (
        "theme",
        "follow, dark, light",
        "\"follow\"",
        "View > Theme: follow the shell, or pin Dark / Light",
    ),
    (
        "dark",
        "on/off",
        "false",
        "old View > Dark Theme: true = theme dark, false = follow the shell",
    ),
    ("super", "on/off", "false", "View > Code Mode (legacy alias)"),
    (
        "code_mode",
        "plain, code, auto",
        "\"plain\"",
        "View > Code Mode / menubar Plain|Code pill toggle",
    ),
    (
        "restore_unsaved",
        "on/off",
        "true",
        "View > Restore Unsaved Text on Start",
    ),
    (
        "keep_on_close",
        "on/off",
        "false",
        "View > Keep Unsaved Text When Closing",
    ),
    (
        "font_family",
        "name or default",
        "null",
        "font family; default = the shell's ui font role",
    ),
    ("font_style", "text", "\"\"", "font style name, e.g. Regular, Bold"),
    ("font_pt", "1..200", "11.0", "font size in points"),
    ("new_eol", "lf, crlf, cr", "\"lf\"", "line ending of new files"),
];

fn parse_bool(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Handle offline CLI control hooks (`--keys`, `--status`, `--get`, `--set`, `--quit`).
/// Returns `Some(exit_code)` when handled, `None` to launch the GUI window.
pub fn try_cli(args: &[String]) -> Option<i32> {
    let first = args.first()?.as_str();
    match first {
        "--keys" => {
            if args.len() == 1 {
                println!("| key | values | default | what it does |");
                println!("|---|---|---|---|");
                for (k, v, d, h) in KEY_HELP {
                    println!("| `{k}` | {v} | `{d}` | {h} |");
                }
                return Some(0);
            }
            if args.len() == 2 && args[1] == "--json" {
                let mut m = Map::new();
                for (k, v, _d, h) in KEY_HELP {
                    m.insert(
                        (*k).to_string(),
                        json!({"takes": v, "help": h}),
                    );
                }
                println!("{}", serde_json::to_string_pretty(&Value::Object(m)).unwrap_or_default());
                return Some(0);
            }
            eprintln!("usage: nfua-notepad-rs --keys [--json]");
            Some(2)
        }
        "--status" => {
            let st = NotepadSettings::load();
            let pids = running_pids();
            let keys_obj: Map<String, Value> = KEY_HELP
                .iter()
                .map(|(k, _, _, h)| ((*k).to_string(), Value::String((*h).to_string())))
                .collect();
            let effective = if st.effective_dark() { "dark" } else { "light" };
            let out = json!({
                "app": "nfua-notepad",
                "version": APP_VERSION,
                "running": !pids.is_empty(),
                "pids": pids,
                "settings_file": settings_path().to_string_lossy(),
                "settings": st.view_json(),
                "keys": keys_obj,
                "theme": effective,
                "theme_which": "apps",
                "theme_setting": st.theme,
            });
            println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
            Some(0)
        }
        "--get" => {
            if args.len() != 2 {
                eprintln!("usage: nfua-notepad-rs --get KEY");
                return Some(2);
            }
            let key = args[1].as_str();
            let st = NotepadSettings::load();
            let view = st.view_json();
            let Some(val) = view.get(key) else {
                eprintln!("unknown key '{key}'");
                return Some(2);
            };
            println!("{val}");
            Some(0)
        }
        "--set" => {
            let (key, val_str) = if args.len() == 2 {
                if let Some((k, v)) = args[1].split_once('=') {
                    (k, v)
                } else {
                    eprintln!("usage: nfua-notepad-rs --set KEY=VALUE");
                    return Some(2);
                }
            } else if args.len() == 3 {
                (args[1].as_str(), args[2].as_str())
            } else {
                eprintln!("usage: nfua-notepad-rs --set KEY=VALUE");
                return Some(2);
            };

            let mut changes = Map::new();
            match key {
                "wrap" | "statusbar" | "restore_unsaved" | "keep_on_close" => {
                    let Some(b) = parse_bool(val_str) else {
                        eprintln!("bad value: {key} must be true/false");
                        return Some(2);
                    };
                    changes.insert(key.to_string(), Value::Bool(b));
                }
                "super" => {
                    let Some(b) = parse_bool(val_str) else {
                        eprintln!("bad value: super must be true/false");
                        return Some(2);
                    };
                    changes.insert("super".to_string(), Value::Bool(b));
                    changes.insert(
                        "code_mode".to_string(),
                        Value::String(if b { "code" } else { "plain" }.to_string()),
                    );
                }
                "code_mode" => {
                    let Some(cm) = CodeModePref::from_str_opt(val_str) else {
                        eprintln!("bad value: code_mode must be plain, code, or auto");
                        return Some(2);
                    };
                    changes.insert("code_mode".to_string(), Value::String(cm.as_str().to_string()));
                    changes.insert("super".to_string(), Value::Bool(cm == CodeModePref::Code));
                }
                "dark" => {
                    let Some(b) = parse_bool(val_str) else {
                        eprintln!("bad value: dark must be true/false");
                        return Some(2);
                    };
                    changes.insert(
                        "theme".to_string(),
                        Value::String(if b { "dark" } else { "follow" }.to_string()),
                    );
                }
                "theme" => {
                    let v = val_str.trim().to_ascii_lowercase();
                    if !matches!(v.as_str(), "follow" | "dark" | "light") {
                        eprintln!("bad value: theme must be follow, dark, or light");
                        return Some(2);
                    }
                    changes.insert("theme".to_string(), Value::String(v));
                }
                "zoom" => {
                    let Ok(z) = val_str.trim().parse::<i32>() else {
                        eprintln!("bad value: zoom must be 10..500");
                        return Some(2);
                    };
                    if !(10..=500).contains(&z) {
                        eprintln!("bad value: zoom must be 10..500");
                        return Some(2);
                    }
                    changes.insert("zoom".to_string(), json!(z));
                }
                "font_pt" => {
                    let Ok(pt) = val_str.trim().parse::<f64>() else {
                        eprintln!("bad value: font_pt must be 1..200");
                        return Some(2);
                    };
                    if !(1.0..=200.0).contains(&pt) {
                        eprintln!("bad value: font_pt must be 1..200");
                        return Some(2);
                    }
                    changes.insert("font_pt".to_string(), json!(pt));
                }
                "font_family" => {
                    let v = val_str.trim();
                    if v.is_empty() || v.eq_ignore_ascii_case("default") || v.eq_ignore_ascii_case("null") {
                        changes.insert("font_family".to_string(), Value::Null);
                    } else {
                        changes.insert("font_family".to_string(), Value::String(v.to_string()));
                    }
                }
                "font_style" => {
                    changes.insert("font_style".to_string(), Value::String(val_str.to_string()));
                }
                "new_eol" => {
                    let Some(e) = Eol::from_setting(val_str) else {
                        eprintln!("bad value: new_eol must be lf, crlf, or cr");
                        return Some(2);
                    };
                    changes.insert("new_eol".to_string(), Value::String(e.as_str().to_string()));
                }
                _ => {
                    eprintln!("unknown key '{key}'");
                    return Some(2);
                }
            }
            let p = settings_path();
            if let Err(e) = config::merge_write(&p, &changes, &[], true) {
                eprintln!("save error: {e}");
                return Some(1);
            }
            send_signal_to_running(libc::SIGUSR1);
            Some(0)
        }
        "--quit" => {
            send_signal_to_running(libc::SIGTERM);
            Some(0)
        }
        _ => None,
    }
}
