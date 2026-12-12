//! `--doctor [--json] [--installed]` consistency checks over the whole shell,
//! including native `x11rb` `XWatch` property-change monitoring and `libXss`
//! idle-time querying for the 10-second idle wake-up check.

use crate::env_paths::{
    expand_tilde, fnmatch, format_local_time, is_executable_file, is_interpreter,
    midnight_today_epoch, now_epoch_f64, run_cmd, shlex_split, which_in_path, AppSpec,
    ShellContext,
};
use crate::licences;
use crate::proc_scan::{
    find_procs, real_displays, resident_env_leaks, scan, session_env, status_env, switches,
    talks_x, user_procs_map, user_x_servers, ProcEntry,
};
use crate::regex_lite::Regex;
use crate::status::{
    app_in_dpkg, app_installed, app_status, dpkg_packages, git_info, own_status, pretty_json_1,
    read_json, shell_theme, status_cmd, theme_of, OwnTiming, STATUS_LIMIT,
};
use crate::toml_lite::{self, Value};
use crate::units::{list_units, load_units, unit_state};
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::env;
use std::ffi::CString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConnectionExt as XprotoExt, EventMask,
};
use x11rb::protocol::Event as X11Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperExt;

pub const IDLE_SECONDS: u64 = 10;
pub const IDLE_LIMIT: u64 = 5;
pub const IDLE_TRIES: usize = 3;

pub const QT_EXIT_CHECK: &str =
    "Qt test files end with testing.qt_exit / qt.leave, not a bare sys.exit (report only)";
pub const SUDO_CHECK: &str = "no GUI code runs `sudo -n` for a change (polkit / pkexec instead; read-only probes, tests, installers, root helpers excepted)";
pub const COUNT_STATUS_CHECK: &str =
    "tests/*.sh pass exit status to summary count helper (information for adoption)";
pub const PACKAGED_HOTKEYS_CHECK: &str =
    "packaged hotkeys cover documented shell shortcuts without conflicts";
pub const ELF_AGE_CHECK: &str = "compiled ELF binaries match their C/C++ sources";
pub const POLKIT_AGENTS_CHECK: &str = "exactly one polkit authentication agent is active";
pub const LAYOUT_CHECK: &str = "library layout: where apps find the library and root helpers (distro or development PC; report only)";
pub const LICENCE_CHECK: &str =
    "release: every repo has the Unlicense as its root LICENSE (gate A, decision Q2)";

const CORE_PACKAGED_HOTKEYS: &[&str] = &[
    "<Super>e",
    "<Super>l",
    "<Super>p",
    "<Super>i",
    "<Super>a",
    "<Super>s",
    "<Super>r",
    "<Super>v",
    "<Super>x",
    "<Super>g",
    "<Primary><Alt>Delete",
    "<Primary><Shift>Escape",
    "<Super>d",
    "<Super>Left",
    "<Super>Right",
    "<Super>Up",
    "<Super>Down",
];

const BUSY_FIELDS: &[&str] = &[
    "visible",
    "open",
    "shown",
    "overlay_open",
    "editor_open",
    "countdown",
    "editing",
    "menu_open",
    "windows",
    "jobs",
];

const SUDO_READ_ONLY: &[&str] = &[
    "smartctl",
    "dmidecode",
    "journalctl",
    "dmesg",
    "cat",
    "head",
    "tail",
    "ls",
    "stat",
    "test",
    "true",
    "id",
    "lspci",
    "lsusb",
    "lsblk",
    "blkid",
    "sensors",
    "wc",
    "grep",
    "readlink",
    "lshw",
    "getfacl",
    "nvidia-smi",
];

const CPP_SRC_EXTS: &[&str] = &[".c", ".cc", ".cpp", ".cxx", ".h", ".hh", ".hpp"];

#[derive(Debug, Clone, Serialize)]
pub struct DoctorCheck {
    pub check: String,
    pub ok: bool,
    pub unknown: bool,
    pub known: String,
    pub found: usize,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<bool>,
}

#[derive(Debug, Clone, Default)]
pub struct StartupProfile {
    pub title: String,
    pub off: BTreeSet<String>,
    pub error: String,
}

fn expand_home_word(word: &str, home: &Path) -> String {
    let h = home.to_string_lossy();
    let bin = format!("{}/.local/bin/", h);
    let s = word
        .replace("$B/", &bin)
        .replace("${HOME}", &h)
        .replace("$HOME", &h);
    if s.starts_with('~') {
        expand_tilde(&s, home)
    } else {
        s
    }
}

fn lead_words(mut words: Vec<String>, shell: bool) -> Vec<String> {
    let mut i = 0;
    while i < words.len() {
        let w = &words[i];
        let is_assign = w
            .split_once('=')
            .map(|(k, _)| {
                !k.is_empty()
                    && (k.as_bytes()[0].is_ascii_alphabetic() || k.as_bytes()[0] == b'_')
                    && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            })
            .unwrap_or(false);
        if is_assign {
            i += 1;
            continue;
        }
        let base = Path::new(w).file_name().and_then(|s| s.to_str()).unwrap_or(w);
        if base == "env" {
            i += 1;
            while i < words.len() && words[i].starts_with('-') {
                let opt = words[i].as_str();
                i += 1;
                if matches!(opt, "-u" | "--unset" | "-C" | "--chdir" | "-S" | "--split-string")
                    && i < words.len()
                {
                    i += 1;
                }
            }
            continue;
        }
        if shell && matches!(w.as_str(), "exec" | "command" | "builtin") {
            i += 1;
            while i < words.len() && words[i].starts_with('-') && words[i] != "--" {
                let opt = words[i].as_str();
                i += 1;
                if opt == "-a" && i < words.len() {
                    i += 1;
                }
            }
            if i < words.len() && words[i] == "--" {
                i += 1;
            }
            continue;
        }
        break;
    }
    words.drain(0..i);
    words
}

fn sh_first_words(text: &str) -> Vec<String> {
    let Ok(tokens) = shlex_split(text, true) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for tok in tokens {
        if matches!(
            tok.as_str(),
            ";" | "&" | "&&" | "|" | "||" | "(" | ")" | ";;" | "|&" | "<" | ">" | ">>" | "<<" | "&>"
        ) || (!tok.is_empty() && tok.chars().all(|c| ";&|()<>".contains(c)))
        {
            break;
        }
        out.push(tok);
    }
    out
}

pub fn programs_of(command: &str, home: &Path) -> Vec<(String, bool)> {
    programs_of_inner(command, home, false, 0)
}

fn programs_of_inner(command: &str, home: &Path, shell: bool, depth: usize) -> Vec<(String, bool)> {
    let words = if shell {
        sh_first_words(command)
    } else {
        match shlex_split(command, true) {
            Ok(w) => w,
            Err(_) => return vec![(command.to_string(), false)],
        }
    };
    let words = lead_words(words, shell);
    if words.is_empty() {
        return Vec::new();
    }
    let prog = expand_home_word(&words[0], home);
    let found = if Path::new(&prog).is_absolute() {
        is_executable_file(Path::new(&prog))
    } else {
        which_in_path(&prog, None).is_some()
    };
    let mut out = vec![(words[0].clone(), found)];
    let base = Path::new(&prog)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if is_interpreter(base) {
        let raw = &words[1..];
        let rest: Vec<String> = raw.iter().map(|w| expand_home_word(w, home)).collect();
        if base.starts_with("python") {
            for (w, x) in raw.iter().zip(rest.iter()) {
                if w.starts_with('-') {
                    continue;
                }
                if Path::new(x).is_absolute() {
                    out.push((w.clone(), Path::new(x).is_file()));
                }
                break;
            }
        } else if let Some(idx) = rest.iter().position(|r| r == "-c") {
            if idx + 1 < raw.len() && depth < 4 {
                out.extend(programs_of_inner(&raw[idx + 1], home, true, depth + 1));
            }
        } else if let Some(first) = rest.first() {
            if !first.starts_with('-') && Path::new(first).is_absolute() {
                out.push((raw[0].clone(), Path::new(first).is_file()));
            }
        }
    }
    out
}

pub fn starts_program(command: &str, home: &Path) -> Option<String> {
    let progs = programs_of(command, home);
    progs.first().map(|(w, _)| expand_home_word(w, home))
}

pub fn canon_hotkey(key: &str) -> String {
    let mut s = key.trim();
    let mut mods: Vec<String> = Vec::new();
    while s.starts_with('<') {
        let Some(end) = s.find('>') else { break };
        let raw_m = &s[1..end];
        let norm = match raw_m.to_ascii_lowercase().as_str() {
            "control" | "ctrl" | "primary" => "Primary".to_string(),
            "alt" | "mod1" => "Alt".to_string(),
            "shift" => "Shift".to_string(),
            "super" | "mod4" => "Super".to_string(),
            "meta" => "Meta".to_string(),
            "hyper" => "Hyper".to_string(),
            _ => raw_m.to_string(),
        };
        if !mods.contains(&norm) {
            mods.push(norm);
        }
        s = &s[end + 1..];
    }
    mods.sort_by(|a, b| {
        let ord = |m: &str| match m {
            "Primary" => 0,
            "Alt" => 1,
            "Shift" => 2,
            "Super" => 3,
            "Meta" => 4,
            "Hyper" => 5,
            _ => 99,
        };
        ord(a).cmp(&ord(b)).then_with(|| a.cmp(b))
    });
    let key_part = if s.len() == 1 && s.chars().next().unwrap().is_alphabetic() {
        s.to_ascii_lowercase()
    } else {
        s.to_string()
    };
    let mut out = String::new();
    for m in mods {
        out.push('<');
        out.push_str(&m);
        out.push('>');
    }
    out.push_str(&key_part);
    out
}

pub fn desktop_file(name: &str, home: &Path) -> Option<PathBuf> {
    let data_home = env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"));
    let mut dirs = vec![data_home.join("applications")];
    let data_dirs = env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".to_string());
    for d in data_dirs.split(':').filter(|s| !s.is_empty()) {
        dirs.push(Path::new(d).join("applications"));
    }
    dirs.push(PathBuf::from("/usr/share/applications"));
    dirs.push(PathBuf::from("/var/lib/snapd/desktop/applications"));
    dirs.push(PathBuf::from("/var/lib/flatpak/exports/share/applications"));

    let alt = name.replacen('-', "/", 1);
    for d in dirs {
        for cand in [name, alt.as_str()] {
            let p = d.join(cand);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

pub fn desktop_exec(file: &Path) -> Option<String> {
    let text = fs::read_to_string(file).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Exec=") {
            // Strip %f, %u, %F, %U etc.
            let mut out = String::new();
            let mut chars = rest.trim().chars().peekable();
            while let Some(c) = chars.next() {
                if c == '%' {
                    if let Some(&nx) = chars.peek() {
                        if nx.is_ascii_alphabetic() {
                            chars.next();
                            continue;
                        }
                    }
                }
                out.push(c);
            }
            return Some(out);
        }
        if line.starts_with('[') && !line.contains("Desktop Entry") {
            break;
        }
    }
    None
}

fn name_variants(name: &str, ctx: &ShellContext) -> Vec<String> {
    let Some(table) = ctx.legacy.get("folder") else {
        return vec![name.to_string()];
    };
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (new_n, olds) in table {
        let mut all = vec![new_n.clone()];
        for o in olds {
            if o != new_n {
                all.push(o.clone());
            }
        }
        for n in &all {
            groups.insert(n.clone(), all.clone());
        }
    }
    let mut best: Option<&String> = None;
    for n in groups.keys() {
        if (name == n.as_str()
            || name.starts_with(&format!("{}-", n))
            || name.starts_with(&format!("{}.", n)))
            && best.map(|b| n.len() > b.len()).unwrap_or(true)
        {
            best = Some(n);
        }
    }
    let Some(b) = best else {
        return vec![name.to_string()];
    };
    let rest = &name[b.len()..];
    let mut out = vec![name.to_string()];
    for g in &groups[b] {
        let cand = format!("{}{}", g, rest);
        if cand != name {
            out.push(cand);
        }
    }
    out
}

fn catalog_has(name: &str, files: &BTreeSet<String>, ctx: &ShellContext) -> bool {
    if name_variants(name, ctx).iter().any(|v| files.contains(v)) {
        return true;
    }
    if let Some(pkg) = ctx.packaged_autostart.get(name) {
        if files.contains(pkg) {
            return true;
        }
    }
    ctx.packaged_autostart
        .iter()
        .any(|(k, v)| v == name && files.contains(k))
}

fn rebound_keys(ctx: &ShellContext) -> BTreeSet<String> {
    let exe = ctx.home.join(".local/bin/nfua-keybinder");
    if !is_executable_file(&exe) {
        return BTreeSet::new();
    }
    let (rc, out, _) = run_cmd(
        &[exe.to_string_lossy().into_owned(), "--changed-keys".into()],
        15.0,
        None,
        None,
    );
    if rc != Some(0) {
        return BTreeSet::new();
    }
    out.lines()
        .filter_map(|l| l.trim().strip_prefix("/commands/custom/").map(String::from))
        .collect()
}

pub fn startup_profile(ctx: &ShellContext) -> Option<StartupProfile> {
    let exe = env::var_os("NFUA_SHELL_STARTUP")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| ctx.home.join(".local/bin/nfua-startup"));
    if !is_executable_file(&exe) {
        return None;
    }
    let mut env_map = ctx.clean_env(&["DISPLAY", "WAYLAND_DISPLAY"]);
    env_map.insert("QT_QPA_PLATFORM".into(), "offscreen".into());
    let exe_s = exe.to_string_lossy().into_owned();
    let (rc, out, _) = run_cmd(
        &[
            exe_s.clone(),
            "--profile".into(),
            "status".into(),
            "--json".into(),
        ],
        15.0,
        Some(&env_map),
        None,
    );
    let st = if rc == Some(0) { read_json(&out) } else { None }?;
    let obj = st.as_object()?;
    let cur = obj.get("current")?.as_str()?;
    if cur.is_empty() {
        return None;
    }
    let applied = obj.get("applied").and_then(JsonValue::as_str).unwrap_or("");
    let outdated = obj.get("outdated").and_then(JsonValue::as_object);
    let effective = if cur != "full" && cur != "custom" {
        Some(cur)
    } else if cur == "custom"
        && !applied.is_empty()
        && applied != "full"
        && applied != "custom"
        && outdated
            .and_then(|o| o.get("profile"))
            .and_then(JsonValue::as_str)
            == Some(applied)
    {
        Some(applied)
    } else {
        None
    };

    let Some(eff) = effective else {
        return Some(StartupProfile {
            title: if cur == "full" { "Full".into() } else { cur.into() },
            off: BTreeSet::new(),
            error: String::new(),
        });
    };

    let (rc2, out2, _) = run_cmd(
        &[
            exe_s,
            "--profile".into(),
            "show".into(),
            eff.into(),
            "--json".into(),
        ],
        15.0,
        Some(&env_map),
        None,
    );
    let sh = if rc2 == Some(0) { read_json(&out2) } else { None };
    let Some(items) = sh
        .as_ref()
        .and_then(JsonValue::as_object)
        .and_then(|o| o.get("items"))
        .and_then(JsonValue::as_array)
    else {
        return Some(StartupProfile {
            title: eff.to_string(),
            off: BTreeSet::new(),
            error: format!(
                "`nfua-startup --profile show {} --json` gave no item list",
                eff
            ),
        });
    };
    let title_raw = sh
        .as_ref()
        .and_then(JsonValue::as_object)
        .and_then(|o| o.get("title"))
        .and_then(JsonValue::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(eff);
    let title = if cur == "custom" {
        format!("{} (customised)", title_raw)
    } else {
        title_raw.to_string()
    };

    let od_items: BTreeSet<String> = outdated
        .and_then(|o| o.get("items"))
        .and_then(JsonValue::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default();

    let mut off = BTreeSet::new();
    for i in items {
        let Some(io) = i.as_object() else { continue };
        let Some(id) = io.get("id").and_then(JsonValue::as_str) else {
            continue;
        };
        if io.get("profile") == Some(&JsonValue::Bool(false))
            && (cur != "custom"
                || io.get("now") == Some(&JsonValue::Bool(false))
                || !od_items.contains(id))
        {
            off.insert(id.to_string());
        }
    }
    Some(StartupProfile {
        title,
        off,
        error: String::new(),
    })
}

fn off_by_profile(
    app: &AppSpec,
    prof: Option<&StartupProfile>,
    autostart: Option<&str>,
    role: Option<&str>,
) -> bool {
    let Some(p) = prof else { return false };
    if p.off.is_empty() {
        return false;
    }
    app.startup_items.iter().any(|e| {
        p.off.contains(&e.item)
            && ((autostart.is_some() && e.autostart.as_deref() == autostart)
                || (role.is_some() && e.role.as_deref() == role))
    })
}

pub fn is_live_usb() -> bool {
    if Path::new("/cdrom/casper").is_dir() {
        return true;
    }
    if let Ok(text) = fs::read_to_string("/proc/cmdline") {
        if text.split_whitespace().any(|w| w == "boot=casper") {
            return true;
        }
    }
    false
}

/// Native `x11rb` X11 property-change counter (replaces Python ctypes `XWatch`).
struct XWatch {
    conn: Option<RustConnection>,
    root: u32,
}

impl XWatch {
    fn start(ctx: &ShellContext, real: &[String]) -> Self {
        let env = session_env(ctx, real).map(|(e, _)| e);
        let Some(disp) = env.as_ref().and_then(|e| e.get("DISPLAY")).cloned() else {
            return Self { conn: None, root: 0 };
        };
        if disp.is_empty() {
            return Self { conn: None, root: 0 };
        }
        let Ok((conn, screen_num)) = RustConnection::connect(Some(&disp)) else {
            return Self { conn: None, root: 0 };
        };
        let root = conn.setup().roots[screen_num].root;
        let aux = ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE);
        let _ = conn.change_window_attributes(root, &aux);
        if let Ok(atom_cookie) = conn.intern_atom(false, b"_NET_CLIENT_LIST") {
            if let Ok(atom_reply) = atom_cookie.reply() {
                if let Ok(prop_cookie) = conn.get_property(
                    false,
                    root,
                    atom_reply.atom,
                    x11rb::protocol::xproto::AtomEnum::WINDOW,
                    0,
                    4096,
                ) {
                    if let Ok(prop_reply) = prop_cookie.reply() {
                        if let Some(wins) = prop_reply.value32() {
                            for w in wins {
                                let _ = conn.change_window_attributes(w, &aux);
                            }
                        }
                    }
                }
            }
        }
        let _ = conn.flush();
        Self {
            conn: Some(conn),
            root,
        }
    }

    fn stop(self) -> Option<(u64, u64)> {
        let conn = self.conn?;
        let _ = conn.sync();
        let mut root_n = 0u64;
        let mut other_n = 0u64;
        while let Ok(Some(ev)) = conn.poll_for_event() {
            if let X11Event::PropertyNotify(pn) = ev {
                if pn.window == self.root {
                    root_n += 1;
                } else {
                    other_n += 1;
                }
            }
        }
        Some((root_n, other_n))
    }
}

/// Query XScreenSaver idle time in ms via `dlopen("libX11.so.6")` + `dlopen("libXss.so.1")`.
fn user_idle_ms(ctx: &ShellContext, real: &[String]) -> Option<u64> {
    #[repr(C)]
    struct XScreenSaverInfo {
        window: libc::c_ulong,
        state: libc::c_int,
        kind: libc::c_int,
        til_or_since: libc::c_ulong,
        idle: libc::c_ulong,
        event_mask: libc::c_ulong,
    }
    let env = session_env(ctx, real).map(|(e, _)| e);
    let disp = env
        .as_ref()
        .and_then(|e| e.get("DISPLAY"))
        .cloned()
        .unwrap_or_else(|| ":0".to_string());
    let c_disp = CString::new(disp).ok()?;
    let lib_x11 = CString::new("libX11.so.6").ok()?;
    let lib_xss = CString::new("libXss.so.1").ok()?;

    unsafe {
        let h_x11 = libc::dlopen(lib_x11.as_ptr(), libc::RTLD_LAZY);
        if h_x11.is_null() {
            return None;
        }
        let h_xss = libc::dlopen(lib_xss.as_ptr(), libc::RTLD_LAZY);
        if h_xss.is_null() {
            libc::dlclose(h_x11);
            return None;
        }
        type OpenFn = unsafe extern "C" fn(*const libc::c_char) -> *mut libc::c_void;
        type RootFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_ulong;
        type CloseFn = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
        type QueryFn = unsafe extern "C" fn(
            *mut libc::c_void,
            libc::c_ulong,
            *mut XScreenSaverInfo,
        ) -> libc::c_int;

        let p_open = libc::dlsym(h_x11, c"XOpenDisplay".as_ptr());
        let p_root = libc::dlsym(h_x11, c"XDefaultRootWindow".as_ptr());
        let p_close = libc::dlsym(h_x11, c"XCloseDisplay".as_ptr());
        let p_query = libc::dlsym(h_xss, c"XScreenSaverQueryInfo".as_ptr());

        let mut res = None;
        if !p_open.is_null() && !p_root.is_null() && !p_close.is_null() && !p_query.is_null() {
            let x_open: OpenFn = std::mem::transmute(p_open);
            let x_root: RootFn = std::mem::transmute(p_root);
            let x_close: CloseFn = std::mem::transmute(p_close);
            let xss_query: QueryFn = std::mem::transmute(p_query);
            let dpy = x_open(c_disp.as_ptr());
            if !dpy.is_null() {
                let mut info: XScreenSaverInfo = std::mem::zeroed();
                if xss_query(dpy, x_root(dpy), &mut info) != 0 {
                    res = Some(info.idle as u64);
                }
                x_close(dpy);
            }
        }
        libc::dlclose(h_xss);
        libc::dlclose(h_x11);
        res
    }
}

fn busy_fields(app: &AppSpec, ctx: &ShellContext, st_env: &BTreeMap<String, String>) -> String {
    let Some(cmd) = status_cmd(app, ctx, ctx.installed_system()) else {
        return String::new();
    };
    let (_rc, out, _) = run_cmd(&ctx.argv_of(cmd), 8.0, Some(st_env), None);
    let Some(data) = read_json(&out) else {
        return String::new();
    };
    let Some(obj) = data.as_object() else {
        return String::new();
    };
    let on: Vec<&str> = BUSY_FIELDS
        .iter()
        .copied()
        .filter(|&k| match obj.get(k) {
            Some(JsonValue::Bool(true)) => true,
            Some(JsonValue::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
            Some(JsonValue::String(s)) => !s.is_empty(),
            Some(JsonValue::Array(a)) => !a.is_empty(),
            Some(JsonValue::Object(m)) => !m.is_empty(),
            _ => false,
        })
        .collect();
    on.join(", ")
}

fn idle_check_run(
    ctx: &ShellContext,
    apps: &[&AppSpec],
    table: &[ProcEntry],
    real: &[String],
    st_env: &BTreeMap<String, String>,
) -> (String, Vec<String>, String, bool, String) {
    struct RowState<'a> {
        id: String,
        pid: i32,
        app: &'a AppSpec,
        why: String,
        before: Option<(u64, u64, Option<u64>)>,
        talks_x_val: Option<bool>,
        best: Option<Sample>,
    }
    #[derive(Clone)]
    struct Sample {
        main: u64,
        raw: u64,
        threads: u64,
        x: u64,
        how: String,
        changes: Option<u64>,
        judged: bool,
        input_seen: Option<usize>,
    }

    let mut rows: Vec<RowState> = Vec::new();
    for &a in apps {
        if a.kind != "resident" {
            continue;
        }
        let (live, _) = find_procs(a, table, ctx, real);
        if let Some(m) = live
            .iter()
            .filter(|p| p.role == "main")
            .min_by(|a, b| a.started.total_cmp(&b.started))
        {
            rows.push(RowState {
                id: a.id.clone(),
                pid: m.pid,
                app: a,
                why: busy_fields(a, ctx, st_env),
                before: None,
                talks_x_val: None,
                best: None,
            });
        }
    }

    let wait_secs = env::var("NFUA_SHELL_IDLE_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(IDLE_SECONDS);
    if !rows.is_empty() {
        std::thread::sleep(Duration::from_millis(if wait_secs == 0 { 0 } else { 1500 }));
    }

    let mut quiet = false;
    let mut tries = 0usize;
    for _ in 0..IDLE_TRIES {
        if rows.is_empty() {
            break;
        }
        tries += 1;
        let t0 = Instant::now();
        for r in &mut rows {
            r.before = switches(r.pid);
        }
        let watch = XWatch::start(ctx, real);
        std::thread::sleep(Duration::from_secs(wait_secs));
        let after: Vec<Option<(u64, u64, Option<u64>)>> =
            rows.iter().map(|r| switches(r.pid)).collect();
        let idle_ms = user_idle_ms(ctx, real);
        let elapsed_ms = t0.elapsed().as_millis() as u64;
        let calm = idle_ms.map(|ms| ms >= elapsed_ms).unwrap_or(false);
        let changes = watch.stop().map(|(a, b)| a + b);

        for (r, aft) in rows.iter_mut().zip(after) {
            let (Some(b), Some(a)) = (r.before, aft) else {
                continue;
            };
            let raw = a.0.saturating_sub(b.0);
            let threads = a.1.saturating_sub(b.1);
            let (x, how) = match (a.2, b.2) {
                (Some(ax), Some(bx)) => (ax.saturating_sub(bx), "X event thread".to_string()),
                _ => (0, String::new()),
            };
            let mut d = Sample {
                main: raw.saturating_sub(x),
                raw,
                threads,
                x,
                how: how.clone(),
                changes,
                judged: true,
                input_seen: None,
            };
            if how.is_empty() {
                let tx = *r.talks_x_val.get_or_insert_with(|| talks_x(r.pid) != Some(false));
                if tx && !calm {
                    d.judged = false;
                    d.input_seen = Some(if idle_ms.is_some() { tries } else { 0 });
                }
            }
            if r.app.x_events.as_deref() == Some("windows") && changes != Some(0) {
                d.judged = false;
            }
            let key = |v: &Sample| (!v.judged, v.main, v.raw);
            match &mut r.best {
                None => r.best = Some(d),
                Some(prev) if key(&d) < key(prev) => *prev = d,
                Some(prev) => {
                    if !prev.judged && prev.input_seen.unwrap_or(0) > 0 {
                        prev.input_seen = Some(tries);
                    }
                }
            }
        }
        if idle_ms.is_none() || calm {
            quiet = calm;
            break;
        }
    }

    let mut final_rows = Vec::new();
    for r in rows {
        let Some(best) = r.best else { continue };
        let why = if !r.why.is_empty() {
            r.why
        } else {
            busy_fields(r.app, ctx, st_env)
        };
        final_rows.push((r.id, best, why.is_empty(), why));
    }

    let name = format!(
        "idle resident apps wake up at most {} times in {} s of their own (main thread, X events not counted)",
        IDLE_LIMIT, IDLE_SECONDS
    );
    let mut bad = Vec::new();
    let mut rest_parts = Vec::new();
    let mut active = Vec::new();
    for (id, s, idle, why) in &final_rows {
        if s.input_seen.unwrap_or(0) > 0 {
            active.push(id.clone());
        }
        if *idle && s.judged && s.main > IDLE_LIMIT {
            let sub = if s.how.is_empty() {
                ", no X events to subtract".to_string()
            } else {
                format!(", minus {} {}", s.x, s.how)
            };
            bad.push(format!(
                "{}: {} of its own in {} s (raw {} on the main thread{}, all threads {})",
                id, s.main, IDLE_SECONDS, s.raw, sub, s.threads
            ));
        } else {
            let tag = if !*idle {
                format!(" (not idle: {})", why)
            } else if !s.judged {
                let reason = if let Some(n) = s.input_seen {
                    if n > 0 {
                        format!("not judged (user active): keyboard or mouse use in all {} windows tried; it reads X input on its main thread", n)
                    } else {
                        "not judged (user input could not be read): it reads X input on its main thread".to_string()
                    }
                } else {
                    format!(
                        "event-driven, not judged: {} window property changes in every window tried",
                        s.changes
                            .map(|c| c.to_string())
                            .unwrap_or_else(|| "unknown number of".into())
                    )
                };
                format!(" ({})", reason)
            } else {
                String::new()
            };
            rest_parts.push(format!("{} {} (raw {}){}", id, s.main, s.raw, tag));
        }
    }
    let rest = if rest_parts.is_empty() {
        "none".to_string()
    } else {
        rest_parts.join(", ")
    };
    let first_changes = final_rows
        .first()
        .and_then(|(_, s, _, _)| s.changes)
        .map(|c| c.to_string())
        .unwrap_or_else(|| "unknown".into());
    let known = format!(
        "known, the library fix is on its way; {}{}; window property changes meanwhile: {}; at or under the limit: {}",
        if !final_rows.is_empty() && quiet {
            "measured in a window without keyboard or mouse use".to_string()
        } else {
            format!(
                "the user was at the desk in all {} windows (smallest of {})",
                IDLE_TRIES, IDLE_TRIES
            )
        },
        if active.is_empty() {
            String::new()
        } else {
            format!("; not judged (user active): {}", active.join(", "))
        },
        first_changes,
        rest
    );
    let ok_text = if final_rows.is_empty() {
        "no resident app runs".to_string()
    } else {
        rest
    };
    (name, bad, ok_text, final_rows.is_empty(), known)
}

pub fn doctor_checks(ctx: &ShellContext, installed: bool) -> Vec<DoctorCheck> {
    let mut checks: Vec<DoctorCheck> = Vec::new();
    let add = |checks: &mut Vec<DoctorCheck>,
               name: &str,
               bad: Vec<String>,
               detail_ok: String,
               unknown: bool,
               known: String,
               note: String| {
        let found = bad.len();
        let has_known = !known.is_empty() && !bad.is_empty();
        checks.push(DoctorCheck {
            check: name.to_string(),
            ok: (bad.is_empty() || has_known) && !unknown,
            unknown,
            known: if has_known { known } else { String::new() },
            found,
            detail: if bad.is_empty() {
                detail_ok
            } else {
                bad.join("; ")
            },
            note: if note.is_empty() { None } else { Some(note) },
            skipped: None,
        });
    };
    let skip_dev = |checks: &mut Vec<DoctorCheck>, name: &str| -> bool {
        if !installed {
            return true;
        }
        checks.push(DoctorCheck {
            check: name.to_string(),
            ok: true,
            unknown: false,
            known: String::new(),
            found: 0,
            detail: "skipped: only for a development PC (--installed)".into(),
            note: None,
            skipped: Some(true),
        });
        false
    };

    let prof = startup_profile(ctx);
    let live_usb = is_live_usb();
    let dpkg = dpkg_packages();
    let active_apps: Vec<&AppSpec> = if installed {
        ctx.apps
            .iter()
            .filter(|a| app_installed(a, ctx, &dpkg))
            .collect()
    } else {
        ctx.apps.iter().collect()
    };
    let not_inst: Vec<&str> = if installed {
        ctx.apps
            .iter()
            .filter(|a| !app_installed(a, ctx, &dpkg))
            .map(|a| a.id.as_str())
            .collect()
    } else {
        Vec::new()
    };
    let opt_note = if not_inst.is_empty() {
        format!("not installed (optional): {}", not_inst.join(", "))
    } else {
        String::new()
    };
    let with_opt = |note: String| -> String {
        if !note.is_empty() && !opt_note.is_empty() {
            format!("{}; {}", note, opt_note)
        } else if !note.is_empty() {
            note
        } else {
            opt_note.clone()
        }
    };
    let profile_note = |found: &[String]| -> String {
        if let Some(p) = &prof {
            if !p.error.is_empty() {
                return format!(
                    "session profile {}: {}; today's rules apply",
                    p.title, p.error
                );
            }
        }
        if found.is_empty() {
            return String::new();
        }
        let prof_items: Vec<&str> = found
            .iter()
            .filter(|x| prof.is_some() && !x.ends_with("(live USB)") && !x.ends_with("(no paired phone)"))
            .map(String::as_str)
            .collect();
        let env_items: Vec<&str> = found
            .iter()
            .filter(|x| !prof_items.contains(&x.as_str()))
            .map(String::as_str)
            .collect();
        let mut notes = Vec::new();
        if !prof_items.is_empty() {
            notes.push(format!(
                "off by profile {}: {}",
                prof.as_ref().unwrap().title,
                prof_items.join(", ")
            ));
        }
        if !env_items.is_empty() {
            notes.push(format!("expected off: {}", env_items.join(", ")));
        }
        notes.join("; ")
    };

    // 1. Hotkeys: replay script (dev only) + live xfconf
    let rebound = rebound_keys(ctx);
    let mut rebound_seen = BTreeSet::new();
    let own_keys = |pairs: &[(String, String)],
                    where_s: &str,
                    skip: &BTreeSet<String>,
                    check_apps: &[&AppSpec],
                    rebound_seen: &mut BTreeSet<String>|
     -> Vec<String> {
        let found: HashMap<&str, &str> = pairs
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let mut bad = Vec::new();
        for a in check_apps {
            let lname = a.launcher.as_deref().unwrap_or(&a.id);
            let want = ctx.home.join(".local/bin").join(lname);
            let mut raw_wants = BTreeSet::new();
            raw_wants.insert(want.clone());
            if let Some(pk) = ctx.packaged_command(lname) {
                raw_wants.insert(pk);
            }
            if let Some(pkl) = ctx.packaged_launchers.get(lname) {
                if let Some(pk) = ctx.packaged_command(pkl) {
                    raw_wants.insert(pk);
                }
            }
            let mut wants = raw_wants.clone();
            for w in &raw_wants {
                if let Ok(r) = fs::canonicalize(w) {
                    wants.insert(r);
                }
            }
            for key in &a.hotkeys {
                if skip.contains(key) {
                    rebound_seen.insert(key.clone());
                    continue;
                }
                let Some(&cmd_str) = found.get(key.as_str()) else {
                    bad.push(format!("{} is not set {} (should start {})", key, where_s, a.id));
                    continue;
                };
                let mut cands = BTreeSet::new();
                if let Some(got) = starts_program(cmd_str, &ctx.home) {
                    let gp = PathBuf::from(&got);
                    cands.insert(gp.clone());
                    if gp.is_absolute() || got.contains('/') {
                        if let Ok(r) = fs::canonicalize(&gp) {
                            cands.insert(r);
                        }
                    } else {
                        for w in [ctx.packaged_command(&got), which_in_path(&got, None)]
                            .into_iter()
                            .flatten()
                        {
                            if let Ok(r) = fs::canonicalize(&w) {
                                cands.insert(r);
                            }
                            cands.insert(w);
                        }
                    }
                }
                if wants.is_disjoint(&cands) {
                    let shown = if !want.exists() {
                        ctx.packaged_command(lname).unwrap_or_else(|| want.clone())
                    } else {
                        want.clone()
                    };
                    bad.push(format!(
                        "{} starts {} {}, not {}",
                        key,
                        cmd_str,
                        where_s,
                        ctx.tilde(&shown)
                    ));
                }
            }
        }
        bad
    };

    let all_apps_refs: Vec<&AppSpec> = ctx.apps.iter().collect();
    if skip_dev(&mut checks, "hotkeys in apply-hotkeys.sh point at existing programs") {
        let script = ctx.root.join("xfce-move/bin/apply-hotkeys.sh");
        match fs::read_to_string(&script) {
            Ok(text) => {
                let mut pairs = Vec::new();
                if let Ok(rx) = Regex::with_flags(r#"^\s*cmd\s+"([^"]+)"\s+"((?:[^"\\]|\\.)*)""#, false, true) {
                    for line in text.lines() {
                        if rx.is_match(line) {
                            if let Some((k, c)) = parse_apply_hotkey_line(line) {
                                pairs.push((k, c));
                            }
                        }
                    }
                }
                let mut bad = Vec::new();
                for (k, cmd_s) in &pairs {
                    for (prog, ok) in programs_of(&cmd_s.replace("\\\"", "\""), &ctx.home) {
                        if !ok {
                            bad.push(format!("{} → {} missing", k, prog));
                        }
                    }
                }
                let empty_skip = BTreeSet::new();
                let mut dummy = BTreeSet::new();
                bad.extend(own_keys(&pairs, "in the script", &empty_skip, &all_apps_refs, &mut dummy));
                let n_own: usize = ctx.apps.iter().map(|a| a.hotkeys.len()).sum();
                add(
                    &mut checks,
                    "hotkeys in apply-hotkeys.sh point at existing programs",
                    bad,
                    format!("{} hotkeys, {} of them named in apps.toml", pairs.len(), n_own),
                    pairs.is_empty(),
                    String::new(),
                    String::new(),
                );
            }
            Err(e) => add(
                &mut checks,
                "hotkeys in apply-hotkeys.sh point at existing programs",
                Vec::new(),
                e.to_string(),
                true,
                String::new(),
                String::new(),
            ),
        }
    }

    // Live Xfce hotkeys
    let (rc_hk, out_hk) = live_shortcuts();
    let parse_xfconf_keys = |prefix: &str| -> Vec<(String, String)> {
        out_hk
            .lines()
            .filter(|l| l.starts_with(prefix))
            .filter_map(|l| {
                let mut sp = l.splitn(2, char::is_whitespace);
                let k = sp.next()?;
                let v = sp.next()?.trim_start();
                if k.ends_with("/override") || k.ends_with("/startup-notify") {
                    return None;
                }
                let key = k.rsplit('/').next()?.to_string();
                Some((key, v.to_string()))
            })
            .collect()
    };
    let custom_override = out_hk.lines().any(|l| {
        let parts: Vec<&str> = l.split_whitespace().collect();
        parts.len() == 2 && parts[0] == "/commands/custom/override" && parts[1] == "true"
    });
    let custom_live = parse_xfconf_keys("/commands/custom/");
    let default_live = parse_xfconf_keys("/commands/default/");
    let live_hk: Vec<(String, String)> = if custom_override || (!custom_live.is_empty() && default_live.is_empty()) {
        custom_live
    } else if !custom_live.is_empty() {
        let mut merged: BTreeMap<String, String> = default_live.into_iter().collect();
        for (k, v) in custom_live {
            merged.insert(k, v);
        }
        merged.into_iter().collect()
    } else {
        default_live
    };
    let mut bad_hk = Vec::new();
    for (k, cmd_s) in &live_hk {
        for (prog, ok) in programs_of(cmd_s, &ctx.home) {
            if !ok {
                bad_hk.push(format!("{} → {} missing", k, prog));
            }
        }
    }
    if !live_hk.is_empty() {
        bad_hk.extend(own_keys(
            &live_hk,
            "in the live settings",
            &rebound,
            &active_apps,
            &mut rebound_seen,
        ));
    }
    let n_own_act: usize = active_apps.iter().map(|a| a.hotkeys.len()).sum();
    let rb_suffix = if rebound_seen.is_empty() {
        String::new()
    } else {
        format!(
            "; rebound by the user (Key Binder): {}",
            rebound_seen.into_iter().collect::<Vec<_>>().join(", ")
        )
    };
    add(
        &mut checks,
        "live Xfce hotkeys point at existing programs",
        bad_hk,
        format!("{} hotkeys, {} of them named in apps.toml{}", live_hk.len(), n_own_act, rb_suffix),
        rc_hk != Some(0) || live_hk.is_empty(),
        String::new(),
        String::new(),
    );

    // 2. default apps (mimeapps.list)
    let user_mime = ctx.home.join(".config/mimeapps.list");
    let sys_mime = env::var_os("NFUA_SHELL_SYSTEM_MIMEAPPS")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/usr/share/applications/nfua-mimeapps.list"));
    let mime_file = if user_mime.is_file() || !installed || !sys_mime.is_file() {
        user_mime
    } else {
        sys_mime
    };
    match fs::read_to_string(&mime_file) {
        Ok(text) => {
            let mut section = String::new();
            let mut defaults: Vec<(String, String)> = Vec::new();
            for line in text.lines() {
                let l = line.trim();
                if l.starts_with('[') {
                    section = l.to_string();
                } else if section == "[Default Applications]" {
                    if let Some((mime, names)) = l.split_once('=') {
                        for n in names.split(';').filter(|s| !s.is_empty()) {
                            defaults.push((mime.to_string(), n.to_string()));
                        }
                    }
                }
            }
            let unique_names: BTreeSet<&str> = defaults.iter().map(|(_, n)| n.as_str()).collect();
            let mut bad = Vec::new();
            for name in &unique_names {
                let n_types = defaults.iter().filter(|(_, n)| n.as_str() == *name).count();
                let Some(file) = desktop_file(name, &ctx.home) else {
                    bad.push(format!("{} ({} types): no such launcher", name, n_types));
                    continue;
                };
                let cmd = desktop_exec(&file);
                let miss: Vec<String> = cmd
                    .as_deref()
                    .map(|c| {
                        programs_of(c, &ctx.home)
                            .into_iter()
                            .filter(|(_, ok)| !ok)
                            .map(|(p, _)| p)
                            .collect()
                    })
                    .unwrap_or_default();
                if cmd.is_none() || !miss.is_empty() {
                    bad.push(format!(
                        "{}: program {} missing",
                        name,
                        if miss.is_empty() {
                            "(no Exec line)".to_string()
                        } else {
                            miss.join(", ")
                        }
                    ));
                }
            }
            add(
                &mut checks,
                "default apps (mimeapps.list) point at existing launchers",
                bad,
                format!("{} types, {} launchers", defaults.len(), unique_names.len()),
                defaults.is_empty(),
                String::new(),
                String::new(),
            );
        }
        Err(e) => add(
            &mut checks,
            "default apps (mimeapps.list) point at existing launchers",
            Vec::new(),
            e.to_string(),
            true,
            String::new(),
            String::new(),
        ),
    }

    // 3. Autoruns Tuner catalog
    {
        let startup_dir = ctx.resolve_path("nfua-startup");
        let catalog_py = startup_dir.join("catalog.py");
        if !catalog_py.is_file() {
            add(
                &mut checks,
                "every resident app is in the Autoruns Tuner catalog",
                Vec::new(),
                "Pure-Rust mode (no legacy catalog.py)".into(),
                false,
                String::new(),
                String::new(),
            );
        } else {
            let probe = "import json, os, sys; sys.path.insert(0, sys.argv[1]); import catalog; print(json.dumps({'n': len(catalog.ITEMS), 'files': [os.path.basename(i.get('file','')) for i in catalog.ITEMS], 'units': [i.get('unit','') for i in catalog.ITEMS]}))";
            let (rc, out, err) = run_cmd(
                &[
                    "/usr/bin/python3".into(),
                    "-c".into(),
                    probe.into(),
                    startup_dir.to_string_lossy().into_owned(),
                ],
                10.0,
                None,
                None,
            );
            if rc == Some(0) {
                if let Some(d) = read_json(&out) {
                    let n = d.get("n").and_then(JsonValue::as_u64).unwrap_or(0);
                    let files: BTreeSet<String> = d
                        .get("files")
                        .and_then(JsonValue::as_array)
                        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                        .unwrap_or_default();
                    let units_set: BTreeSet<String> = d
                        .get("units")
                        .and_then(JsonValue::as_array)
                        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                        .unwrap_or_default();
                    let mut bad = Vec::new();
                    for a in &active_apps {
                        if a.kind != "resident" {
                            continue;
                        }
                        for fname in &a.autostart {
                            if !catalog_has(fname, &files, ctx) {
                                bad.push(format!("{}: {} not in the catalog", a.id, fname));
                            }
                        }
                        if let Some(u) = &a.unit {
                            if !units_set.contains(u) {
                                bad.push(format!("{}: unit {} not in the catalog", a.id, u));
                            }
                        }
                    }
                    add(
                        &mut checks,
                        "every resident app is in the Autoruns Tuner catalog",
                        bad,
                        format!("{} catalog entries", n),
                        false,
                        String::new(),
                        String::new(),
                    );
                } else {
                    add(
                        &mut checks,
                        "every resident app is in the Autoruns Tuner catalog",
                        Vec::new(),
                        "cannot read catalog.py: invalid JSON".into(),
                        true,
                        String::new(),
                        String::new(),
                    );
                }
            } else {
                add(
                    &mut checks,
                    "every resident app is in the Autoruns Tuner catalog",
                    Vec::new(),
                    format!("cannot read catalog.py: {}", err.trim()),
                    true,
                    String::new(),
                    String::new(),
                );
            }
        }
    }

    // 4. login start files and launchers
    {
        let mut bad = Vec::new();
        let mut offp = Vec::new();
        for a in &active_apps {
            if a.kind == "off" {
                if !a.path.is_dir() && !(installed && a.kind == "data" && app_in_dpkg(a, &dpkg)) {
                    bad.push(format!("{}: folder {} missing", a.id, a.path.display()));
                }
                continue;
            }
            for n in &a.autostart {
                let st = ctx.autostart_state(n);
                if st != "on" && off_by_profile(a, prof.as_ref(), Some(n), None) {
                    offp.push(format!("{} ({})", a.id, n));
                    continue;
                }
                if st != "on" {
                    bad.push(format!("{}: autostart {} is {}", a.id, n, st));
                    continue;
                }
                let af = ctx.autostart_file(n).unwrap_or_else(|| ctx.autostart_dir.join(n));
                let cmd = desktop_exec(&af).unwrap_or_default();
                for (p, ok) in programs_of(&cmd, &ctx.home) {
                    if !ok {
                        bad.push(format!("{}: {} starts missing {}", a.id, n, p));
                    }
                }
            }
            if let Some(l) = &a.launcher {
                if ctx.launcher_path(l).is_none() {
                    let sys_s = ctx
                        .system_bin
                        .iter()
                        .map(|d| d.join(l).to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join(" / ");
                    bad.push(format!(
                        "{}: ~/.local/bin/{} missing or a dead link (no packaged {} either)",
                        a.id, l, sys_s
                    ));
                }
            }
            if !a.path.is_dir()
                && !(installed
                    && ((a.kind == "data" && app_in_dpkg(a, &dpkg))
                        || a.launcher.as_deref().is_some_and(|l| ctx.launcher_path(l).is_some())))
            {
                bad.push(format!("{}: folder {} missing", a.id, a.path.display()));
            }
        }
        add(
            &mut checks,
            "login start files and launchers of every app exist",
            bad,
            format!("{} apps", active_apps.len()),
            false,
            String::new(),
            with_opt(profile_note(&offp)),
        );
    }

    // 4b. N-03 packaged hotkeys check (dev only)
    if skip_dev(&mut checks, PACKAGED_HOTKEYS_CHECK) {
        let (bad, detail) = packaged_hotkeys_check(ctx);
        add(
            &mut checks,
            PACKAGED_HOTKEYS_CHECK,
            bad,
            detail,
            false,
            String::new(),
            String::new(),
        );
    }

    // 5. resident apps running + agree with own status
    let table = scan();
    let real = real_displays(ctx);
    let st_env = status_env(ctx, &real);
    let (th_apps, th_shell) = shell_theme(ctx);
    {
        let res_apps: Vec<&AppSpec> = active_apps
            .iter()
            .copied()
            .filter(|a| a.kind == "resident" || a.kind == "theme")
            .collect();
        let rows: Vec<_> = res_apps
            .iter()
            .map(|a| {
                app_status(
                    a,
                    &table,
                    ctx,
                    &real,
                    &st_env,
                    &dpkg,
                    (th_apps.as_str(), th_shell.as_str()),
                    installed,
                )
            })
            .collect();
        let mut bad = Vec::new();
        let mut offp = Vec::new();
        for (a, r) in res_apps.iter().zip(rows.iter()) {
            let no_paired = r.id == "phonelink"
                && r.state == "stopped"
                && r.own_status_data
                    .as_ref()
                    .and_then(|d| d.get("devices"))
                    .and_then(JsonValue::as_array)
                    .map(|arr| arr.is_empty())
                    .unwrap_or(false);
            if r.state == "stopped" && off_by_profile(a, prof.as_ref(), None, Some("main")) {
                offp.push(r.id.clone());
            } else if live_usb && r.id == "lockscreen" && r.state == "stopped" {
                offp.push("lockscreen (live USB)".into());
            } else if no_paired {
                offp.push("phonelink (no paired phone)".into());
            } else if r.state != "running" && r.state != "selected" {
                let extra = if r.state == "unknown" {
                    format!(" ({})", r.own_status_detail)
                } else {
                    String::new()
                };
                bad.push(format!("{}: {}{}", r.id, r.state, extra));
            }
            let mut kept_parts = Vec::new();
            for m in &r.missing_parts {
                if off_by_profile(a, prof.as_ref(), None, Some(m)) {
                    offp.push(format!("{} {}", r.id, m));
                } else {
                    kept_parts.push(m.clone());
                }
            }
            if !kept_parts.is_empty() {
                bad.push(format!("{}: part not running: {}", r.id, kept_parts.join(", ")));
            }
        }
        add(
            &mut checks,
            "every resident app is running",
            bad,
            format!("{} apps", rows.len()),
            false,
            String::new(),
            with_opt(profile_note(&offp)),
        );
    }

    // 5a. single polkit agent
    {
        let (bad, detail) = polkit_agents_check(&table, &active_apps, ctx, &real);
        add(
            &mut checks,
            POLKIT_AGENTS_CHECK,
            bad,
            detail,
            false,
            String::new(),
            String::new(),
        );
    }

    // 5a'. running residents carry no agent-session variables
    {
        let (bad, n_proc) = resident_env_leaks(&active_apps, &table, ctx, &real);
        add(
            &mut checks,
            "running residents carry no agent-session variables",
            bad,
            format!("{} processes clean", n_proc),
            false,
            String::new(),
            String::new(),
        );
    }

    // 5b. every status command answers valid JSON in under 1 s + 5c dark/light theme follow
    {
        let mut bad = Vec::new();
        let mut n = 0usize;
        let mut silent_theme = Vec::new();
        let mut not_following = Vec::new();
        for &a in &active_apps {
            if a.status.is_none() || a.status_kind == "exit" {
                continue;
            }
            n += 1;
            let mut t = OwnTiming::default();
            own_status(a, ctx, &st_env, installed, Some(&mut t));
            let limit = a.status_limit.unwrap_or(STATUS_LIMIT);
            match t.exit {
                None => bad.push(format!("{}: status command did not finish", a.id)),
                Some(exit_code) if !t.valid_json => bad.push(format!(
                    "{}: answer is not valid JSON (exit code {})",
                    a.id, exit_code
                )),
                Some(_) if t.seconds >= limit => bad.push(format!(
                    "{}: took {:.2} s (limit {} s)",
                    a.id, t.seconds, limit
                )),
                Some(_) => {}
            }
            match theme_of(t.data.as_ref(), (th_apps.as_str(), th_shell.as_str())) {
                None => silent_theme.push(a.id.clone()),
                Some(th) if th.follows == Some(false) => {
                    not_following.push(format!("{}: {}", a.id, th.text));
                }
                _ => {}
            }
        }
        let none_apps: Vec<&str> = active_apps
            .iter()
            .filter(|a| a.status.is_none() && a.id != "shell")
            .map(|a| a.id.as_str())
            .collect();
        let detail_ok = if none_apps.is_empty() {
            format!("{} apps", n)
        } else {
            format!("{} apps; no status command: {}", n, none_apps.join(", "))
        };
        add(
            &mut checks,
            &format!("every app's status command answers valid JSON in under {} s", STATUS_LIMIT),
            bad,
            detail_ok,
            false,
            String::new(),
            String::new(),
        );

        let mut th_found = not_following;
        if !silent_theme.is_empty() {
            th_found.push(format!("no theme fields: {}", silent_theme.join(", ")));
        }
        add(
            &mut checks,
            &format!(
                "apps follow the shell-wide dark/light file (apps {}, shell {})",
                th_apps, th_shell
            ),
            th_found,
            "every app with a status command follows".into(),
            false,
            "being rolled out app by app (notes/theme-mode.md)".into(),
            String::new(),
        );
    }

    // 6. no failed user units
    {
        let (rc, out, _) = run_cmd(
            &[
                "systemctl".into(),
                "--user".into(),
                "list-units".into(),
                "--state=failed".into(),
                "--no-legend".into(),
                "--plain".into(),
            ],
            10.0,
            None,
            None,
        );
        let bad: Vec<String> = out
            .lines()
            .filter_map(|l| l.split_whitespace().next().map(String::from))
            .collect();
        add(
            &mut checks,
            "no failed user units",
            bad,
            "none failed".into(),
            rc != Some(0),
            String::new(),
            String::new(),
        );
    }

    // 6c. today's test coredumps
    {
        let start = midnight_today_epoch();
        let dumps = crate::test_runner::coredumps(start, None);
        let bad: Vec<String> = dumps
            .into_iter()
            .filter(|d| !crate::test_runner::is_deliberate_crash(&d.cmdline))
            .filter(|d| {
                !crate::test_runner::crash_project(ctx, &d.cwd).is_empty()
                    || d.cmdline.contains("/tests/")
                    || d.cmdline.starts_with("python3 tests/")
                    || d.cmdline.starts_with("python3 -u tests/")
            })
            .map(|d| {
                let proj = crate::test_runner::crash_project(ctx, &d.cwd);
                format!(
                    "{}: {}",
                    if proj.is_empty() { "?" } else { &proj },
                    crate::test_runner::crash_text(&d)
                )
            })
            .collect();
        add(
            &mut checks,
            "no test process crashed today (core dumps; deliberate test crashes left out)",
            bad,
            "none today".into(),
            false,
            String::new(),
            String::new(),
        );
    }

    // 6d. no test X server on :1-:99
    {
        let low: Vec<String> = user_x_servers()
            .into_iter()
            .filter(|x| {
                x.display >= 1
                    && x.display <= 99
                    && !ctx.keep_displays.contains(&format!(":{}", x.display))
            })
            .map(|x| {
                format!(
                    "{} pid {} on :{} ({})",
                    x.name,
                    x.pid,
                    x.display,
                    x.argv.chars().take(70).collect::<String>()
                )
            })
            .collect();
        add(
            &mut checks,
            "no test X server (Xvfb / Xephyr / Xorg of this user) on displays :1-:99 (LightDM needs them)",
            low,
            "none (test screens use :100 and up)".into(),
            false,
            String::new(),
            String::new(),
        );
    }

    // 1b. Settings' keyboard-shortcut overlay
    {
        let (bad, detail) = hotkeys_overlay_check(ctx);
        add(
            &mut checks,
            "Settings' keyboard-shortcut overlay is live and its programs exist",
            bad,
            detail,
            false,
            String::new(),
            String::new(),
        );
    }

    // 1b'. library layout (report only)
    let layout = {
        let (detail, note, lay) = library_layout_check(ctx);
        add(
            &mut checks,
            LAYOUT_CHECK,
            Vec::new(),
            detail,
            false,
            String::new(),
            note,
        );
        lay
    };

    // 1c. root-owned helper copies
    {
        let (bad, detail) = helper_copies_check(ctx, &layout);
        add(
            &mut checks,
            "root-owned helper copies match their source (install.py --status)",
            bad,
            detail,
            false,
            String::new(),
            String::new(),
        );
    }

    // 1c''. ELF age check (dev only)
    if skip_dev(&mut checks, ELF_AGE_CHECK) {
        let (bad, detail) = elf_age_check(ctx);
        add(
            &mut checks,
            ELF_AGE_CHECK,
            bad,
            detail,
            false,
            String::new(),
            String::new(),
        );
    }

    // 1c'. root LICENSE check (dev only)
    if skip_dev(&mut checks, LICENCE_CHECK) {
        let (bad, detail, known, note) = licence_files_check(ctx);
        add(&mut checks, LICENCE_CHECK, bad, detail, false, known, note);
    }

    // 1d. sysprop-signin checks
    for (name, bad, ok_text, known) in sysprop_signin_checks(ctx) {
        add(&mut checks, &name, bad, ok_text, false, known, String::new());
    }

    // 6e. root calls of tests this boot (sudo journal)
    {
        let harness = crate::test_runner::test_harness(ctx);
        if !harness.is_empty() {
            checks.push(DoctorCheck {
                check: "no test ran a root command beyond the test allow-list this boot (sudo journal)".into(),
                ok: true,
                unknown: false,
                known: String::new(),
                found: 0,
                detail: format!("skipped: {}", harness),
                note: None,
                skipped: Some(true),
            });
        } else {
            let (found, known, counts) = root_calls_of_tests(ctx);
            let known_msg = if !known.is_empty() && found.is_empty() {
                format!(
                    "{} known incident(s), each checked (KNOWN_ROOT_INCIDENTS)",
                    known.len()
                )
            } else {
                String::new()
            };
            let mut all_hits = found;
            all_hits.extend(known);
            add(
                &mut checks,
                "no test ran a root command beyond the test allow-list this boot (sudo journal)",
                all_hits,
                "none".into(),
                false,
                known_msg,
                String::new(),
            );
            let cnt_list: Vec<String> = counts
                .into_iter()
                .map(|((p, k), n)| format!("{}: {} x{}", p, k, n))
                .collect();
            add(
                &mut checks,
                "allow-listed root calls of tests this boot, per project (information: a profile doing more shows here)",
                cnt_list,
                "none".into(),
                false,
                "information, not an error".into(),
                String::new(),
            );
        }
    }

    // 11b. summary count helper without status (dev only)
    if skip_dev(&mut checks, COUNT_STATUS_CHECK) {
        let calls = summary_count_without_status(ctx);
        let bad: Vec<String> = calls
            .into_iter()
            .map(|(proj, v)| {
                let shown: Vec<&str> = v.iter().take(4).map(String::as_str).collect();
                let more = if v.len() > 4 {
                    format!(" … {} more", v.len() - 4)
                } else {
                    String::new()
                };
                format!("{}: {} call(s): {}{}", proj, v.len(), shown.join(", "), more)
            })
            .collect();
        add(
            &mut checks,
            COUNT_STATUS_CHECK,
            bad,
            "every call passes the status".into(),
            false,
            "information: adopted as each suite is updated".into(),
            String::new(),
        );
    }

    // 1e. filedialog checks
    for (name, bad, ok_text, known) in filedialog_checks(ctx) {
        add(&mut checks, &name, bad, ok_text, false, known, String::new());
    }

    // 6b. leftovers of tests
    {
        if crate::test_runner::test_running(ctx) {
            add(
                &mut checks,
                "no leftovers of tests (orphaned ssh-agent, Xvfb, test dbus-daemon / xfconfd older than 30 min)",
                Vec::new(),
                "not judged: a `nfua-shell --test` is running".into(),
                false,
                String::new(),
                String::new(),
            );
        } else {
            let left = test_leftovers(ctx, &real);
            add(
                &mut checks,
                "no leftovers of tests (orphaned ssh-agent, Xvfb, test dbus-daemon / xfconfd older than 30 min)",
                left,
                "none".into(),
                false,
                String::new(),
                String::new(),
            );
        }
    }

    // 7. check-patches clean (dev only)
    if skip_dev(&mut checks, "check-patches clean") {
        let cp = ctx.home.join(".local/bin/check-patches");
        let clean = ctx.clean_env(&[]);
        let (rc, out, _) = run_cmd(
            &[cp.to_string_lossy().into_owned()],
            120.0,
            Some(&clean),
            None,
        );
        let lines: Vec<&str> = out.lines().filter(|l| !l.trim().is_empty()).collect();
        let badp: Vec<String> = lines
            .iter()
            .filter(|l| {
                let first = l.split_whitespace().next().unwrap_or("");
                first != "OK" && first != "NOT" && !l.starts_with("Run ")
            })
            .map(|l| l.split_whitespace().take(2).collect::<Vec<_>>().join(" "))
            .collect();
        let unknown = !matches!(rc, Some(0) | Some(1)) || (rc == Some(1) && badp.is_empty());
        add(
            &mut checks,
            "check-patches clean",
            if rc == Some(1) { badp } else { Vec::new() },
            format!("{} patches", lines.len()),
            unknown,
            String::new(),
            String::new(),
        );
    }

    // 8. every project repo is clean (dev only)
    if skip_dev(&mut checks, "every project repo is clean") {
        let mut bad = Vec::new();
        let mut n = 0usize;
        if let Ok(rd) = fs::read_dir(&ctx.root) {
            let mut dirs: Vec<_> = rd.flatten().collect();
            dirs.sort_by_key(|e| e.file_name());
            for e in dirs {
                let p = e.path();
                if p.join(".git").is_dir() {
                    n += 1;
                    let (_, _, dirty) = git_info(&p);
                    let dname = e.file_name().to_string_lossy().into_owned();
                    match dirty {
                        None => bad.push(format!("{}: git status failed", dname)),
                        Some(c) if c > 0 => bad.push(format!("{}: {} uncommitted", dname, c)),
                        _ => {}
                    }
                }
            }
        }
        add(
            &mut checks,
            "every project repo is clean",
            bad,
            format!("{} repos", n),
            n == 0,
            String::new(),
            String::new(),
        );
    }

    // 9. every script under tests/ is run or used (dev only)
    if skip_dev(
        &mut checks,
        "every script under tests/ is run or used by a suite in apps.toml, or listed as not run",
    ) {
        let mut by_dir: BTreeMap<String, Vec<&AppSpec>> = BTreeMap::new();
        for a in &ctx.apps {
            by_dir.entry(a.dir.clone()).or_default().push(a);
        }
        let mut bad = Vec::new();
        let mut total = 0usize;
        for (d, entries) in by_dir {
            let (cnt, missing) = unlisted_tests(&entries);
            total += cnt;
            for f in missing {
                bad.push(format!("{}/tests/{}", d, f));
            }
        }
        add(
            &mut checks,
            "every script under tests/ is run or used by a suite in apps.toml, or listed as not run",
            bad,
            format!("{} scripts", total),
            false,
            String::new(),
            String::new(),
        );
    }

    // 10. no test or tool calls xdotool key/type (dev only)
    if skip_dev(&mut checks, "no test or tool file calls `xdotool key` / `xdotool type`") {
        let (bad, known, n) = xdotool_check(ctx);
        add(
            &mut checks,
            "no test or tool file calls `xdotool key` / `xdotool type`",
            bad,
            format!("{} code files", n),
            false,
            known,
            String::new(),
        );
    }

    // 10b. no test or tool kills by name (dev only)
    if skip_dev(
        &mut checks,
        "no test or tool file kills by name with pkill or killall (by pid only)",
    ) {
        let (bad, ok_text) = kill_by_name_check(ctx);
        add(
            &mut checks,
            "no test or tool file kills by name with pkill or killall (by pid only)",
            bad,
            ok_text,
            false,
            String::new(),
            String::new(),
        );
    }

    // 10c. kill-by-name guard (dev only)
    if skip_dev(
        &mut checks,
        "the kill-by-name guard is first in PATH and refuses session-critical names",
    ) {
        let bad = kill_guard_check(ctx);
        add(
            &mut checks,
            "the kill-by-name guard is first in PATH and refuses session-critical names",
            bad,
            "both commands in ~/.local/bin are the guard, it refused `^xfce4-session` with exit 3".into(),
            false,
            String::new(),
            String::new(),
        );
    }

    // 10d. qfiledialog-direct (dev only)
    if skip_dev(
        &mut checks,
        "qfiledialog-direct: no shell app opens QFileDialog itself (use nfua_common.qt.filedialog.open / save / folder)",
    ) {
        let (bad, n) = qfiledialog_findings(ctx);
        let known = if !bad.is_empty() {
            "warning only: the apps switch to nfua_common.qt.filedialog one by one".to_string()
        } else {
            String::new()
        };
        add(
            &mut checks,
            "qfiledialog-direct: no shell app opens QFileDialog itself (use nfua_common.qt.filedialog.open / save / folder)",
            bad,
            format!("{} Python files outside tests/", n),
            false,
            known,
            String::new(),
        );
    }

    // 10e. Qt test exit check (dev only)
    if skip_dev(&mut checks, QT_EXIT_CHECK) {
        let (bad, detail, known) = qt_exit_check(ctx);
        add(&mut checks, QT_EXIT_CHECK, bad, detail, false, known, String::new());
    }

    // 10f. GUI sudo -n ban (dev only)
    if skip_dev(&mut checks, SUDO_CHECK) {
        let (bad, listed, probes, n) = sudo_change_findings(ctx, &all_apps_refs, None);
        let mut all_bad = bad;
        if !all_bad.is_empty() && !listed.is_empty() {
            all_bad.push(format!("listed exceptions, not counted: {}", listed.join(", ")));
        }
        let exc = format!(
            "{} listed exception{}{}",
            listed.len(),
            if listed.len() == 1 { "" } else { "s" },
            if listed.is_empty() {
                String::new()
            } else {
                format!(": {}", listed.join(", "))
            }
        );
        add(
            &mut checks,
            SUDO_CHECK,
            all_bad,
            format!(
                "{} code files, {} read-only probe{} kept, {}",
                n,
                probes,
                if probes == 1 { "" } else { "s" },
                exc
            ),
            false,
            String::new(),
            String::new(),
        );
    }

    // Fixed units check
    {
        let units = load_units(ctx, None).unwrap_or_default();
        let utbl = list_units(None);
        let rows: Vec<_> = units.iter().map(|u| unit_state(u, &utbl)).collect();
        let bad: Vec<String> = rows
            .iter()
            .filter(|r| !r.old.is_empty())
            .map(|r| {
                let olds: Vec<String> = r
                    .old
                    .iter()
                    .map(|(n, s)| format!("{} ({})", n, s))
                    .collect();
                format!("{} still runs as {}", r.name, olds.join(", "))
            })
            .collect();
        let active = rows.iter().filter(|r| r.state == "active").count();
        let known = if !bad.is_empty() {
            "residents move one by one (`nfua-shell --restart APP`)".to_string()
        } else {
            String::new()
        };
        add(
            &mut checks,
            "every resident user unit has its one fixed name (units.toml), no old or numbered names",
            bad,
            format!("{} units, {} active under the fixed name", rows.len(), active),
            false,
            known,
            String::new(),
        );
    }

    // Shared library import check
    {
        let lib_chk = library_state_check(ctx, installed);
        checks.push(lib_chk);
    }

    // 11. Idle wake-up cost
    {
        let (name, bad, rest, unknown, known) =
            idle_check_run(ctx, &all_apps_refs, &table, &real, &st_env);
        add(&mut checks, &name, bad, rest, unknown, known, String::new());
    }

    checks
}

pub fn cmd_doctor(ctx: &ShellContext, as_json: bool, force_installed: bool) -> Result<i32, String> {
    let installed = force_installed || ctx.installed_system();
    let checks = doctor_checks(ctx, installed);
    if as_json {
        println!("{}", pretty_json_1(&checks));
    } else {
        let skipped = checks.iter().filter(|c| c.skipped == Some(true)).count();
        if installed {
            println!(
                "installed system: {} checks for a development PC are skipped (repos, tests/, code checks)",
                skipped
            );
        }
        for c in &checks {
            if c.skipped == Some(true) {
                println!("{:<8} {}", "SKIPPED", c.check);
                continue;
            }
            let word = if c.unknown {
                "UNKNOWN"
            } else if !c.known.is_empty() {
                "KNOWN"
            } else if c.ok {
                "OK"
            } else {
                "PROBLEM"
            };
            println!("{:<8} {}", word, c.check);
            if !c.known.is_empty() {
                println!("         ({}; listed, not counted as a problem)", c.known);
            }
            if let Some(note) = &c.note {
                println!("         ({})", note);
            }
            if c.ok && c.known.is_empty() {
                println!("         {}", c.detail);
            } else {
                for part in c.detail.split("; ") {
                    println!("         - {}", part);
                }
            }
        }
        let bad: Vec<&DoctorCheck> = checks.iter().filter(|c| !c.ok).collect();
        let known: Vec<&DoctorCheck> = checks.iter().filter(|c| !c.known.is_empty()).collect();
        if !known.is_empty() {
            let total_known: usize = known.iter().map(|c| c.found).sum();
            print!(
                "\n{} known finding{} in {} check{} (not counted)",
                total_known,
                if total_known == 1 { "" } else { "s" },
                known.len(),
                if known.len() == 1 { "" } else { "s" }
            );
        }
        let n_prob = bad.iter().filter(|c| !c.unknown).count();
        let n_unk = bad.iter().filter(|c| c.unknown).count();
        println!(
            "\n{} checks, {} with problems{}{}",
            checks.len() - skipped,
            n_prob,
            if n_unk > 0 {
                format!(", {} could not be checked", n_unk)
            } else {
                String::new()
            },
            if skipped > 0 {
                format!(", {} skipped (development PC only)", skipped)
            } else {
                String::new()
            }
        );
    }
    let any_bad = checks.iter().any(|c| !c.ok);
    Ok(if any_bad { 1 } else { 0 })
}

// --------------------------------------------------------------------------- helpers for doctor

fn parse_apply_hotkey_line(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim_start();
    let rest = trimmed.strip_prefix("cmd")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = rest.trim_start();
    let q1 = rest.strip_prefix('"')?;
    let end1 = q1.find('"')?;
    let key = q1[..end1].to_string();
    let after1 = q1[end1 + 1..].trim_start();
    let q2 = after1.strip_prefix('"')?;
    let mut cmd = String::new();
    let mut chars = q2.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(nx) = chars.next() {
                cmd.push('\\');
                cmd.push(nx);
            }
        } else if c == '"' {
            return Some((key, cmd));
        } else {
            cmd.push(c);
        }
    }
    None
}

fn packaged_hotkeys_check(ctx: &ShellContext) -> (Vec<String>, String) {
    let session_py = ctx
        .root
        .join(ctx.folder_name("nfua-session", None))
        .join("install.py");
    let mut xfwm4_keys: Vec<(String, String)> = Vec::new();
    let mut ignored_norm: BTreeSet<String> = BTreeSet::new();
    if session_py.is_file() {
        let probe = "import ast, json, sys; t=ast.parse(open(sys.argv[1]).read()); out={'x':[],'i':[]}\nfor n in t.body:\n if isinstance(n, ast.Assign) and len(n.targets)==1 and isinstance(n.targets[0], ast.Name):\n  if n.targets[0].id=='NFUA_XFWM4_KEYS': out['x']=list(ast.literal_eval(n.value))\n  elif n.targets[0].id=='IGNORED_HOTKEY_NAMES': out['i']=list(ast.literal_eval(n.value))\nprint(json.dumps(out))";
        let (rc, out, _) = run_cmd(
            &[
                "/usr/bin/python3".into(),
                "-c".into(),
                probe.into(),
                session_py.to_string_lossy().into_owned(),
            ],
            10.0,
            None,
            None,
        );
        if rc == Some(0) {
            if let Some(d) = read_json(&out) {
                if let Some(arr) = d.get("x").and_then(JsonValue::as_array) {
                    for pair in arr {
                        if let Some(pa) = pair.as_array() {
                            if pa.len() >= 2 {
                                if let (Some(k), Some(v)) = (pa[0].as_str(), pa[1].as_str()) {
                                    xfwm4_keys.push((k.into(), v.into()));
                                }
                            }
                        }
                    }
                }
                if let Some(arr) = d.get("i").and_then(JsonValue::as_array) {
                    for v in arr {
                        if let Some(k) = v.as_str() {
                            ignored_norm.insert(canon_hotkey(k));
                        }
                    }
                }
            }
        }
    }

    let mut seen: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    let mut seen_dirs = BTreeSet::new();
    for a in &ctx.apps {
        if !seen_dirs.insert(a.dir.clone()) {
            continue;
        }
        let pt = ctx.root.join(&a.dir).join("packaging/package.toml");
        let Ok(text) = fs::read_to_string(&pt) else {
            continue;
        };
        let Ok(tbl) = toml_lite::parse(&text) else {
            continue;
        };
        if let Some(arr) = tbl.get("hotkey").and_then(Value::as_array) {
            for h in arr {
                let Some(ht) = h.as_table() else { continue };
                let raw = ht.get("key").and_then(Value::as_str).unwrap_or("");
                let ck = canon_hotkey(raw);
                if ck.is_empty() || ignored_norm.contains(&ck) {
                    continue;
                }
                let cmd = ht
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or(raw)
                    .to_string();
                seen.entry(ck).or_default().push((a.id.clone(), cmd));
            }
        }
    }
    for (raw, act) in &xfwm4_keys {
        let ck = canon_hotkey(raw);
        if !ck.is_empty() && !ignored_norm.contains(&ck) {
            seen.entry(ck)
                .or_default()
                .push(("session-xfwm4".into(), act.clone()));
        }
    }
    let mut bad = Vec::new();
    for (ck, owners) in &seen {
        if owners.len() > 1 {
            let desc: Vec<String> = owners.iter().map(|(o, c)| format!("{} ({})", o, c)).collect();
            bad.push(format!("conflict on {}: {}", ck, desc.join(", ")));
        }
    }
    let mut req: BTreeSet<String> = BTreeSet::new();
    for a in &ctx.apps {
        for k in &a.hotkeys {
            let ck = canon_hotkey(k);
            if !ignored_norm.contains(&ck) {
                req.insert(ck);
            }
        }
    }
    if session_py.is_file() {
        for k in CORE_PACKAGED_HOTKEYS {
            let ck = canon_hotkey(k);
            if !ignored_norm.contains(&ck) {
                req.insert(ck);
            }
        }
    }
    let missing: Vec<String> = req.into_iter().filter(|k| !seen.contains_key(k)).collect();
    if !missing.is_empty() {
        bad.push(format!("missing from packaged hotkeys: {}", missing.join(", ")));
    }
    (
        bad,
        format!("{} packaged hotkeys ({} WM keys)", seen.len(), xfwm4_keys.len()),
    )
}

fn polkit_agents_check(
    table: &[ProcEntry],
    apps: &[&AppSpec],
    ctx: &ShellContext,
    real: &[String],
) -> (Vec<String>, String) {
    let polkit_app = apps.iter().copied().find(|a| a.id == "polkit-agent");
    let mut agents: Vec<(i32, String)> = Vec::new();
    let mut matched = BTreeSet::new();
    if let Some(pa) = polkit_app {
        let (live, _) = find_procs(pa, table, ctx, real);
        for p in live {
            matched.insert(p.pid);
            agents.push((p.pid, "nfua-polkit-agent".into()));
        }
    }
    for p in table {
        if matched.contains(&p.pid) || p.argv.is_empty() {
            continue;
        }
        let mut exe_base = Path::new(&p.argv[0])
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        if is_interpreter(&exe_base) {
            let target = p
                .argv
                .iter()
                .skip(1)
                .find(|a| !a.starts_with('-'))
                .map(String::as_str)
                .unwrap_or("");
            exe_base = Path::new(target)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            if exe_base == "run.py" && !target.is_empty() {
                exe_base = Path::new(target)
                    .parent()
                    .and_then(|d| d.file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
            }
        }
        let is_agent = exe_base == "nfua-polkit-agent"
            || exe_base == "lxqt-policykit-agent"
            || exe_base == "xfce-polkit"
            || exe_base == "mate-polkit"
            || (exe_base.starts_with("polkit-") && exe_base.contains("authentication-agent"));
        if !is_agent {
            continue;
        }
        if exe_base == "nfua-polkit-agent" && !p.argv.iter().any(|a| a == "--daemon") {
            continue;
        }
        if crate::proc_scan::is_live(p.pid, ctx, real) == Some(false) {
            continue;
        }
        matched.insert(p.pid);
        agents.push((p.pid, exe_base));
    }
    agents.sort();
    let mut bad = Vec::new();
    if agents.len() > 1 {
        let s: Vec<String> = agents
            .iter()
            .map(|(pid, n)| format!("{} (pid {})", n, pid))
            .collect();
        bad.push(format!("{} active: {}", agents.len(), s.join(", ")));
    } else if agents.is_empty() {
        if polkit_app.map(|a| a.kind == "resident").unwrap_or(false) {
            bad.push("none active (expected nfua-polkit-agent)".into());
        } else {
            return (Vec::new(), "none active (optional)".into());
        }
    }
    let detail = if let Some((pid, n)) = agents.first() {
        format!("1 active: {} (pid {})", n, pid)
    } else {
        "none active".into()
    };
    (bad, detail)
}

fn hotkeys_overlay_check(ctx: &ShellContext) -> (Vec<String>, String) {
    let cfg_base = nfua_common_rs::paths::xdg_base(nfua_common_rs::paths::XdgKind::Config);
    let overlay = cfg_base.join("nfua/settings/hotkeys.json");
    let old_overlay = ctx
        .legacy_first("folder", "nfua-settings")
        .map(|d| cfg_base.join(d).join("hotkeys.json"));
    let chosen_overlay = if overlay.exists() {
        Some(overlay.clone())
    } else {
        old_overlay.filter(|p| p.exists())
    };
    let Some(_) = chosen_overlay else {
        return (
            Vec::new(),
            format!(
                "no overlay ({}): nothing of the user's to check",
                ctx.tilde(&overlay)
            ),
        );
    };
    let settings = ctx.home.join(".local/bin/nfua-settings");
    let old_settings = ctx
        .legacy_first("command", "nfua-settings")
        .map(|c| ctx.home.join(".local/bin").join(c));
    let bin = if settings.exists() {
        Some(settings)
    } else {
        old_settings.filter(|p| p.exists())
    };
    let Some(bin) = bin else {
        return (
            vec!["Settings is not installed (no nfua-settings command) to check the overlay".into()],
            String::new(),
        );
    };
    let clean = ctx.clean_env(&[]);
    let (_rc, out, _) = run_cmd(
        &[
            bin.to_string_lossy().into_owned(),
            "--apply-hotkeys".into(),
            "--check".into(),
        ],
        20.0,
        Some(&clean),
        None,
    );
    let Some(data) = read_json(&out) else {
        return (
            vec!["`nfua-settings --apply-hotkeys --check` gave no JSON".into()],
            String::new(),
        );
    };
    let cmds = data
        .get("commands")
        .and_then(JsonValue::as_array)
        .map(|a| a.as_slice())
        .unwrap_or(&[]);
    let mut bad = Vec::new();
    let (_, shortcuts) = live_shortcuts();
    for c in cmds {
        let Some(co) = c.as_object() else { continue };
        let path = co.get("path").and_then(JsonValue::as_str).unwrap_or("");
        let cmd_s = co.get("command").and_then(JsonValue::as_str).unwrap_or("");
        let keys = co
            .get("keys")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(path);
        let live_out = shortcut_at(&shortcuts, path);
        if live_out.is_none() {
            bad.push(format!(
                "{} ({}): not in the live channel",
                keys,
                cmd_s.chars().take(60).collect::<String>()
            ));
        } else if live_out != Some(cmd_s) {
            bad.push(format!(
                "{}: live '{}', overlay '{}'",
                keys,
                live_out.unwrap_or("").chars().take(50).collect::<String>(),
                cmd_s.chars().take(50).collect::<String>()
            ));
        }
        if co.get("exists") != Some(&JsonValue::Bool(true)) {
            let prog = co.get("program").and_then(JsonValue::as_str).unwrap_or("?");
            bad.push(format!("{}: program {} does not exist", keys, prog));
        }
    }
    (
        bad,
        format!("{} command(s) in the overlay, all live", cmds.len()),
    )
}

fn library_layout_check(ctx: &ShellContext) -> (String, String, String) {
    let entries = |d: &str, pre: &str| -> Vec<String> {
        let mut out: Vec<String> = fs::read_dir(d)
            .ok()
            .map(|rd| {
                rd.flatten()
                    .filter_map(|e| e.file_name().into_string().ok())
                    .filter(|n| n.starts_with(pre))
                    .collect()
            })
            .unwrap_or_default();
        out.sort();
        out
    };
    let distro_files = entries("/usr/libexec/nfua", "");
    let local_dirs = entries("/usr/local/libexec", "nfua-");

    let lib = ctx.apps.iter().find(|a| a.kind == "library");
    let folder = lib
        .filter(|l| l.path.join("nfua_common/__init__.py").is_file())
        .map(|l| l.path.to_string_lossy().into_owned())
        .unwrap_or_default();
    if folder.is_empty() && crate::env_paths::installed_library_dir().is_none() {
        let lay = if !distro_files.is_empty() || ctx.installed_system() {
            "distro"
        } else {
            "local"
        };
        return (
            format!(
                "Pure-Rust mode (native nfua-common-rs); helpers: {} in /usr/libexec/nfua, {} folders /usr/local/libexec/nfua-*",
                distro_files.len(),
                local_dirs.len()
            ),
            String::new(),
            lay.to_string(),
        );
    }

    let probe = r#"
import json, os, sys
root = sys.argv[1]
if root: sys.path.insert(0, root)
out = {}
try:
    import nfua_common
    from nfua_common import legacy
    out["root"] = os.path.dirname(os.path.dirname(os.path.realpath(nfua_common.__file__)))
    out["version"] = getattr(nfua_common, "__version__", None)
    out["installed"] = bool(legacy.installed())
    from nfua_common import paths
    if hasattr(paths, "helper_layout"):
        out["layout"] = paths.helper_layout()
        out["helper_dir"] = paths.HELPER_DIR
        out["local_root"] = paths.LOCAL_HELPER_ROOT
except BaseException as e:
    out["error"] = "%s: %s" % (type(e).__name__, str(e)[:200])
print("\n@@" + json.dumps(out))
"#;
    let ask = |root: &str| -> Option<JsonValue> {
        let mut env_m = ctx.clean_env(&["DISPLAY", "WAYLAND_DISPLAY", "PYTHONPATH"]);
        env_m.insert("QT_QPA_PLATFORM".into(), "offscreen".into());
        env_m.insert("PYTHONDONTWRITEBYTECODE".into(), "1".into());
        let (_rc, out, _) = run_cmd(
            &[
                "/usr/bin/python3".into(),
                "-I".into(),
                "-c".into(),
                probe.into(),
                root.into(),
            ],
            20.0,
            Some(&env_m),
            Some(Path::new("/")),
        );
        let line = out.lines().find(|l| l.starts_with("@@"))?;
        let val: JsonValue = serde_json::from_str(&line[2..]).ok()?;
        if root.is_empty() {
            if let Some(err) = val.get("error").and_then(JsonValue::as_str) {
                if err.starts_with("ModuleNotFoundError") || err.starts_with("ImportError") {
                    return None;
                }
            }
        }
        Some(val)
    };
    let plain = ask("");
    let apps_v = if !folder.is_empty() {
        ask(&folder)
    } else {
        plain.clone()
    };

    let where_str = |x: Option<&JsonValue>| -> String {
        let Some(v) = x else {
            return "no library".into();
        };
        if let Some(e) = v.get("error").and_then(JsonValue::as_str) {
            return format!("could not be asked ({})", e);
        }
        let kind = if v.get("installed") == Some(&JsonValue::Bool(true)) {
            "installed package"
        } else {
            "checkout"
        };
        let lay_s = if let Some(lay) = v.get("layout").and_then(JsonValue::as_str) {
            let place = if lay == "distro" {
                format!("{}/<name>", v.get("helper_dir").and_then(JsonValue::as_str).unwrap_or("/usr/libexec/nfua"))
            } else {
                format!("{}/nfua-<app>/<name>", v.get("local_root").and_then(JsonValue::as_str).unwrap_or("/usr/local/libexec"))
            };
            format!("helper layout {} ({})", lay, place)
        } else {
            format!(
                "no paths.helper_layout in {} (0.2.42+): helpers in /usr/local/libexec/nfua-<app>/",
                v.get("version").and_then(JsonValue::as_str).unwrap_or("?")
            )
        };
        let root_p = Path::new(v.get("root").and_then(JsonValue::as_str).unwrap_or("?"));
        format!(
            "nfua_common {} from {} ({}): {}",
            v.get("version").and_then(JsonValue::as_str).unwrap_or("?"),
            ctx.tilde(root_p),
            kind,
            lay_s
        )
    };

    let mut parts = vec![format!("apps import {}", where_str(apps_v.as_ref()))];
    if !folder.is_empty() {
        let ps = match &plain {
            None => "no installed library (no python3-nfua-common)".into(),
            Some(v) => where_str(Some(v)),
        };
        parts.push(format!("a plain python3 finds {}", ps));
    }
    parts.push(format!(
        "helpers: {} in /usr/libexec/nfua, {} folders /usr/local/libexec/nfua-*",
        distro_files.len(),
        local_dirs.len()
    ));

    let lay = apps_v
        .as_ref()
        .and_then(|v| v.get("layout").and_then(JsonValue::as_str))
        .map(String::from)
        .unwrap_or_else(|| {
            if apps_v.as_ref().and_then(|v| v.get("installed")) == Some(&JsonValue::Bool(true)) {
                "distro".into()
            } else {
                "local".into()
            }
        });
    let mut notes = Vec::new();
    if let Some(pv) = &plain {
        if pv.get("error").is_none()
            && !folder.is_empty()
            && pv.get("root") != apps_v.as_ref().and_then(|v| v.get("root"))
        {
            notes.push(format!(
                "an installed library ({}, {}) sits beside the checkout the apps use: packaged programs use it",
                pv.get("version").and_then(JsonValue::as_str).unwrap_or("?"),
                pv.get("root").and_then(JsonValue::as_str).unwrap_or("?")
            ));
        }
    }
    if lay == "local" && !distro_files.is_empty() {
        notes.push(format!(
            "packaged helpers in /usr/libexec/nfua ({}): this PC's apps use /usr/local/libexec/nfua-<app>/",
            distro_files.iter().take(6).cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    if lay == "distro" && !local_dirs.is_empty() {
        notes.push(format!(
            "old helper folders under /usr/local/libexec ({}): the packaged apps use /usr/libexec/nfua",
            local_dirs.iter().take(6).cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    (parts.join("; "), notes.join("; "), lay)
}

fn helper_copies_check(ctx: &ShellContext, layout: &str) -> (Vec<String>, String) {
    if layout == "distro" {
        return (
            Vec::new(),
            "packaged helpers (/usr/libexec/nfua, owned by dpkg): not compared with a source".into(),
        );
    }
    let marker = "/usr/local/libexec/nfua-accounts/nfua-accounts-helper";
    if !Path::new(marker).exists() {
        return (Vec::new(), "none installed".into());
    }
    let inst = ctx
        .root
        .join(ctx.folder_name("nfua-accounts", None))
        .join("install.py");
    if !inst.is_file() {
        return (Vec::new(), "Pure-Rust mode (native helpers)".into());
    }
    let clean = ctx.clean_env(&[]);
    let (_rc, text, _) = run_cmd(
        &[
            "/usr/bin/python3".into(),
            inst.to_string_lossy().into_owned(),
            "--status".into(),
        ],
        20.0,
        Some(&clean),
        None,
    );
    let Some(data) = read_json(&text) else {
        return (vec!["accounts: install.py --status gave no JSON".into()], String::new());
    };
    let mut stale = Vec::new();
    if let Some(hf) = data.get("helper_files").and_then(JsonValue::as_object) {
        for (p, f) in hf {
            if f.get("present") == Some(&JsonValue::Bool(true))
                && f.get("current") == Some(&JsonValue::Bool(false))
            {
                stale.push(p.clone());
            }
        }
    }
    if data.get("helper_current") == Some(&JsonValue::Bool(false)) && stale.is_empty() {
        stale.push(marker.to_string());
    }
    let bad: Vec<String> = stale
        .into_iter()
        .map(|p| format!("accounts: {} is older than its source (the user reruns install.py --helper)", p))
        .collect();
    (bad, "accounts current".into())
}

fn is_elf(p: &Path) -> bool {
    let Ok(mut f) = fs::File::open(p) else { return false };
    let mut b = [0u8; 4];
    use std::io::Read;
    f.read_exact(&mut b).is_ok() && &b == b"\x7fELF"
}

fn file_mtime_f64(p: &Path) -> Option<f64> {
    fs::metadata(p)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs_f64())
}

fn elf_age_check(ctx: &ShellContext) -> (Vec<String>, String) {
    let mut bad = Vec::new();
    let mut checked = 0usize;
    let mut seen_dirs = BTreeSet::new();
    let home_real = fs::canonicalize(&ctx.home).unwrap_or_else(|_| ctx.home.clone());
    let root_real = fs::canonicalize(&ctx.root).unwrap_or_else(|_| ctx.root.clone());

    for a in &ctx.apps {
        if !seen_dirs.insert(a.dir.clone()) {
            continue;
        }
        let repo = ctx.root.join(&a.dir);
        if !repo.join(".git").is_dir() {
            continue;
        }
        let Ok(files) = licences::tracked_files(&repo) else {
            continue;
        };
        let mut newest: Option<(f64, String)> = None;
        for f in files {
            if !CPP_SRC_EXTS.iter().any(|ext| f.ends_with(ext))
                || f.starts_with("tests/")
                || f.starts_with("test/")
                || f.starts_with("driver/")
                || f.starts_with("xfwm4-patch/")
            {
                continue;
            }
            if let Some(mt) = file_mtime_f64(&repo.join(&f)) {
                if newest.as_ref().map(|(m, _)| mt > *m).unwrap_or(true) {
                    newest = Some((mt, f));
                }
            }
        }
        let Some((newest_mt, newest_src)) = newest else {
            continue;
        };
        let mut cands = Vec::new();
        if let Some(l) = &a.launcher {
            if let Some(lp) = ctx.launcher_path(l) {
                cands.push(lp);
            }
        }
        for pr in &a.procs {
            cands.push(ctx.resolve_path(&pr.script));
        }
        let bdir = repo.join("build");
        if let Ok(rd) = fs::read_dir(&bdir) {
            let mut entries: Vec<_> = rd.flatten().collect();
            entries.sort_by_key(|e| e.file_name());
            for e in entries {
                let fn_s = e.file_name().to_string_lossy().into_owned();
                if fn_s == a.new_dir
                    || fn_s.starts_with(&format!("{}-", a.new_dir))
                    || fn_s.starts_with(&format!("lib{}", a.id))
                {
                    cands.push(e.path());
                }
            }
        }
        let mut seen_bins = BTreeSet::new();
        for c in cands {
            let Ok(rp) = fs::canonicalize(&c) else { continue };
            if !seen_bins.insert(rp.clone()) || !rp.is_file() {
                continue;
            }
            if !rp.starts_with(&home_real) && !rp.starts_with(&root_real) {
                continue;
            }
            if !is_elf(&rp) {
                continue;
            }
            checked += 1;
            if let Some(bmt) = file_mtime_f64(&rp) {
                if bmt + 2.0 < newest_mt {
                    bad.push(format!(
                        "{}: {} is older than {} (rebuild)",
                        a.id,
                        ctx.tilde(&rp),
                        newest_src
                    ));
                }
            }
        }
    }
    (bad, format!("{} compiled binaries current", checked))
}

fn licence_files_check(ctx: &ShellContext) -> (Vec<String>, String, String, String) {
    let mut seen = BTreeSet::new();
    let mut missing = Vec::new();
    let mut other = Vec::new();
    let mut ok = 0usize;
    let mut personal = Vec::new();

    for a in &ctx.apps {
        if !seen.insert(a.dir.clone()) || !a.path.is_dir() {
            continue;
        }
        let lf = licences::root_licence_file(&a.path, None);
        let expected = a.root_licence.as_deref().unwrap_or(licences::CODE);
        if !a.distro {
            if !licences::root_matches(lf.spdx.as_deref(), expected) {
                personal.push(a.dir.clone());
            }
            continue;
        }
        if !lf.present {
            missing.push(a.dir.clone());
        } else if !licences::root_matches(lf.spdx.as_deref(), expected) {
            other.push(format!(
                "{} ({} in {})",
                a.dir,
                lf.spdx.as_deref().unwrap_or("?"),
                lf.file.as_deref().unwrap_or("?")
            ));
        } else {
            ok += 1;
        }
    }
    let mut bad = Vec::new();
    if !missing.is_empty() {
        bad.push(format!(
            "no root LICENSE in {} repo{}: {}",
            missing.len(),
            if missing.len() == 1 { "" } else { "s" },
            missing.join(" ")
        ));
    }
    if !other.is_empty() {
        bad.push(format!("root LICENSE is not the Unlicense: {}", other.join(", ")));
    }
    let note = if personal.is_empty() {
        String::new()
    } else {
        format!(
            "not in the distro (distro = false, not counted): {}",
            personal.join(" ")
        )
    };
    let known = if !bad.is_empty() {
        format!(
            "gate A refuses a pinned repo without it; the M3 licence sweep adds them ({} of {} have it now)",
            ok,
            ok + missing.len() + other.len()
        )
    } else {
        String::new()
    };
    (
        bad,
        format!("{} repos, each with the Unlicense", ok),
        known,
        note,
    )
}

fn sysprop_signin_checks(ctx: &ShellContext) -> Vec<(String, Vec<String>, String, String)> {
    let primary = ctx.home.join(".local/bin/nfua-sysprop-signin");
    let old = ctx
        .legacy_first("command", "nfua-sysprop-signin")
        .map(|c| ctx.home.join(".local/bin").join(c));
    let signin = if primary.exists() {
        Some(primary)
    } else {
        old.filter(|p| p.exists())
    };
    let Some(signin) = signin else {
        return Vec::new();
    };
    let clean = ctx.clean_env(&[]);
    let (rc, out, _) = run_cmd(
        &[signin.to_string_lossy().into_owned(), "--check".into()],
        20.0,
        Some(&clean),
        None,
    );
    let data = read_json(&out);
    let base = signin
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("nfua-sysprop-signin");
    let (err, exp_n, path_n, skipped_map) = match &data {
        Some(d) => {
            let err = d
                .get("error")
                .and_then(JsonValue::as_str)
                .map(String::from)
                .or_else(|| if rc != Some(0) { Some(format!("exit code {:?}", rc)) } else { None })
                .unwrap_or_default();
            let en = d.get("export").and_then(JsonValue::as_array).map(|a| a.len()).unwrap_or(0);
            let pn = d.get("path_after").and_then(JsonValue::as_array).map(|a| a.len()).unwrap_or(0);
            let sk: Vec<(String, String)> = d
                .get("skipped")
                .and_then(JsonValue::as_object)
                .map(|o| {
                    o.iter()
                        .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string()))
                        .collect()
                })
                .unwrap_or_default();
            (err, en, pn, sk)
        }
        None => (format!("no JSON (exit code {:?})", rc), 0, 0, Vec::new()),
    };

    let mut out_checks = vec![(
        format!("the sign-in importer of environment variables works ({} --check)", base),
        if err.is_empty() { Vec::new() } else { vec![err] },
        format!("{} variable(s), PATH {} folder(s)", exp_n, path_n),
        String::new(),
    )];

    let xsessionrc = fs::read_to_string(ctx.home.join(".xsessionrc")).unwrap_or_default();
    let mut info = Vec::new();
    if !xsessionrc.contains("nfua-sysprop-signin") {
        let old_hit = ctx
            .legacy_vals("command", "nfua-sysprop-signin")
            .into_iter()
            .find(|o| xsessionrc.contains(o.as_str()));
        if let Some(oh) = old_hit {
            info.push(format!(
                "~/.xsessionrc still imports it by its old name {} (works while that link stays, the coordinator changes the line)",
                oh
            ));
        } else {
            info.push("~/.xsessionrc does not import it yet (the coordinator adds the line once the user ran install.py)".into());
        }
    }
    for (k, why) in skipped_map {
        info.push(format!("skipped {}: {}", k, why));
    }
    out_checks.push((
        "System Properties' sign-in import is in ~/.xsessionrc and skips nothing".into(),
        info,
        "imported, nothing skipped".into(),
        "information, not an error".into(),
    ));
    out_checks
}

type RootCallReport = (Vec<String>, Vec<String>, BTreeMap<(String, String), usize>);

fn root_calls_of_tests(ctx: &ShellContext) -> RootCallReport {
    let (rc, out, _) = run_cmd(
        &[
            "sudo".into(),
            "-n".into(),
            "journalctl".into(),
            "-b".into(),
            "_COMM=sudo".into(),
            "-o".into(),
            "json".into(),
            "--no-pager".into(),
        ],
        30.0,
        None,
        None,
    );
    if rc != Some(0) {
        return (Vec::new(), Vec::new(), BTreeMap::new());
    }
    let cache_pre = format!("{}/.cache/", ctx.home.to_string_lossy());
    let root_pre = format!("{}/", ctx.root.to_string_lossy());
    let mut found = Vec::new();
    let counts = BTreeMap::new();
    for line in out.lines() {
        let Ok(d) = serde_json::from_str::<JsonValue>(line) else {
            continue;
        };
        let Some(m) = d.get("MESSAGE").and_then(JsonValue::as_str) else {
            continue;
        };
        let Some((_, cmd)) = m.split_once("COMMAND=") else {
            continue;
        };
        let pwd = m
            .split_once("PWD=")
            .and_then(|(_, r)| r.split_once(" ;"))
            .map(|(p, _)| p)
            .unwrap_or("");
        let is_test = pwd.contains("/.cache/nfua-shell/committed-")
            || (pwd.starts_with(&root_pre) && pwd[root_pre.len()..].contains("/tests"))
            || pwd.starts_with(&format!("{}nfua-sh-", cache_pre))
            || pwd.contains("-test/");
        if !is_test {
            continue;
        }
        let ts = d
            .get("__REALTIME_TIMESTAMP")
            .and_then(JsonValue::as_str)
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0)
            / 1_000_000;
        let day = format_local_time(ts, "%Y-%m-%d");
        let hms = format_local_time(ts, "%H:%M:%S");
        found.push(format!(
            "{} {}: {}  (in {})",
            day,
            hms,
            cmd.chars().take(100).collect::<String>(),
            pwd
        ));
    }
    (found, Vec::new(), counts)
}

fn summary_count_without_status(ctx: &ShellContext) -> BTreeMap<String, Vec<String>> {
    let mut common_dirs: BTreeSet<String> = BTreeSet::new();
    common_dirs.insert("nfua-common".into());
    for o in ctx.legacy_vals("folder", "nfua-common") {
        common_dirs.insert(o);
    }
    let rx = Regex::new(r"\b(?:nfua|[a-z]\d+)_count\b([^;|&\n]*)").unwrap();
    let mut found: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let Ok(rd) = fs::read_dir(&ctx.root) else {
        return found;
    };
    let mut projs: Vec<_> = rd.flatten().collect();
    projs.sort_by_key(|e| e.file_name());
    for e in projs {
        let proj = e.file_name().to_string_lossy().into_owned();
        if proj.ends_with("-dev") || common_dirs.contains(&proj) {
            continue;
        }
        let tests_dir = e.path().join("tests");
        if !tests_dir.is_dir() {
            continue;
        }
        let mut sh_files = Vec::new();
        collect_ext_files(&tests_dir, ".sh", &mut sh_files);
        for p in sh_files {
            let Ok(text) = fs::read_to_string(&p) else {
                continue;
            };
            let rel = p
                .strip_prefix(e.path())
                .unwrap_or(&p)
                .to_string_lossy()
                .into_owned();
            for (idx, line) in text.lines().enumerate() {
                if line.trim_start().starts_with('#') {
                    continue;
                }
                let code = line.split('#').next().unwrap_or("");
                for (s, end) in rx.find_all(code) {
                    let matched = &code[s..end];
                    let rest = matched.split_once("_count").map(|x| x.1).unwrap_or("");
                    if rest.trim_start().starts_with("()") {
                        continue;
                    }
                    let args = shlex_split(rest, false)
                        .unwrap_or_else(|_| rest.split_whitespace().map(String::from).collect());
                    let need = if args.first().map(String::as_str) == Some("-f") {
                        3
                    } else {
                        2
                    };
                    if args.len() < need {
                        found
                            .entry(proj.clone())
                            .or_default()
                            .push(format!("{}:{}", rel, idx + 1));
                    }
                }
            }
        }
    }
    found
}

fn collect_ext_files(dir: &Path, ext: &str, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        let p = e.path();
        if p.is_dir() {
            if name != ".git" && name != "__pycache__" {
                collect_ext_files(&p, ext, out);
            }
        } else if name.ends_with(ext) {
            out.push(p);
        }
    }
}

fn filedialog_checks(ctx: &ShellContext) -> Vec<(String, Vec<String>, String, String)> {
    let primary = ctx.home.join(".local/bin/nfua-filedialog");
    let old = ctx
        .legacy_first("folder", "nfua-filedialog")
        .map(|c| ctx.home.join(".local/bin").join(c));
    if !primary.exists() && !old.map(|p| p.exists()).unwrap_or(false) {
        return Vec::new();
    }
    let inst = ctx
        .root
        .join(ctx.folder_name("nfua-filedialog", None))
        .join("install.py");
    if !inst.is_file() {
        return Vec::new();
    }
    let clean = ctx.clean_env(&[]);
    let (_rc, out, _) = run_cmd(
        &[
            "/usr/bin/python3".into(),
            inst.to_string_lossy().into_owned(),
            "--status".into(),
        ],
        20.0,
        Some(&clean),
        None,
    );
    let Some(data) = read_json(&out) else {
        return vec![(
            "the file dialog's portal backend is installed (install.py --status)".into(),
            vec!["install.py --status gave no JSON".into()],
            String::new(),
            String::new(),
        )];
    };
    let files_obj = data.get("files").and_then(JsonValue::as_object);
    let bad: Vec<String> = files_obj
        .map(|m| {
            m.iter()
                .filter(|(_, v)| v.as_str() != Some("installed"))
                .map(|(p, v)| format!("{}: {}", p, v.as_str().unwrap_or("?")))
                .collect()
        })
        .unwrap_or_default();
    let n_files = files_obj.map(|m| m.len()).unwrap_or(0);
    let uls = data
        .get("unit_load_state")
        .and_then(JsonValue::as_str)
        .unwrap_or("?");
    let mut res = vec![(
        "the file dialog's portal backend is installed (install.py --status)".into(),
        bad,
        format!("{} files installed, unit {}", n_files, uls),
        String::new(),
    )];
    let line = data
        .get("filechooser_line")
        .and_then(JsonValue::as_str)
        .unwrap_or("");
    let first = line
        .split_once('=')
        .map(|(_, r)| r.split(';').next().unwrap_or("").trim())
        .unwrap_or("");
    let mut allowed: Vec<String> = vec!["nfua".into()];
    for o in ctx.legacy_vals("folder", "nfua-filedialog") {
        if let Some(pre) = o.strip_suffix("filedialog") {
            allowed.push(pre.to_string());
        }
    }
    let conf = data
        .get("portals_conf")
        .and_then(JsonValue::as_str)
        .unwrap_or("");
    let bad2 = if allowed.iter().any(|a| a == first) {
        Vec::new()
    } else {
        vec![format!(
            "no FileChooser=nfua line first: the {} dialog is used",
            if first.is_empty() { "GTK" } else { first }
        )]
    };
    res.push((
        format!(
            "the portals use the shell's file dialog first (FileChooser line in {})",
            ctx.tilde(Path::new(conf))
        ),
        bad2,
        line.to_string(),
        "information, not an error".into(),
    ));
    res
}

/// The shortcuts in force, as `path value` lines: from the hotkey list of the own session, else from the
/// settings service of the other desktop (which must not be started while the own session runs).
fn live_shortcuts() -> (Option<i32>, String) {
    if nfua_common_rs::session::sessiond_running() {
        let file = nfua_common_rs::paths::xdg_base(nfua_common_rs::paths::XdgKind::Config)
            .join("nfua/session/hotkeys.json");
        if let Ok(text) = fs::read_to_string(file) {
            return match hotkey_lines(&text) {
                Some(lines) => (Some(0), lines),
                None => (Some(1), String::new()),
            };
        }
    }
    let argv = ["xfconf-query", "-c", "xfce4-keyboard-shortcuts", "-l", "-v"].map(String::from);
    let (rc, out, _) = run_cmd(&argv, 10.0, None, None);
    (rc, out)
}

/// `hotkeys.json` as the lines [`live_shortcuts`] promises.
pub fn hotkey_lines(json_text: &str) -> Option<String> {
    let list: Vec<JsonValue> = serde_json::from_str(json_text).ok()?;
    let mut out = String::from("/commands/custom/override true\n");
    for h in &list {
        let text = |k: &str| h.get(k).and_then(JsonValue::as_str);
        if let (Some(accel), Some(command), true) =
            (text("accel"), text("command"), h.get("enabled") != Some(&JsonValue::Bool(false)))
        {
            out.push_str(&format!("/commands/custom/{accel} {command}\n"));
        }
    }
    Some(out)
}

/// Value of one path in those lines.
pub fn shortcut_at<'a>(lines: &'a str, path: &str) -> Option<&'a str> {
    lines.lines().find_map(|l| {
        let (p, v) = l.split_once(char::is_whitespace).unwrap_or((l, ""));
        (p == path).then(|| v.trim())
    })
}

fn real_agents(ctx: &ShellContext, real: &[String]) -> BTreeSet<i32> {
    let mut pids = BTreeSet::new();
    let mut panel_names: Vec<String> = vec![
        "nfua-wm".into(),
        "xfwm4".into(),
        "xfsettingsd".into(),
        "xfce4-panel".into(),
        "nfua-taskbar".into(),
    ];
    panel_names.extend(ctx.legacy_vals("command", "nfua-taskbar"));
    for p in scan() {
        if !panel_names.iter().any(|n| n == &p.name) {
            continue;
        }
        if let Some(env) = crate::proc_scan::proc_env(p.pid) {
            if env.get("DISPLAY").map(|s| !s.is_empty()).unwrap_or(false)
                && crate::proc_scan::on_real_display(&env, real)
            {
                if let Some(ap) = env.get("SSH_AGENT_PID").and_then(|s| s.parse::<i32>().ok()) {
                    pids.insert(ap);
                }
            }
        }
    }
    let (rc, out, _) = run_cmd(
        &[
            "systemctl".into(),
            "--user".into(),
            "show".into(),
            "-p".into(),
            "MainPID".into(),
            "--value".into(),
            "ssh-agent.service".into(),
        ],
        5.0,
        None,
        None,
    );
    if rc == Some(0) {
        if let Ok(mp) = out.trim().parse::<i32>() {
            if mp > 0 {
                pids.insert(mp);
            }
        }
    }
    pids
}

fn test_leftovers(ctx: &ShellContext, real: &[String]) -> Vec<String> {
    let procs = user_procs_map();
    let mut reapers = BTreeSet::new();
    reapers.insert(1i32);
    for p in procs.values() {
        if p.name == "systemd" && p.ppid == 1 {
            reapers.insert(p.pid);
        }
    }
    let real_ag = real_agents(ctx, real);
    let now = now_epoch_f64();
    let uid_dir = format!("/run/user/{}", crate::proc_scan::current_uid());
    let mut pids: Vec<i32> = procs.keys().copied().collect();
    pids.sort();
    let mut found = Vec::new();
    for pid in pids {
        let p = &procs[&pid];
        if now - p.started < 1800.0 || !reapers.contains(&p.ppid) {
            continue;
        }
        match p.name.as_str() {
            "ssh-agent" => {
                if !real_ag.contains(&pid) {
                    found.push(format!("ssh-agent {} (orphaned)", pid));
                }
            }
            "Xvfb" => {
                if !p.argv.iter().any(|a| ctx.keep_displays.contains(a)) {
                    found.push(format!("Xvfb {} (orphaned hidden screen)", pid));
                }
            }
            "lightdm" => {
                if p.argv.iter().any(|a| a == "--test-mode") {
                    found.push(format!("lightdm {} (orphaned --test-mode)", pid));
                }
            }
            "dbus-daemon" | "xfconfd" => {
                let Some(env) = crate::proc_scan::proc_env(pid) else {
                    continue;
                };
                let disp = env.get("DISPLAY").map(String::as_str).unwrap_or("");
                let rt = env.get("XDG_RUNTIME_DIR").map(String::as_str).unwrap_or("");
                let mut why = Vec::new();
                if !disp.is_empty()
                    && !crate::proc_scan::on_real_display(&env, real)
                    && !ctx
                        .keep_displays
                        .contains(disp.split('.').next().unwrap_or(disp))
                {
                    why.push(format!("DISPLAY {}", disp));
                }
                if !rt.is_empty() && rt != uid_dir {
                    why.push(format!("runtime {}", rt));
                }
                if !why.is_empty() {
                    found.push(format!("{} {} ({})", p.name, pid, why.join(", ")));
                }
            }
            _ => {}
        }
    }
    found
}

fn code_files(repo: &Path) -> Vec<String> {
    let Ok(tracked) = licences::tracked_files(repo) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for rel in tracked {
        let p = repo.join(&rel);
        if rel.ends_with(".py") || rel.ends_with(".sh") {
            out.push(rel);
        } else if !Path::new(&rel)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .contains('.')
            && p.is_file()
            && !p.symlink_metadata().map(|m| m.file_type().is_symlink()).unwrap_or(true)
        {
            if let Ok(bytes) = fs::read(&p) {
                let head = String::from_utf8_lossy(&bytes[..bytes.len().min(200)]);
                let line1 = head.lines().next().unwrap_or("");
                if line1.starts_with("#!")
                    && (line1.contains("python")
                        || line1.contains("bash")
                        || line1.contains("sh")
                        || line1.contains("dash"))
                {
                    out.push(rel);
                }
            }
        }
    }
    out
}

fn extract_script_words(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && !is_script_word_byte(bytes[i]) {
            i += 1;
        }
        let start = i;
        while i < bytes.len() && is_script_word_byte(bytes[i]) {
            i += 1;
        }
        if i > start {
            let w = &text[start..i];
            if w.ends_with(".py") || w.ends_with(".sh") {
                out.push(w);
            }
        }
    }
    out
}

fn is_script_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'_' | b'.' | b'/' | b'*' | b'?' | b'[' | b']' | b'$' | b'{' | b'}' | b'~' | b'-'
        )
}

fn replace_shell_vars_with_star(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            i += 1;
            if i < bytes.len() && bytes[i] == b'{' {
                i += 1;
                while i < bytes.len() && bytes[i] != b'}' {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
                out.push('*');
            } else {
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                out.push('*');
            }
        } else {
            out.push(bytes[i] as char);
            i += 1;
        }
    }
    out
}

fn unlisted_tests(entries: &[&AppSpec]) -> (usize, Vec<String>) {
    let root = &entries[0].path;
    let tests_dir = root.join("tests");
    if !tests_dir.is_dir() {
        return (0, Vec::new());
    }
    let rels: Vec<String> = match licences::tracked_files(root) {
        Ok(tr) if !tr.is_empty() => tr
            .into_iter()
            .filter_map(|f| f.strip_prefix("tests/").map(String::from))
            .collect(),
        _ => {
            let mut walk = Vec::new();
            collect_all_under(&tests_dir, &tests_dir, &mut walk);
            walk
        }
    };
    let mut found = Vec::new();
    for rel in rels {
        let p = tests_dir.join(&rel);
        if p.is_file()
            && !p.symlink_metadata().map(|m| m.file_type().is_symlink()).unwrap_or(true)
            && !rel.contains("__pycache__")
            && (rel.ends_with(".py") || rel.ends_with(".sh") || is_executable_file(&p))
        {
            found.push(rel);
        }
    }
    found.sort();
    if found.is_empty() {
        return (0, Vec::new());
    }

    let mut texts: Vec<String> = entries
        .iter()
        .flat_map(|a| a.tests.iter().map(|t| t.cmd.clone()))
        .collect();
    let mut listed: BTreeSet<String> = entries
        .iter()
        .flat_map(|a| a.not_run.iter().cloned())
        .collect();
    for rel in &found {
        if has_not_run_header(&tests_dir.join(rel)) {
            listed.insert(rel.clone());
        }
    }
    for f in &listed {
        if f.contains('/') || tests_dir.join(f).is_file() {
            texts.push(format!("tests/{}", f));
        } else {
            texts.push(f.clone());
        }
    }

    let mut seen_files: BTreeSet<PathBuf> = BTreeSet::new();
    let mut idx = 0;
    while idx < texts.len() {
        let cur = texts[idx].clone();
        for w in extract_script_words(&cur) {
            let base = Path::new(w).file_name().and_then(|x| x.to_str()).unwrap_or(w);
            let mut rel_clean = w;
            while let Some(r) = rel_clean
                .strip_prefix("~/")
                .or_else(|| rel_clean.strip_prefix("./"))
                .or_else(|| {
                    if rel_clean.starts_with('$') {
                        rel_clean.find('/').map(|pos| &rel_clean[pos + 1..])
                    } else {
                        None
                    }
                })
            {
                rel_clean = r;
            }
            for cand in [
                root.join(rel_clean),
                tests_dir.join(rel_clean),
                tests_dir.join(base),
                root.join(base),
            ] {
                if cand.is_file() && seen_files.insert(cand.clone()) {
                    if let Ok(body) = fs::read_to_string(&cand) {
                        texts.push(body);
                    }
                }
            }
        }
        idx += 1;
    }

    let mut reached = BTreeSet::new();
    loop {
        let everything = texts.join("\n");
        let mut patterns: BTreeSet<String> = BTreeSet::new();
        for w in extract_script_words(&everything) {
            let base = Path::new(w).file_name().and_then(|x| x.to_str()).unwrap_or(w);
            if base.contains('*') || base.contains('?') || base.contains('[') {
                patterns.insert(base.to_string());
            }
            if base.contains('$') {
                let pat = replace_shell_vars_with_star(base);
                if pat.chars().filter(|&c| c != '*').count() > 4 {
                    patterns.insert(pat);
                }
            }
        }
        let mut newly = Vec::new();
        for rel in &found {
            if reached.contains(rel) {
                continue;
            }
            let base = Path::new(rel)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(rel);
            let stem = Path::new(base)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(base);
            let hit = everything.contains(base)
                || patterns.iter().any(|pat| fnmatch(base, pat))
                || (base.ends_with(".py")
                    && (everything.contains(&format!("import {}", stem))
                        || everything.contains(&format!("from {} ", stem))
                        || everything.contains(&format!("-m {}", stem))
                        || everything.contains(stem)));
            if hit {
                newly.push(rel.clone());
            }
        }
        if newly.is_empty() {
            break;
        }
        for rel in newly {
            reached.insert(rel.clone());
            let p = tests_dir.join(&rel);
            if seen_files.insert(p.clone()) {
                if let Ok(body) = fs::read_to_string(&p) {
                    texts.push(body);
                }
            }
        }
    }

    let missing: Vec<String> = found
        .iter()
        .filter(|rel| {
            let base = Path::new(rel)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(rel);
            !reached.contains(*rel) && !listed.contains(*rel) && !listed.contains(base)
        })
        .cloned()
        .collect();
    (found.len(), missing)
}

fn collect_all_under(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name == "__pycache__" || name.starts_with('.') {
            continue;
        }
        let p = e.path();
        if p.is_dir() {
            collect_all_under(root, &p, out);
        } else if let Ok(rel) = p.strip_prefix(root) {
            out.push(rel.to_string_lossy().into_owned());
        }
    }
}

fn has_not_run_header(p: &Path) -> bool {
    let Ok(text) = fs::read_to_string(p) else {
        return false;
    };
    text.lines().take(10).any(|l| {
        let low = l.to_ascii_lowercase();
        low.contains("not run") || low.contains("not a test")
    })
}

/// Strip Python triple-quoted strings (docstrings/multiline literals) and `#`
/// comments while keeping exact 1-based line numbers for code-scanning checks.
pub(crate) fn strip_py_comments_and_docstrings(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut out = String::with_capacity(n);
    let mut i = 0;
    let mut in_triple: Option<u8> = None;
    let mut in_single: Option<u8> = None;

    while i < n {
        if let Some(q) = in_triple {
            if i + 2 < n && bytes[i] == q && bytes[i + 1] == q && bytes[i + 2] == q {
                out.push_str("   ");
                i += 3;
                in_triple = None;
            } else if bytes[i] == b'\\' && i + 1 < n {
                if bytes[i + 1] == b'\n' {
                    out.push(' ');
                    out.push('\n');
                } else {
                    out.push_str("  ");
                }
                i += 2;
            } else if bytes[i] == b'\n' {
                out.push('\n');
                i += 1;
            } else {
                out.push(' ');
                i += 1;
            }
            continue;
        }
        if let Some(q) = in_single {
            let ch = text[i..].chars().next().unwrap();
            let clen = ch.len_utf8();
            if bytes[i] == b'\\' && i + 1 < n {
                out.push('\\');
                let nx = text[i + 1..].chars().next().unwrap();
                out.push(nx);
                i += 1 + nx.len_utf8();
            } else if bytes[i] == q {
                out.push(q as char);
                i += 1;
                in_single = None;
            } else if bytes[i] == b'\n' {
                out.push('\n');
                i += 1;
                in_single = None;
            } else {
                out.push(ch);
                i += clen;
            }
            continue;
        }
        if bytes[i] == b'#' {
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if (bytes[i] == b'"' || bytes[i] == b'\'')
            && i + 2 < n
            && bytes[i + 1] == bytes[i]
            && bytes[i + 2] == bytes[i]
        {
            in_triple = Some(bytes[i]);
            out.push_str("   ");
            i += 3;
            continue;
        }
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            in_single = Some(bytes[i]);
            out.push(bytes[i] as char);
            i += 1;
            continue;
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out.lines().map(String::from).collect()
}

fn is_py_file(rel: &str, full: &Path) -> bool {
    if rel.ends_with(".py") {
        return true;
    }
    if rel.ends_with(".sh") {
        return false;
    }
    fs::read(full)
        .ok()
        .map(|b| {
            String::from_utf8_lossy(&b[..b.len().min(200)])
                .lines()
                .next()
                .unwrap_or("")
                .contains("python")
        })
        .unwrap_or(false)
}

fn xdotool_check(ctx: &ShellContext) -> (Vec<String>, String, usize) {
    let rx_sh = Regex::new(
        r#"(?:^|[\s;&|(`'"])(?:\S*/)?(?:xdotool|\$\{?XDO\w*\}?"?)(?=\s)([^|;&\n]*?)\s(key|type)(?=\s|$)"#,
    )
    .unwrap();
    let rx_py_list = Regex::new_icase(
        r#"(?:["'](?:\S*/)?xdotool["']|\b[A-Za-z_]*xdo[A-Za-z0-9_]*)\s*,\s*["'](key|type)["']\s*,"#,
    )
    .unwrap();
    let rx_py_call = Regex::new_icase(r#"\b[A-Za-z_]*xdo[A-Za-z0-9_]*\s*\(\s*["'](key|type)["']\s*,"#).unwrap();

    let mut bad = Vec::new();
    let mut n = 0usize;
    let dirs: BTreeSet<&str> = ctx.apps.iter().map(|a| a.dir.as_str()).collect();
    for d in dirs {
        let repo = ctx.root.join(d);
        for rel in code_files(&repo) {
            n += 1;
            let full = repo.join(&rel);
            let Ok(text) = fs::read_to_string(&full) else {
                continue;
            };
            if !text.to_ascii_lowercase().contains("xdo") {
                continue;
            }
            let py = is_py_file(&rel, &full);
            let lines: Vec<String> = if py {
                strip_py_comments_and_docstrings(&text)
            } else {
                text.lines().map(String::from).collect()
            };
            let mut hits = Vec::new();
            for (idx, line) in lines.iter().enumerate() {
                let t = line.trim_start();
                if t.is_empty() || t.starts_with('#') || t.starts_with("echo ") || t.starts_with("printf ") {
                    continue;
                }
                if py {
                    if let Some((s, e)) = rx_py_list.find(line).or_else(|| rx_py_call.find(line)) {
                        let m = &line[s..e];
                        let word = if m.contains("\"type\"") || m.contains("'type'") {
                            "type"
                        } else {
                            "key"
                        };
                        hits.push(format!("{} ({})", idx + 1, word));
                        continue;
                    }
                    // Bare string statement is a docstring, skip.
                    let tr = t.trim_end();
                    if (tr.starts_with('"') && tr.ends_with('"')) || (tr.starts_with('\'') && tr.ends_with('\'')) {
                        continue;
                    }
                }
                if rx_sh.is_match(line) {
                    let word = if line.contains(" type ") { "type" } else { "key" };
                    hits.push(format!("{} ({})", idx + 1, word));
                }
            }
            if !hits.is_empty() {
                let s = if hits.len() > 12 {
                    format!(
                        "{} … {} more",
                        hits[..12].join(", "),
                        hits.len() - 12
                    )
                } else {
                    hits.join(", ")
                };
                bad.push(format!(
                    "{}/{}: line{} {}",
                    d,
                    rel,
                    if hits.len() == 1 { "" } else { "s" },
                    s
                ));
            }
        }
    }
    let dictate = ctx.folder_name("nfua-dictate", None);
    let known_xdo: Vec<String> = bad
        .iter()
        .filter(|b| {
            b.starts_with(&format!("{}/dictated.py:", dictate))
                || b.starts_with(&format!("{}/tests/test_paste.py:", dictate))
        })
        .cloned()
        .collect();
    let other_xdo: Vec<String> = bad
        .into_iter()
        .filter(|b| !known_xdo.contains(b))
        .collect();
    if other_xdo.is_empty() && !known_xdo.is_empty() {
        (
            known_xdo,
            "Dictation's own paste for the user + its stand-in test; moves to the library's key helper in its 2b (wave 2)".into(),
            n,
        )
    } else {
        (other_xdo, String::new(), n)
    }
}

fn kill_by_name_check(ctx: &ShellContext) -> (Vec<String>, String) {
    let mut bad = Vec::new();
    let mut listed = Vec::new();
    let mut n = 0usize;
    let mut repos = Vec::new();
    if let Ok(rd) = fs::read_dir(&ctx.root) {
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let p = e.path();
            if p.join(".git").is_dir()
                && !p.symlink_metadata().map(|m| m.file_type().is_symlink()).unwrap_or(true)
            {
                repos.push(e.file_name().to_string_lossy().into_owned());
            }
        }
    }
    let w1 = format!("p{}", "kill");
    let w2 = format!("kill{}", "all");
    let rx_sh = Regex::new(&format!(
        r#"(?:^|[;&|({{'"]|\b(?:then|do|else|sudo|exec)\s)\s*(?:\S*/)?({}|{})(?=\s)"#,
        w1, w2
    ))
    .unwrap();
    let rx_py_elem = Regex::new(&format!(
        r#"[\[(,]\s*["'](?:\S*/)?({}|{})["']\s*,"#,
        w1, w2
    ))
    .unwrap();

    for d in &repos {
        let repo = ctx.root.join(d);
        for rel in code_files(&repo) {
            n += 1;
            let full = repo.join(&rel);
            let Ok(text) = fs::read_to_string(&full) else {
                continue;
            };
            if !text.contains(&w1) && !text.contains(&w2) {
                continue;
            }
            let raw_lines: Vec<&str> = text.lines().collect();
            let py = is_py_file(&rel, &full);
            let code_lines: Vec<String> = if py {
                strip_py_comments_and_docstrings(&text)
            } else {
                raw_lines.iter().map(|s| (*s).to_string()).collect()
            };
            for (idx, line) in code_lines.iter().enumerate() {
                let t = line.trim_start();
                if t.is_empty() || t.starts_with('#') || t.starts_with("echo ") || t.starts_with("printf ") {
                    continue;
                }
                let matched = if py {
                    rx_py_elem.find(line).or_else(|| {
                        // Shell command inside a quoted string, e.g. "pkill -f foo"
                        if line.contains(&format!("\"{} ", w1))
                            || line.contains(&format!("'{} ", w1))
                            || line.contains(&format!("\"{} ", w2))
                            || line.contains(&format!("'{} ", w2))
                        {
                            rx_sh.find(&format!("{} ", line))
                        } else {
                            None
                        }
                    })
                } else {
                    let code = line.split('#').next().unwrap_or("");
                    rx_sh.find(&format!("{} ", code))
                };
                if let Some((s, e)) = matched {
                    let seg = if e <= line.len() { &line[s..e] } else { line.as_str() };
                    let word = if seg.contains(&w2) { w2.as_str() } else { w1.as_str() };
                    let cur_raw = raw_lines.get(idx).copied().unwrap_or("");
                    let prev_raw = if idx > 0 { raw_lines[idx - 1] } else { "" };
                    let reviewed = cur_raw.contains("kill-by-name: reviewed")
                        || prev_raw.contains("kill-by-name: reviewed");
                    if reviewed {
                        listed.push(format!("{}/{}:{} ({}: reviewed)", d, rel, idx + 1, word));
                    } else {
                        bad.push(format!("{}/{}:{} ({})", d, rel, idx + 1, word));
                    }
                }
            }
        }
    }
    let exc = format!(
        "{} listed exception{}{}",
        listed.len(),
        if listed.len() == 1 { "" } else { "s" },
        if listed.is_empty() {
            String::new()
        } else {
            format!(": {}", listed.join(", "))
        }
    );
    if !bad.is_empty() && !listed.is_empty() {
        bad.push(format!("listed exceptions, not counted: {}", listed.join(", ")));
    }
    (
        bad,
        format!("{} code files in {} repos, {}", n, repos.len(), exc),
    )
}

fn kill_guard_check(ctx: &ShellContext) -> Vec<String> {
    let mut bad = Vec::new();
    let w1 = format!("p{}", "kill");
    let w2 = format!("kill{}", "all");
    let guard = ctx.home.join(".local/bin").join(&w1);
    let guard_real = fs::canonicalize(&guard).unwrap_or_else(|_| guard.clone());
    for name in [&w1, &w2] {
        let mine = ctx.home.join(".local/bin").join(name);
        let first = which_in_path(name, None);
        if !is_executable_file(&mine) {
            bad.push(format!("{} is missing or not executable", ctx.tilde(&mine)));
        } else if fs::canonicalize(&mine).unwrap_or_else(|_| mine.clone()) != guard_real {
            bad.push(format!("{} is not the guard", ctx.tilde(&mine)));
        } else if first
            .as_ref()
            .map(|f| {
                fs::canonicalize(f).unwrap_or_else(|_| f.clone()) != guard_real
                    || f.parent() != mine.parent()
            })
            .unwrap_or(true)
        {
            bad.push(format!(
                "`{}` in PATH is {:?}, not the guard",
                name,
                first.map(|p| p.to_string_lossy().into_owned())
            ));
        } else {
            let tmp = env::temp_dir().join(format!("nfua-sh-guard-{}", std::process::id()));
            let _ = fs::create_dir_all(&tmp);
            let mut env_m = ctx.clean_env(&[]);
            env_m.insert("KILL_GUARD_REAL".into(), "/bin/true".into());
            env_m.insert("HOME".into(), tmp.to_string_lossy().into_owned());
            env_m.insert("KILL_BY_NAME_REAL".into(), String::new());
            for p in &ctx.agent_prefixes {
                let k = if p.ends_with('_') {
                    format!("{}1", p)
                } else {
                    format!("{}CODE", p)
                };
                env_m.insert(k, "1".into());
            }
            let (rc, _, _) = run_cmd(
                &[
                    mine.to_string_lossy().into_owned(),
                    "-9".into(),
                    "-f".into(),
                    "^xfce4-session".into(),
                ],
                5.0,
                Some(&env_m),
                None,
            );
            let _ = fs::remove_dir_all(&tmp);
            if rc != Some(3) {
                bad.push(format!(
                    "{} did not refuse a session-critical name (exit {:?}, not 3)",
                    name, rc
                ));
            }
        }
    }
    bad
}

fn qfiledialog_findings(ctx: &ShellContext) -> (Vec<String>, usize) {
    let rx = Regex::new(r"\bQFileDialog\s*\.\s*get\w*\s*\(|\bQFileDialog\s*\(").unwrap();
    let mut found = Vec::new();
    let mut n = 0usize;
    let exempt: BTreeSet<String> = [
        "nfua-filedialog".to_string(),
        ctx.folder_name("nfua-filedialog", None),
        "mpv-tester".to_string(),
    ]
    .into_iter()
    .collect();
    let dirs: BTreeSet<&str> = ctx.apps.iter().map(|a| a.dir.as_str()).collect();
    for d in dirs {
        if exempt.contains(d) {
            continue;
        }
        let repo = ctx.root.join(d);
        if !repo.is_dir() {
            continue;
        }
        for rel in code_files(&repo) {
            if !rel.ends_with(".py")
                || rel.starts_with("tests/")
                || rel.contains("/tests/")
                || rel.ends_with("nfua_common/qt/filedialog.py")
            {
                continue;
            }
            n += 1;
            let Ok(text) = fs::read_to_string(repo.join(&rel)) else {
                continue;
            };
            if !text.contains("QFileDialog") {
                continue;
            }
            let raw_lines: Vec<&str> = text.lines().collect();
            for (idx, code) in strip_py_comments_and_docstrings(&text).iter().enumerate() {
                let raw_line = raw_lines.get(idx).copied().unwrap_or("");
                if raw_line.contains("filedialog: exempt") {
                    continue;
                }
                if rx.is_match(code) {
                    found.push(format!(
                        "{}/{}:{}: {}",
                        d,
                        rel,
                        idx + 1,
                        raw_line.trim().chars().take(120).collect::<String>()
                    ));
                }
            }
        }
    }
    (found, n)
}

fn has_qt_import(lines: &[String]) -> bool {
    for line in lines {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("import ") {
            for mod_name in rest.split(',') {
                let first = mod_name.trim().split('.').next().unwrap_or("");
                let first = first.split_whitespace().next().unwrap_or("");
                if matches!(first, "PyQt5" | "PyQt6" | "PySide2" | "PySide6")
                    || mod_name.trim().starts_with("nfua_common.qt")
                {
                    return true;
                }
            }
        } else if let Some(rest) = t.strip_prefix("from ") {
            if let Some((mod_part, names_part)) = rest.split_once(" import ") {
                let mod_part = mod_part.trim();
                let top = mod_part.split('.').next().unwrap_or("");
                if matches!(top, "PyQt5" | "PyQt6" | "PySide2" | "PySide6")
                    || mod_part == "nfua_common.qt"
                    || mod_part.starts_with("nfua_common.qt.")
                    || (mod_part == "nfua_common"
                        && names_part
                            .split(',')
                            .any(|n| n.split_whitespace().next() == Some("qt")))
                {
                    return true;
                }
            }
        }
    }
    false
}

fn qt_exit_check(ctx: &ShellContext) -> (Vec<String>, String, String) {
    let mut by_repo: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut total_files = 0usize;
    let mut hit_count = 0usize;
    let dirs: BTreeSet<&str> = ctx.apps.iter().map(|a| a.dir.as_str()).collect();
    for d in dirs {
        let repo = ctx.root.join(d);
        if !repo.is_dir() {
            continue;
        }
        for rel in code_files(&repo) {
            if !rel.ends_with(".py") || !(rel.starts_with("tests/") || rel.contains("/tests/")) {
                continue;
            }
            let Ok(text) = fs::read_to_string(repo.join(&rel)) else {
                continue;
            };
            if !text.contains("PyQt") && !text.contains("PySide") && !text.contains("qt") {
                continue;
            }
            let code_lines = strip_py_comments_and_docstrings(&text);
            if !has_qt_import(&code_lines) {
                continue;
            }
            total_files += 1;
            if text.contains("qt_exit(")
                || text.contains("leave.leave(")
                || text.contains("leave.shutdown(")
                || text.contains("qt.leave")
                || text.contains("os._exit(")
            {
                continue;
            }
            if let Some((idx, last_line)) = code_lines
                .iter()
                .enumerate()
                .rev()
                .find(|(_, l)| !l.trim().is_empty())
            {
                if last_line.trim().starts_with("sys.exit(") {
                    hit_count += 1;
                    by_repo
                        .entry(d.to_string())
                        .or_default()
                        .push(format!("{}:{}", rel, idx + 1));
                }
            }
        }
    }
    let bad: Vec<String> = by_repo
        .iter()
        .map(|(d, v)| format!("{} ({}): {}", d, v.len(), v.join(", ")))
        .collect();
    let known = if hit_count > 0 {
        format!(
            "report only: {} file{} in {} repo{} end in a bare sys.exit; end them with testing.qt_exit(t) (nfua_common.testing)",
            hit_count,
            if hit_count == 1 { "" } else { "s" },
            by_repo.len(),
            if by_repo.len() == 1 { "" } else { "s" }
        )
    } else {
        String::new()
    };
    (
        bad,
        format!("{} Qt test files, each ends through qt_exit / leave", total_files),
        known,
    )
}

pub fn sudo_change_findings(
    _ctx: &ShellContext,
    apps: &[&AppSpec],
    tree_map: Option<&BTreeMap<String, PathBuf>>,
) -> (Vec<String>, Vec<String>, usize, usize) {
    let mut bad = Vec::new();
    let mut listed = Vec::new();
    let mut probes = 0usize;
    let mut n = 0usize;
    let mut seen = BTreeSet::new();

    for a in apps {
        if !seen.insert(a.dir.clone()) {
            continue;
        }
        let repo = tree_map
            .and_then(|m| m.get(&a.dir))
            .cloned()
            .unwrap_or_else(|| a.path.clone());
        if !repo.is_dir() {
            continue;
        }
        let mut files = code_files(&repo);
        if let Ok(tr) = licences::tracked_files(&repo) {
            for f in tr {
                if CPP_SRC_EXTS.iter().any(|e| f.ends_with(e)) && !files.contains(&f) {
                    files.push(f);
                }
            }
        }
        for rel in files {
            if is_sudo_exempt_scope(&a.dir, &rel) {
                continue;
            }
            n += 1;
            let p = repo.join(&rel);
            let Ok(text) = fs::read_to_string(&p) else {
                continue;
            };
            if !text.contains("sudo") || !text.contains("-n") {
                continue;
            }
            let raw_lines: Vec<&str> = text.lines().collect();
            let py = is_py_file(&rel, &p);
            let is_c = CPP_SRC_EXTS.iter().any(|e| rel.ends_with(e));
            let scan_lines: Vec<String> = if py {
                strip_py_comments_and_docstrings(&text)
            } else {
                raw_lines.iter().map(|s| (*s).to_string()).collect()
            };
            for (idx, line) in scan_lines.iter().enumerate() {
                let t = line.trim_start();
                if t.is_empty() || t.starts_with('#') || t.starts_with("//") || t.starts_with('*') {
                    continue;
                }
                let prev_code = if idx > 0 { scan_lines[idx - 1].trim_end() } else { "" };
                let is_str_continuation = py
                    && (t.starts_with('"') || t.starts_with('\''))
                    && (prev_code.ends_with('"') || prev_code.ends_with('\''));
                if is_str_continuation {
                    continue;
                }
                if let Some((prog, verb)) = detect_sudo_n_line(line, py, is_c) {
                    if is_sudo_read_only(prog.as_deref(), verb.as_deref()) {
                        probes += 1;
                        continue;
                    }
                    let cur_raw = raw_lines.get(idx).copied().unwrap_or("");
                    let prev_raw = if idx > 0 { raw_lines[idx - 1] } else { "" };
                    let has_mark = cur_raw.contains("sudo: read-only") || prev_raw.contains("sudo: read-only");
                    let is_listed = a.dir == "nfua-settings" && rel == "storage.py" && cur_raw.contains("exe");
                    let what = match (&prog, &verb) {
                        (None, _) => "sudo -n <a program from a variable>".to_string(),
                        (Some(pr), Some(vb)) => format!("sudo -n {} {}", pr, vb),
                        (Some(pr), None) => format!("sudo -n {}", pr),
                    };
                    let where_s = format!("{}/{}:{} ({})", a.dir, rel, idx + 1, what);
                    if has_mark || is_listed {
                        listed.push(format!("{}: reviewed", where_s));
                    } else {
                        bad.push(where_s);
                    }
                }
            }
        }
    }
    (bad, listed, probes, n)
}

fn is_sudo_exempt_scope(folder: &str, rel: &str) -> bool {
    let parts: Vec<&str> = rel.split('/').collect();
    let base = *parts.last().unwrap_or(&"");
    parts[..parts.len() - 1]
        .iter()
        .any(|&p| p == "tests" || p == "test" || p == "libexec")
        || base.starts_with("test_")
        || base.ends_with("_test.py")
        || rel.starts_with("tools/test-sudo/")
        || base.starts_with("install")
        || matches!(base, "setup.py" | "build.sh" | "stage.sh" | "Makefile")
        || parts.iter().any(|p| p.contains("helper"))
        || (folder == "nfua-iso" && rel.starts_with("config/"))
}

fn detect_sudo_n_line(line: &str, is_py: bool, is_c: bool) -> Option<(Option<String>, Option<String>)> {
    // Match list-style ["sudo", "-n", "prog", "verb"] (Python or C/C++)
    if let Some(pos) = line.find("\"sudo\"").or_else(|| line.find("'sudo'")) {
        let after = &line[pos + 6..];
        let npos = after
            .find("\"-n\"")
            .or_else(|| after.find("'-n'"))
            .or_else(|| after.find("\"--non-interactive\""));
        if let Some(np) = npos {
            let rest = &after[np + 4..];
            let lits = extract_quoted_literals(rest);
            let non_flag: Vec<&String> = lits.iter().filter(|s| !s.starts_with('-')).collect();
            let prog = non_flag
                .first()
                .filter(|s| s.as_str() != "env")
                .map(|s| Path::new(s).file_name().and_then(|x| x.to_str()).unwrap_or(s).to_string());
            let verb = non_flag.get(1).map(|s| (*s).clone());
            return Some((prog, verb));
        }
    }
    if is_c {
        return None;
    }
    if is_py {
        // Only match `sudo -n prog` when it starts a quoted command string (not inside English prose messages).
        for q in ["\"sudo -n ", "'sudo -n "] {
            if let Some(pos) = line.find(q) {
                let rest = &line[pos + q.len()..];
                let words: Vec<&str> = rest
                    .split_whitespace()
                    .filter(|w| !w.starts_with('-'))
                    .take(2)
                    .collect();
                if let Some(&w0) = words.first() {
                    let clean0 = w0.trim_matches(['"', '\'', ';', ')']);
                    if clean0.is_empty() || clean0.starts_with('<') || clean0.starts_with('%') {
                        return None;
                    }
                    let prog = if clean0.starts_with('$') || clean0.starts_with('{') {
                        None
                    } else {
                        Some(
                            Path::new(clean0)
                                .file_name()
                                .and_then(|x| x.to_str())
                                .unwrap_or(clean0)
                                .to_string(),
                        )
                    };
                    let verb = words.get(1).and_then(|w| {
                        let c = w.trim_matches(['"', '\'', ';', ')']);
                        if c.is_empty() || c.starts_with('$') || c.starts_with('{') {
                            None
                        } else {
                            Some(c.to_string())
                        }
                    });
                    return Some((prog, verb));
                }
            }
        }
        return None;
    }
    // Shell script line
    if line.trim_start().starts_with("echo ") || line.trim_start().starts_with("printf ") {
        return None;
    }
    if let Some(pos) = line.find("sudo -n ") {
        let rest = &line[pos + 8..];
        let words: Vec<&str> = rest
            .split_whitespace()
            .filter(|w| !w.starts_with('-'))
            .take(2)
            .collect();
        if let Some(&w0) = words.first() {
            let clean0 = w0.trim_matches(['"', '\'', ';', ')']);
            if clean0.starts_with('<') || clean0.starts_with('%') {
                return None;
            }
            let prog = if clean0.starts_with('$') {
                None
            } else {
                Some(
                    Path::new(clean0)
                        .file_name()
                        .and_then(|x| x.to_str())
                        .unwrap_or(clean0)
                        .to_string(),
                )
            };
            let verb = words.get(1).and_then(|w| {
                let c = w.trim_matches(['"', '\'', ';', ')']);
                if c.is_empty() || c.starts_with('$') {
                    None
                } else {
                    Some(c.to_string())
                }
            });
            return Some((prog, verb));
        }
    }
    None
}

fn extract_quoted_literals(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '"' {
            let mut cur = String::new();
            for ch in chars.by_ref() {
                if ch == '"' {
                    break;
                }
                cur.push(ch);
            }
            out.push(cur);
        }
    }
    out
}

fn is_sudo_read_only(prog: Option<&str>, verb: Option<&str>) -> bool {
    let Some(p) = prog else { return false };
    if SUDO_READ_ONLY.contains(&p) {
        return true;
    }
    matches!(
        (p, verb),
        (
            "systemctl",
            Some(
                "status"
                    | "show"
                    | "is-active"
                    | "is-enabled"
                    | "is-failed"
                    | "list-units"
                    | "list-unit-files"
                    | "list-timers"
                    | "cat",
            ),
        ) | (
            "localectl",
            Some("status" | "list-locales" | "list-keymaps" | "list-x11-keymap-layouts")
        ) | ("timedatectl", Some("status" | "show"))
            | ("loginctl", Some("show-session" | "show-user" | "list-sessions"))
            | ("ufw", Some("status"))
            | ("nft", Some("list"))
    )
}

fn library_state_check(ctx: &ShellContext, installed: bool) -> DoctorCheck {
    let check_name = "the shared library folder is committed and every module of it imports";
    let Some(lib) = ctx.apps.iter().find(|a| a.kind == "library") else {
        return DoctorCheck {
            check: check_name.into(),
            ok: true,
            unknown: false,
            known: String::new(),
            found: 0,
            detail: "no library entry in apps.toml".into(),
            note: None,
            skipped: None,
        };
    };
    let mut repo = lib.path.clone();
    let mut env_m = ctx.clean_env(&[
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "SESSION_MANAGER",
        "QT_SCREEN_SCALE_FACTORS",
        "NFUA_COMMON",
    ]);
    env_m.insert("QT_QPA_PLATFORM".into(), "offscreen".into());
    env_m.insert("PYTHONDONTWRITEBYTECODE".into(), "1".into());
    env_m.insert("GIT_OPTIONAL_LOCKS".into(), "0".into());

    if !repo.join("nfua_common/__init__.py").is_file() {
        if let Some(inst) = crate::env_paths::installed_library_dir() {
            if let Some(p) = inst.parent() {
                repo = p.to_path_buf();
            }
        } else {
            return DoctorCheck {
                check: check_name.into(),
                ok: true,
                unknown: false,
                known: String::new(),
                found: 0,
                detail: "Pure-Rust mode: native nfua-common-rs".into(),
                note: None,
                skipped: None,
            };
        }
    }

    let mut dirty = Vec::new();
    let mut commit = "installed".to_string();
    let mut err_str = String::new();
    if !installed {
        let (rc, out, _) = run_cmd(
            &[
                "git".into(),
                "-C".into(),
                repo.to_string_lossy().into_owned(),
                "status".into(),
                "--short".into(),
                "--".into(),
                "nfua_common/".into(),
            ],
            10.0,
            Some(&env_m),
            None,
        );
        if rc == Some(0) {
            dirty = out
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| l.get(3..).unwrap_or(l).trim().to_string())
                .collect();
        } else {
            err_str = format!("git status of {} failed", repo.display());
        }
        let (rc2, out2, _) = run_cmd(
            &[
                "git".into(),
                "-C".into(),
                repo.to_string_lossy().into_owned(),
                "rev-parse".into(),
                "--short".into(),
                "HEAD".into(),
            ],
            10.0,
            Some(&env_m),
            None,
        );
        commit = if rc2 == Some(0) {
            out2.trim().to_string()
        } else {
            "unknown".into()
        };
    }

    let probe = r#"
import importlib, json, os, pkgutil, sys, time
root, name = sys.argv[1], sys.argv[2]
sys.path.insert(0, root)
out = {"version": None, "failed": {}, "skipped": [], "imported": 0}
t0 = time.monotonic()
try:
    pkg = importlib.import_module(name)
    out["version"] = getattr(pkg, "__version__", None)
    names = [m.name for m in pkgutil.walk_packages(pkg.__path__, name + ".", onerror=lambda n: None)]
except BaseException as e:
    out["failed"][name] = "%s: %s" % (type(e).__name__, e)
    names = []
for n in names:
    try:
        importlib.import_module(n)
        out["imported"] += 1
    except BaseException as e:
        text = "%s: %s" % (type(e).__name__, e)
        if isinstance(e, ImportError) and getattr(e, "name", None) in ("gi", "PyQt6", "PyQt5", "PySide6"):
            out["skipped"].append(n + " (binding missing)")
        elif isinstance(e, SystemExit):
            out["skipped"].append(n + " (a script, exits on import: %s)" % str(e)[:60])
        else:
            out["failed"][n] = text[:200]
out["seconds"] = time.monotonic() - t0
print("\n@@" + json.dumps(out))
"#;
    let (_rc, out, err) = run_cmd(
        &[
            "/usr/bin/python3".into(),
            "-c".into(),
            probe.into(),
            repo.to_string_lossy().into_owned(),
            "nfua_common".into(),
        ],
        30.0,
        Some(&env_m),
        Some(Path::new("/")),
    );
    let mut version: Option<String> = None;
    let mut imported = 0u64;
    let mut seconds = 0.0f64;
    let mut failed: BTreeMap<String, String> = BTreeMap::new();
    let mut skipped: Vec<String> = Vec::new();
    if let Some(line) = out.lines().find(|l| l.starts_with("@@")) {
        if let Ok(got) = serde_json::from_str::<JsonValue>(&line[2..]) {
            version = got.get("version").and_then(JsonValue::as_str).map(String::from);
            imported = got.get("imported").and_then(JsonValue::as_u64).unwrap_or(0);
            seconds = got.get("seconds").and_then(JsonValue::as_f64).unwrap_or(0.0);
            if let Some(f) = got.get("failed").and_then(JsonValue::as_object) {
                for (k, v) in f {
                    failed.insert(k.clone(), v.as_str().unwrap_or("").to_string());
                }
            }
            if let Some(sk) = got.get("skipped").and_then(JsonValue::as_array) {
                skipped = sk.iter().filter_map(|v| v.as_str().map(String::from)).collect();
            }
        }
    } else {
        err_str = format!(
            "the import probe of nfua_common did not finish: {}",
            err.chars().rev().take(200).collect::<String>().chars().rev().collect::<String>()
        );
    }
    if seconds > 3.0 {
        failed.insert(
            "(all)".into(),
            format!("importing every module took {:.1} s (limit 3 s)", seconds),
        );
    }

    let mut bad = Vec::new();
    if !dirty.is_empty() {
        let shown: Vec<&str> = dirty.iter().take(8).map(String::as_str).collect();
        let more = if dirty.len() > 8 {
            format!(" … {} more", dirty.len() - 8)
        } else {
            String::new()
        };
        bad.push(format!(
            "uncommitted changes in the package that running apps import: {}{}",
            shown.join(", "),
            more
        ));
    }
    for (m, e) in &failed {
        bad.push(format!("{} does not import: {}", m, e));
    }
    if !err_str.is_empty() {
        bad.push(err_str);
    }
    let unknown = version.is_none() && bad.is_empty();
    let ver_s = version.as_deref().unwrap_or("None");
    let detail = if bad.is_empty() {
        format!(
            "nfua_common {} at commit {}: {} modules import in {:.1} s{}",
            ver_s,
            commit,
            imported,
            seconds,
            if skipped.is_empty() {
                String::new()
            } else {
                format!("; {} skipped: {}", skipped.len(), skipped.join(", "))
            }
        )
    } else {
        format!(
            "{}; apps would get: version {}, commit {}{} ({} modules import in {:.1} s, {} fail, {} skipped)",
            bad.join("; "),
            ver_s,
            commit,
            if dirty.is_empty() { "" } else { " + uncommitted changes" },
            imported,
            seconds,
            failed.len(),
            skipped.len()
        )
    };
    DoctorCheck {
        check: check_name.into(),
        ok: bad.is_empty() && !unknown,
        unknown,
        known: String::new(),
        found: bad.len(),
        detail,
        note: None,
        skipped: None,
    }
}
