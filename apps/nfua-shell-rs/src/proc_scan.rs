//! Native Linux `/proc` process scanner, display detection (`zbus` logind +
//! `loginctl` fallback), session environment discovery, and context-switch
//! sampling for `--status`, `--restart`, `--doctor`, and `--test`.

use crate::env_paths::{is_interpreter, run_cmd, AppSpec, ProcSpec, ShellContext};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use zbus::blocking::Connection;

#[derive(Debug, Clone)]
pub struct ProcEntry {
    pub pid: i32,
    pub ppid: i32,
    pub name: String,
    pub files: BTreeSet<PathBuf>,
    pub argv: Vec<String>,
    /// Name of the native program or of the applet a multi-call binary runs as.
    pub applet: Option<String>,
    pub rss: u64,
    pub started: f64,
}

const MULTI_CALL: &str = "nfua-shell-bin";

/// Which of our native programs `exe` (as in `/proc/<pid>/exe`) runs as. All applets share one file,
/// so only the command line tells them apart.
pub fn applet_of(exe: &Path, argv: &[String]) -> Option<String> {
    let base = |s: &str| s.rsplit('/').next().unwrap_or(s).to_string();
    let exe = base(exe.to_str()?.trim_end_matches(" (deleted)"));
    // Programs that guard their memory (password prompts) hide the link; their own name has to do.
    let name = if exe == MULTI_CALL || exe.is_empty() {
        let first = base(argv.first()?);
        if first == MULTI_CALL { base(argv.get(1)?) } else { first }
    } else {
        exe
    };
    let name = name.strip_suffix("-rs").unwrap_or(&name);
    name.starts_with("nfua-").then(|| name.to_string())
}

/// Native programs that took over the process `spec` describes by its old script, and whether they
/// still take its arguments.
fn applets_for(app: &AppSpec, spec: &ProcSpec) -> Vec<(String, bool)> {
    let mut own: Vec<(String, bool)> = match (app.new_dir.as_str(), spec.role.as_str()) {
        ("nfua-search", "main") => vec![("nfua-search-daemon".into(), false)],
        ("nfua-search", "flyout") => vec![("nfua-search-ui".into(), false)],
        ("nfua-power", "main") => vec![("nfua-powerd".into(), false)],
        ("nfua-eventviewer", "main") if spec.script.ends_with("watcher.py") => vec![("nfua-evtwatch".into(), false)],
        ("nfua-games", "steam watcher") => vec![("nfua-steamwatch".into(), false)],
        ("nfua-network", "main") if spec.args.iter().any(|a| a == "--agent") => {
            vec![("nfua-network-agent".into(), false)]
        }
        _ => Vec::new(),
    };
    let file = Path::new(&spec.script).file_name().and_then(|f| f.to_str()).unwrap_or("");
    let stem = file.strip_suffix(".py").unwrap_or(file).replace('_', "-");
    own.push((
        match stem.as_str() {
            "run" => app.new_dir.clone(),
            s if s.starts_with("nfua-") => s.to_string(),
            s => format!("nfua-{s}"),
        },
        true,
    ));
    own
}

/// A command that asks a running copy something and is gone at once.
fn is_query(argv: &[String]) -> bool {
    argv.iter().skip(1).any(|a| {
        matches!(a.as_str(), "--status" | "--get" | "--set" | "--keys" | "--version" | "--help" | "--quit")
    })
}

/// Whether process `p` is the one `spec` of `app` describes. `scripts`: the resolved program files.
pub fn is_proc_of(p: &ProcEntry, app: &AppSpec, spec: &ProcSpec, scripts: &BTreeSet<PathBuf>) -> bool {
    let has_args = || spec.args.iter().all(|a| p.argv.contains(a));
    match &p.applet {
        // Never by file: that one is the same for every applet.
        Some(name) => {
            !is_query(&p.argv)
                && applets_for(app, spec).iter().any(|(n, args)| n == name && (!args || has_args()))
        }
        None => scripts.iter().any(|w| p.files.contains(w)) && has_args(),
    }
}

#[derive(Debug, Clone)]
pub struct LiveProc {
    pub pid: i32,
    pub role: String,
    pub rss: u64,
    pub started: f64,
    pub files: BTreeSet<PathBuf>,
    pub env_known: bool,
    /// See [`ProcEntry::applet`].
    pub applet: Option<String>,
}

#[derive(Debug, Clone)]
pub struct XServerInfo {
    pub pid: i32,
    pub name: String,
    pub display: u32,
    pub argv: String,
}

fn boot_time_and_ticks() -> (f64, f64) {
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    let tps = if ticks > 0 { ticks as f64 } else { 100.0 };
    let btime = fs::read_to_string("/proc/stat")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("btime ")?.trim().parse::<f64>().ok())
        })
        .unwrap_or(0.0);
    (btime, tps)
}

pub fn current_uid() -> u32 {
    unsafe { libc::getuid() }
}

pub fn pid_exists(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    Path::new(&format!("/proc/{}", pid)).exists()
}

pub fn proc_env(pid: i32) -> Option<BTreeMap<String, String>> {
    let raw = fs::read(format!("/proc/{}/environ", pid)).ok()?;
    let mut env = BTreeMap::new();
    for kv in raw.split(|&b| b == 0) {
        if let Some(eq) = kv.iter().position(|&b| b == b'=') {
            let k = String::from_utf8_lossy(&kv[..eq]).into_owned();
            let v = String::from_utf8_lossy(&kv[eq + 1..]).into_owned();
            env.insert(k, v);
        }
    }
    Some(env)
}

pub fn cgroup_unit(pid: i32) -> String {
    let Ok(text) = fs::read_to_string(format!("/proc/{}/cgroup", pid)) else {
        return String::new();
    };
    text.trim()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_string()
}

fn parse_proc_stat(pid: i32, btime: f64, tps: f64) -> Option<(String, i32, f64)> {
    let text = fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
    let lp = text.find('(')?;
    let rp = text.rfind(')')?;
    if rp < lp {
        return None;
    }
    let name = text[lp + 1..rp].to_string();
    let fields: Vec<&str> = text[rp + 1..].split_whitespace().collect();
    // fields[0] = state, fields[1] = ppid, fields[19] = starttime
    let ppid = fields.get(1)?.parse::<i32>().ok()?;
    let start_ticks = fields.get(19)?.parse::<f64>().ok()?;
    let started = btime + (start_ticks / tps);
    Some((name, ppid, started))
}

fn parse_proc_status_uid_rss(pid: i32) -> Option<(u32, u64)> {
    let text = fs::read_to_string(format!("/proc/{}/status", pid)).ok()?;
    let mut real_uid = None;
    let mut rss_kb = 0u64;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            real_uid = rest.split_whitespace().next().and_then(|w| w.parse::<u32>().ok());
        } else if let Some(rest) = line.strip_prefix("VmRSS:") {
            rss_kb = rest
                .split_whitespace()
                .next()
                .and_then(|w| w.parse::<u64>().ok())
                .unwrap_or(0);
        }
    }
    Some((real_uid?, rss_kb * 1024))
}

fn parse_cmdline(pid: i32) -> Option<Vec<String>> {
    let raw = fs::read(format!("/proc/{}/cmdline", pid)).ok()?;
    if raw.is_empty() {
        return None;
    }
    let mut args: Vec<String> = raw
        .split(|&b| b == 0)
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    while args.last().map(|s| s.is_empty()).unwrap_or(false) {
        args.pop();
    }
    if args.is_empty() {
        None
    } else {
        Some(args)
    }
}

/// Scan every process owned by the current user (matching Python `scan()`).
pub fn scan() -> Vec<ProcEntry> {
    let uid = current_uid();
    let me = std::process::id() as i32;
    let (btime, tps) = boot_time_and_ticks();
    let Ok(rd) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let fname = entry.file_name();
        let Some(pid) = fname.to_str().and_then(|s| s.parse::<i32>().ok()) else {
            continue;
        };
        if pid == me {
            continue;
        }
        let Some((real_uid, rss)) = parse_proc_status_uid_rss(pid) else {
            continue;
        };
        if real_uid != uid {
            continue;
        }
        let Some(argv) = parse_cmdline(pid) else {
            continue;
        };
        let Some((name, ppid, started)) = parse_proc_stat(pid, btime, tps) else {
            continue;
        };

        let mut files = BTreeSet::new();
        if Path::new(&argv[0]).is_absolute() {
            files.insert(fs::canonicalize(&argv[0]).unwrap_or_else(|_| PathBuf::from(&argv[0])));
        }
        let base0 = Path::new(&argv[0])
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if is_interpreter(base0) {
            for a in &argv[1..] {
                if a.starts_with('-') {
                    if a == "-c" || a == "-m" {
                        break;
                    }
                    continue;
                }
                if Path::new(a).is_absolute() {
                    files.insert(fs::canonicalize(a).unwrap_or_else(|_| PathBuf::from(a)));
                }
                break;
            }
        }
        let exe = fs::read_link(format!("/proc/{pid}/exe")).unwrap_or_default();
        out.push(ProcEntry {
            applet: applet_of(&exe, &argv),
            pid,
            ppid,
            name,
            files,
            argv,
            rss,
            started,
        });
    }
    out
}

pub fn user_procs_map() -> HashMap<i32, ProcEntry> {
    scan().into_iter().map(|p| (p.pid, p)).collect()
}

pub fn display_key(display: Option<&str>) -> Option<String> {
    let d = display.unwrap_or("");
    if d.is_empty() {
        return Some(String::new());
    }
    let rest = d.strip_prefix("unix:").or_else(|| d.strip_prefix(':'))?;
    let num_part = rest.split('.').next()?;
    if num_part.is_empty() || !num_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if let Some((_, scr)) = rest.split_once('.') {
        if scr.is_empty() || !scr.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    let n: u32 = num_part.parse().ok()?;
    Some(format!(":{}", n))
}

/// Query logind for this user's local X11 desktop session displays via native
/// `zbus` system D-Bus, falling back to `loginctl`.
pub fn logind_displays(keep_displays: &BTreeSet<String>) -> Vec<String> {
    if let Some(ds) = logind_displays_dbus(keep_displays) {
        return ds;
    }
    logind_displays_cli(keep_displays)
}

fn logind_displays_dbus(keep_displays: &BTreeSet<String>) -> Option<Vec<String>> {
    let conn = Connection::system().ok()?;
    let proxy = zbus::blocking::Proxy::new(
        &conn,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .ok()?;
    let sessions: Vec<(String, u32, String, String, zbus::zvariant::OwnedObjectPath)> =
        proxy.call("ListSessions", &()).ok()?;
    let my_uid = current_uid();
    let mut found: Vec<(bool, String)> = Vec::new();
    for (_id, uid, _user, _seat, obj_path) in sessions {
        if uid != my_uid {
            continue;
        }
        let Ok(sp) = zbus::blocking::Proxy::new(
            &conn,
            "org.freedesktop.login1",
            obj_path.as_str(),
            "org.freedesktop.login1.Session",
        ) else {
            continue;
        };
        let s_type: String = sp.get_property("Type").unwrap_or_default();
        let s_class: String = sp.get_property("Class").unwrap_or_default();
        let s_remote: bool = sp.get_property("Remote").unwrap_or(false);
        let s_disp: String = sp.get_property("Display").unwrap_or_default();
        let s_state: String = sp.get_property("State").unwrap_or_default();
        if s_type != "x11" || s_class != "user" || s_remote {
            continue;
        }
        let Some(key) = display_key(Some(&s_disp)) else {
            continue;
        };
        if key.is_empty() {
            continue;
        }
        let num: u32 = key[1..].parse().unwrap_or(999);
        if num >= 100 || keep_displays.contains(&key) {
            continue;
        }
        found.push((s_state != "active", key));
    }
    found.sort();
    let mut out = Vec::new();
    for (_, k) in found {
        if !out.contains(&k) {
            out.push(k);
        }
    }
    Some(out)
}

fn logind_displays_cli(keep_displays: &BTreeSet<String>) -> Vec<String> {
    let uid = current_uid().to_string();
    let (rc, out, _) = run_cmd(
        &[
            "loginctl".into(),
            "--no-pager".into(),
            "show-user".into(),
            uid,
            "-p".into(),
            "Sessions".into(),
            "--value".into(),
        ],
        5.0,
        None,
        None,
    );
    if rc != Some(0) {
        return Vec::new();
    }
    let ids: Vec<String> = out
        .split_whitespace()
        .filter(|s| {
            s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
        .map(String::from)
        .collect();
    if ids.is_empty() {
        return Vec::new();
    }
    let mut argv = vec!["loginctl".into(), "--no-pager".into(), "show-session".into()];
    argv.extend(ids);
    for prop in &["Display", "Type", "Class", "Remote", "State"] {
        argv.push("-p".into());
        argv.push((*prop).into());
    }
    let (rc, out, _) = run_cmd(&argv, 5.0, None, None);
    if rc != Some(0) {
        return Vec::new();
    }
    let mut found: Vec<(bool, String)> = Vec::new();
    for block in out.split("\n\n") {
        let mut props = HashMap::new();
        for line in block.lines() {
            if let Some((k, v)) = line.split_once('=') {
                props.insert(k.trim(), v.trim());
            }
        }
        let Some(key) = display_key(props.get("Display").copied()) else {
            continue;
        };
        if key.is_empty()
            || props.get("Type").copied() != Some("x11")
            || props.get("Class").copied() != Some("user")
            || props.get("Remote").copied() == Some("yes")
        {
            continue;
        }
        let num: u32 = key[1..].parse().unwrap_or(999);
        if num >= 100 || keep_displays.contains(&key) {
            continue;
        }
        found.push((props.get("State").copied() != Some("active"), key));
    }
    found.sort();
    let mut res = Vec::new();
    for (_, k) in found {
        if !res.contains(&k) {
            res.push(k);
        }
    }
    res
}

pub fn real_displays(ctx: &ShellContext) -> Vec<String> {
    let mut ds = logind_displays(&ctx.keep_displays);
    if !ds.iter().any(|d| d == ":0") {
        ds.push(":0".to_string());
    }
    ds
}

pub fn on_real_display(env: &BTreeMap<String, String>, real: &[String]) -> bool {
    match display_key(env.get("DISPLAY").map(String::as_str)) {
        Some(k) if k.is_empty() => true,
        Some(k) => real.iter().any(|r| r == &k),
        None => false,
    }
}

pub fn is_live(pid: i32, ctx: &ShellContext, real: &[String]) -> Option<bool> {
    let env = proc_env(pid)?;
    let home_str = ctx.home.to_string_lossy();
    let same_home = env
        .get("HOME")
        .map(|h| h.as_str() == home_str.as_ref())
        .unwrap_or(true);
    let disp_ok = match env.get("DISPLAY").map(String::as_str) {
        None | Some("") | Some(":0") | Some(":0.0") => true,
        _ => on_real_display(&env, real),
    };
    Some(same_home && disp_ok)
}

pub fn find_procs(
    app: &AppSpec,
    table: &[ProcEntry],
    ctx: &ShellContext,
    real: &[String],
) -> (Vec<LiveProc>, usize) {
    let mut live = Vec::new();
    let mut tests = 0usize;
    for spec in &app.procs {
        let mut wants = BTreeSet::new();
        let main_p = ctx.resolve_path(&spec.script);
        wants.insert(fs::canonicalize(&main_p).unwrap_or(main_p));
        if let Some(pk) = &spec.packaged_script {
            let pkp = ctx.resolve_path(pk);
            if pkp.exists() {
                wants.insert(fs::canonicalize(&pkp).unwrap_or(pkp));
            }
        }
        for p in table {
            if !is_proc_of(p, app, spec, &wants) {
                continue;
            }
            let state = is_live(p.pid, ctx, real);
            if state.is_none() && !pid_exists(p.pid) {
                continue;
            }
            if state == Some(false) {
                tests += 1;
            } else {
                live.push(LiveProc {
                    pid: p.pid,
                    role: spec.role.clone(),
                    rss: p.rss,
                    started: p.started,
                    files: p.files.clone(),
                    env_known: state.is_some(),
                    applet: p.applet.clone(),
                });
            }
        }
    }
    (live, tests)
}

pub fn status_env(ctx: &ShellContext, real: &[String]) -> BTreeMap<String, String> {
    let mut env = ctx.clean_env(&[]);
    if env.get("DISPLAY").map(|s| s.is_empty()).unwrap_or(true) {
        if let Some(first) = real.first() {
            env.insert("DISPLAY".into(), first.clone());
        }
    }
    env
}

pub fn proc_agent_leaks(pid: i32, ctx: &ShellContext) -> Option<Vec<String>> {
    let env = proc_env(pid)?;
    let mut leaks: Vec<String> = env
        .keys()
        .filter(|k| ctx.is_agent_env_key(k))
        .cloned()
        .collect();
    leaks.sort();
    Some(leaks)
}

pub fn is_guarded_non_dumpable(p: &LiveProc, unit: Option<&str>, ctx: &ShellContext) -> bool {
    if p.env_known {
        return false;
    }
    let has_polkit_file = p.files.iter().any(|f| {
        f.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "nfua-polkit-agent" || n == "nfua-polkit-agent-rs")
    });
    let is_polkit = match p.applet.as_deref() {
        Some(name) => name == "nfua-polkit-agent",
        None => has_polkit_file,
    };
    if !is_polkit {
        return false;
    }
    if has_polkit_file || ctx.launcher_path("nfua-polkit-agent").is_some() {
        return true;
    }
    let cu = cgroup_unit(p.pid);
    if unit.is_some() || !cu.is_empty() {
        let table = crate::units::list_units(None);
        let is_act = |name: &str| {
            let clean = name.strip_suffix(".service").unwrap_or(name);
            table.get(clean).is_some_and(|v| v.0 == "active")
        };
        if unit.is_some_and(is_act) || (!cu.is_empty() && is_act(&cu)) {
            return true;
        }
    }
    false
}

pub fn resident_env_leaks(
    apps: &[&AppSpec],
    table: &[ProcEntry],
    ctx: &ShellContext,
    real: &[String],
) -> (Vec<String>, usize) {
    let mut bad = Vec::new();
    let mut n = 0usize;
    for a in apps {
        if a.kind != "resident" {
            continue;
        }
        let (live, _) = find_procs(a, table, ctx, real);
        for p in live {
            n += 1;
            match proc_agent_leaks(p.pid, ctx) {
                None if is_guarded_non_dumpable(&p, a.unit.as_deref(), ctx) => {}
                None => bad.push(format!(
                    "{} ({}, pid {}): cannot read process environment",
                    a.id, p.role, p.pid
                )),
                Some(leaks) if !leaks.is_empty() => bad.push(format!(
                    "{} ({}, pid {}): {}",
                    a.id,
                    p.role,
                    p.pid,
                    leaks.join(", ")
                )),
                _ => {}
            }
        }
    }
    (bad, n)
}

pub fn restart_env_problems(app: &AppSpec, ctx: &ShellContext, real: &[String]) -> Vec<String> {
    let table = scan();
    let (live, _) = find_procs(app, &table, ctx, real);
    let mut probs = Vec::new();
    for p in live {
        match proc_agent_leaks(p.pid, ctx) {
            None if is_guarded_non_dumpable(&p, app.unit.as_deref(), ctx) => {}
            None => probs.push(format!(
                "process {} ({}) environment is unreadable",
                p.pid, p.role
            )),
            Some(leaks) if !leaks.is_empty() => probs.push(format!(
                "process {} ({}) leaked agent-session variable(s): {}",
                p.pid,
                p.role,
                leaks.join(", ")
            )),
            _ => {}
        }
    }
    probs
}

/// Programs whose environment is the session's, best first.
pub const SESSION_PROGRAMS: [&str; 5] = ["nfua-sessiond", "nfua-wm", "xfce4-session", "xfsettingsd", "xfwm4"];

/// Session environment taken from one of [`SESSION_PROGRAMS`] on a real display with the real HOME
/// and zero agent-session markers.
pub fn session_env(ctx: &ShellContext, real: &[String]) -> Option<(BTreeMap<String, String>, String)> {
    let table = scan();
    let home_str = ctx.home.to_string_lossy();
    type EnvScore = (usize, usize, i32);
    let mut best: Option<(EnvScore, BTreeMap<String, String>, String, i32)> = None;
    for p in &table {
        let Some(name_rank) = SESSION_PROGRAMS.iter().position(|&n| n == p.name) else {
            continue;
        };
        let Some(env) = proc_env(p.pid) else {
            continue;
        };
        if env.get("HOME").map(String::as_str) != Some(home_str.as_ref()) {
            continue;
        }
        if env.keys().any(|k| ctx.is_agent_env_key(k)) {
            continue;
        }
        let Some(key) = display_key(env.get("DISPLAY").map(String::as_str)) else {
            continue;
        };
        if key.is_empty() {
            continue;
        }
        let Some(disp_rank) = real.iter().position(|r| r == &key) else {
            continue;
        };
        let rank = (disp_rank, name_rank, p.pid);
        if best.as_ref().map(|b| rank < b.0).unwrap_or(true) {
            best = Some((rank, env, p.name.clone(), p.pid));
        }
    }
    let (_, env, name, pid) = best?;
    let filtered: BTreeMap<String, String> = env
        .into_iter()
        .filter(|(k, _)| ctx.keep_env(k, &[]))
        .collect();
    Some((filtered, format!("{} (pid {})", name, pid)))
}

pub fn switches(pid: i32) -> Option<(u64, u64, Option<u64>)> {
    fn read_vol(path: &str) -> Option<u64> {
        let text = fs::read_to_string(path).ok()?;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("voluntary_ctxt_switches:") {
                return rest.trim().parse::<u64>().ok();
            }
        }
        None
    }
    let main_n = read_vol(&format!("/proc/{}/status", pid))?;
    let mut total = 0u64;
    let mut xcb: Option<u64> = None;
    if let Ok(rd) = fs::read_dir(format!("/proc/{}/task", pid)) {
        for e in rd.flatten() {
            let tid = e.file_name();
            let tid_s = tid.to_string_lossy();
            if let Some(n) = read_vol(&format!("/proc/{}/task/{}/status", pid, tid_s)) {
                total += n;
                if let Ok(comm) = fs::read_to_string(format!("/proc/{}/task/{}/comm", pid, tid_s)) {
                    if comm.trim() == "QXcbEventQueue" {
                        xcb = Some(xcb.unwrap_or(0) + n);
                    }
                }
            }
        }
    }
    Some((main_n, total, xcb))
}

pub fn talks_x(pid: i32) -> Option<bool> {
    let text = fs::read_to_string(format!("/proc/{}/maps", pid)).ok()?;
    Some(text.lines().any(|l| l.contains("/libxcb.so") || l.contains("/libX11.so")))
}

pub fn ancestors(pid: i32) -> Vec<i32> {
    let mut out = Vec::new();
    let mut cur = pid;
    for _ in 0..64 {
        if cur <= 1 {
            break;
        }
        let Ok(text) = fs::read_to_string(format!("/proc/{}/stat", cur)) else {
            break;
        };
        let Some(rp) = text.rfind(')') else { break };
        let Some(ppid) = text[rp + 1..]
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<i32>().ok())
        else {
            break;
        };
        if ppid <= 0 || ppid == cur {
            break;
        }
        out.push(ppid);
        cur = ppid;
    }
    out
}

pub fn user_x_servers() -> Vec<XServerInfo> {
    let table = scan();
    let unix_socks = parse_proc_net_unix();
    let mut out = Vec::new();
    for p in &table {
        if !matches!(p.name.as_str(), "Xvfb" | "Xephyr" | "Xorg") {
            continue;
        }
        let mut disp = p.argv.iter().skip(1).find_map(|a| {
            let rest = a.strip_prefix(':')?;
            if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
                rest.parse::<u32>().ok()
            } else {
                None
            }
        });
        if disp.is_none() {
            disp = find_x_socket_display(p.pid, &unix_socks);
        }
        if let Some(d) = disp {
            out.push(XServerInfo {
                pid: p.pid,
                name: p.name.clone(),
                display: d,
                argv: p.argv.join(" "),
            });
        }
    }
    out
}

fn parse_proc_net_unix() -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(text) = fs::read_to_string("/proc/net/unix") else {
        return map;
    };
    for line in text.lines().skip(1) {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 8 {
            map.insert(parts[6].to_string(), parts[7].to_string());
        }
    }
    map
}

fn find_x_socket_display(pid: i32, unix_socks: &HashMap<String, String>) -> Option<u32> {
    let rd = fs::read_dir(format!("/proc/{}/fd", pid)).ok()?;
    for entry in rd.flatten() {
        let Ok(target) = fs::read_link(entry.path()) else {
            continue;
        };
        let s = target.to_string_lossy();
        if let Some(inode) = s.strip_prefix("socket:[").and_then(|r| r.strip_suffix(']')) {
            if let Some(path) = unix_socks.get(inode) {
                if let Some(num) = path.rsplit("X11-unix/X").next() {
                    if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) {
                        if let Ok(n) = num.parse::<u32>() {
                            return Some(n);
                        }
                    }
                }
            }
        }
    }
    None
}
