//! `--status` implementation: process scanning, own-status JSON queries,
//! Dark/Light theme compliance, dpkg presence, git status, and formatted table
//! or JSON output matching `nfua_shell.py` 1:1.

use crate::env_paths::{run_cmd, AppSpec, ShellContext};
use crate::proc_scan::{cgroup_unit, find_procs, real_displays, scan, status_env, ProcEntry};
use nfua_common_rs::session;
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::Path;
use std::time::{Instant, UNIX_EPOCH};

pub const STATUS_LIMIT: f64 = 1.0;

#[derive(Debug, Clone, Serialize)]
pub struct ProcRow {
    pub pid: i32,
    pub role: String,
    pub rss_mb: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ThemeStatus {
    pub shows: String,
    pub which: Option<String>,
    pub follows: Option<bool>,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AppStatusRow {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub dir: String,
    pub pid: Option<i32>,
    pub rss_mb: Option<f64>,
    pub processes: Vec<ProcRow>,
    pub test_copies: usize,
    pub own_status: Option<String>,
    pub own_status_detail: String,
    pub own_status_data: Option<JsonValue>,
    pub theme: Option<ThemeStatus>,
    pub state: String,
    pub missing_parts: Vec<String>,
    pub started_by: String,
    pub commit: String,
    pub when: String,
    pub dirty: Option<usize>,
}

#[derive(Debug, Clone, Default)]
pub struct OwnTiming {
    pub seconds: f64,
    pub valid_json: bool,
    pub exit: Option<i32>,
    pub data: Option<JsonValue>,
}

pub fn read_json(out: &str) -> Option<JsonValue> {
    let idx = [out.find('{'), out.find('[')]
        .into_iter()
        .flatten()
        .min()?;
    serde_json::from_str(&out[idx..]).ok()
}

pub fn dpkg_packages() -> BTreeSet<String> {
    if let Ok(env_val) = env::var("NFUA_SHELL_DPKG_INSTALLED") {
        return env_val
            .split(|c: char| c.is_whitespace() || c == ',')
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
    }
    let (rc, out, _) = run_cmd(
        &[
            "dpkg-query".into(),
            "-W".into(),
            "-f=${Package}\t${db:Status-Abbrev}\n".into(),
        ],
        10.0,
        None,
        None,
    );
    if rc != Some(0) {
        return BTreeSet::new();
    }
    let mut set = BTreeSet::new();
    for line in out.lines() {
        if let Some((pkg, st)) = line.split_once('\t') {
            if st.starts_with("ii") {
                set.insert(pkg.to_string());
            }
        }
    }
    set
}

pub fn app_in_dpkg(app: &AppSpec, dpkg: &BTreeSet<String>) -> bool {
    let pkg = app
        .packaged
        .package
        .as_deref()
        .unwrap_or(&app.new_dir);
    dpkg.contains(pkg)
}

pub fn app_installed(app: &AppSpec, ctx: &ShellContext, dpkg: &BTreeSet<String>) -> bool {
    if app.path.is_dir() {
        return true;
    }
    if let Some(l) = &app.launcher {
        if ctx.launcher_path(l).is_some() {
            return true;
        }
    }
    if app.autostart.iter().any(|n| ctx.autostart_file(n).is_some()) {
        return true;
    }
    if app.kind == "data" && app_in_dpkg(app, dpkg) {
        return true;
    }
    false
}

pub fn status_cmd<'a>(app: &'a AppSpec, ctx: &ShellContext, _installed: bool) -> Option<&'a [String]> {
    let cmd = app.status.as_deref()?;
    let Some(pk_cmd) = app.packaged.status.as_deref() else {
        return Some(cmd);
    };
    if ctx.installed_system() {
        return Some(pk_cmd);
    }
    let rel: Vec<&String> = cmd
        .iter()
        .filter(|w| !w.starts_with('-') && !w.starts_with('/') && !w.starts_with('~') && w.contains('/'))
        .collect();
    if !rel.is_empty() && !rel.iter().any(|w| ctx.resolve_path(w).exists()) {
        let pk_rel: Vec<&String> = pk_cmd
            .iter()
            .filter(|w| !w.starts_with('-') && !w.starts_with('/') && !w.starts_with('~') && w.contains('/'))
            .collect();
        if pk_rel.is_empty() || pk_rel.iter().any(|w| ctx.resolve_path(w).exists()) {
            return Some(pk_cmd);
        }
    }
    Some(cmd)
}

pub fn own_status(
    app: &AppSpec,
    ctx: &ShellContext,
    st_env: &BTreeMap<String, String>,
    installed: bool,
    timing: Option<&mut OwnTiming>,
) -> (Option<String>, Option<Vec<i32>>, String) {
    let Some(cmd) = status_cmd(app, ctx, installed) else {
        return (None, None, "no status command".to_string());
    };
    let t0 = Instant::now();
    let argv = ctx.argv_of(cmd);
    let (rc, out, err) = run_cmd(&argv, 8.0, Some(st_env), None);
    let elapsed = t0.elapsed().as_secs_f64();
    let kind = app.status_kind.as_str();
    let data = if kind != "exit" { read_json(&out) } else { None };
    if let Some(t) = timing {
        t.seconds = elapsed;
        t.valid_json = data.is_some();
        t.exit = rc;
        t.data = data.clone();
    }
    let combined = format!("{}{}", out, err);
    let text = combined.trim();
    if rc.is_none() {
        return (
            Some("unknown".into()),
            None,
            format!("status command failed: {}", truncate_chars(text, 80)),
        );
    }
    if kind == "exit" {
        return (
            Some(if rc == Some(0) { "up" } else { "down" }.into()),
            None,
            String::new(),
        );
    }
    let Some(data_val) = data else {
        if text.to_ascii_lowercase().contains("not running")
            || (rc == Some(1) && out.trim().is_empty())
        {
            return (Some("down".into()), None, "not running".into());
        }
        return (
            Some("unknown".into()),
            None,
            format!("unreadable answer: {}", truncate_chars(text, 60)),
        );
    };
    if kind == "info" || !data_val.is_object() {
        return (Some("info".into()), None, String::new());
    }
    let obj = data_val.as_object().unwrap();
    if obj.get("running") == Some(&JsonValue::Bool(false)) {
        if let Some(note) = obj.get("note") {
            let ns = json_display(note);
            if !ns.is_empty() {
                return (Some("silent".into()), None, truncate_chars(&ns, 90));
            }
        }
        return (Some("down".into()), None, "not running".into());
    }
    if !obj.contains_key("running") && rc != Some(0) {
        return (
            Some("unknown".into()),
            None,
            format!(
                "exit code {}: {}",
                rc.map(|c| c.to_string()).unwrap_or_else(|| "None".into()),
                truncate_chars(text, 60)
            ),
        );
    }
    let mut pid = obj.get("pid").and_then(JsonValue::as_i64).map(|v| v as i32);
    if pid.is_none() {
        pid = obj
            .get("daemon")
            .and_then(JsonValue::as_object)
            .and_then(|d| d.get("pid"))
            .and_then(JsonValue::as_i64)
            .map(|v| v as i32);
    }
    let pids: Vec<i32> = if let Some(p) = pid {
        if p != 0 { vec![p] } else { Vec::new() }
    } else {
        obj.get("pids")
            .and_then(JsonValue::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_i64().map(|x| x as i32))
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut extra = String::new();
    if let Some(ce) = obj.get("config_error") {
        let s = json_display(ce);
        if !s.is_empty() && !ce.is_null() && ce != &JsonValue::Bool(false) {
            extra = format!("config error: {}", truncate_chars(&s, 60));
        }
    }
    (
        Some("up".into()),
        if pids.is_empty() { None } else { Some(pids) },
        extra,
    )
}

pub fn shell_theme(ctx: &ShellContext) -> (String, String) {
    let tf = ctx.theme_file();
    let chosen = if tf.exists() {
        Some(tf)
    } else {
        ctx.old_theme_file().filter(|p| p.exists())
    };
    let raw = chosen
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<JsonValue>(&s).ok());
    let obj = raw.as_ref().and_then(JsonValue::as_object);
    let apps = if obj.and_then(|o| o.get("apps")).and_then(JsonValue::as_str) == Some("light") {
        "light"
    } else {
        "dark"
    };
    let shell = if obj.and_then(|o| o.get("shell")).and_then(JsonValue::as_str) == Some("light") {
        "light"
    } else {
        "dark"
    };
    (apps.to_string(), shell.to_string())
}

pub fn theme_of(data: Option<&JsonValue>, wanted: (&str, &str)) -> Option<ThemeStatus> {
    let obj = data?.as_object()?;
    let shows = obj.get("theme")?.as_str()?;
    if shows != "dark" && shows != "light" {
        return None;
    }
    let which = obj
        .get("theme_which")
        .and_then(JsonValue::as_str)
        .map(String::from);
    let setting = obj.get("theme_setting").and_then(JsonValue::as_str);
    let pinned = obj
        .get("theme_pinned")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let theme_wanted = obj.get("theme_wanted").and_then(JsonValue::as_str);
    let theme_note = obj.get("theme_note").and_then(JsonValue::as_str);

    let (follows, why) = if let Some(s) = setting.filter(|&s| s == "dark" || s == "light") {
        (Some(false), format!("pinned {}", s))
    } else if pinned && setting != Some("follow") {
        (Some(false), "pinned".to_string())
    } else if !matches!(which.as_deref(), Some("apps") | Some("shell")) {
        (None, "always dark".to_string())
    } else if let Some(tw) = theme_wanted.filter(|&tw| tw != shows) {
        let note = theme_note
            .map(String::from)
            .unwrap_or_else(|| format!("no {} look yet", tw));
        (Some(false), format!("wants {}: {}", tw, note))
    } else {
        let target = if which.as_deref() == Some("apps") {
            wanted.0
        } else {
            wanted.1
        };
        if shows != target {
            (Some(false), format!("file says {}", target))
        } else {
            (Some(true), "follows".to_string())
        }
    };

    let which_str = which
        .as_deref()
        .map(|w| format!(" ({})", w))
        .unwrap_or_default();
    Some(ThemeStatus {
        shows: shows.to_string(),
        which,
        follows,
        text: format!("{}{}, {}", shows, which_str, why),
    })
}

pub fn theme_names(app: &AppSpec) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(t) = &app.theme {
        out.push(t.clone());
    }
    out.extend(app.theme_scaled.iter().cloned());
    out
}

pub fn started_by(app: &AppSpec, main_pid: Option<i32>, ctx: &ShellContext) -> String {
    let mut parts = Vec::new();
    if let Some(u) = &app.unit {
        let (_rc, out, _) = run_cmd(
            &[
                "systemctl".into(),
                "--user".into(),
                "is-enabled".into(),
                u.clone(),
            ],
            5.0,
            None,
            None,
        );
        let st = out.trim();
        let st = if st.is_empty() { "unknown" } else { st };
        parts.push(format!("unit {} ({})", u.trim_end_matches(".service"), st));
    }
    if app.kind == "off" {
        let base = app
            .switched_on_when
            .as_deref()
            .and_then(|s| Path::new(s).file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("");
        parts.push(format!("nothing yet ({} missing)", base));
    } else if !app.autostart.is_empty() {
        let states: BTreeSet<&str> = app
            .autostart
            .iter()
            .map(|n| ctx.autostart_state(n))
            .collect();
        if states.len() == 1 && states.contains("on") {
            parts.push("autostart".to_string());
        } else {
            let bad: Vec<String> = states
                .into_iter()
                .filter(|&s| s != "on")
                .map(|s| s.to_ascii_uppercase())
                .collect();
            parts.push(format!("autostart {}", bad.join("/")));
        }
    }
    if parts.is_empty() {
        let desc = match app.kind.as_str() {
            "ondemand" => "on demand".to_string(),
            "theme" => "xfwm4 theme".to_string(),
            "library" => "imported by the apps".to_string(),
            "data" => "data files".to_string(),
            "off" => {
                let base = app
                    .switched_on_when
                    .as_deref()
                    .and_then(|s| Path::new(s).file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or("");
                format!("nothing yet ({} missing)", base)
            }
            other => other.to_string(),
        };
        parts.push(desc);
    }
    if let Some(pid) = main_pid {
        let unit = cgroup_unit(pid);
        if !unit.is_empty()
            && !unit.starts_with("session-")
            && app.unit.as_deref() != Some(unit.as_str())
            && !unit.contains("@autostart")
        {
            let clean = unit
                .trim_end_matches(".service")
                .trim_end_matches(".scope");
            parts.push(format!("now: {}", clean));
        }
    }
    parts.join(", ")
}

pub fn git_info(folder: &Path) -> (String, String, Option<usize>) {
    if !folder.join(".git").exists() {
        return ("unknown".into(), String::new(), None);
    }
    let dir_s = folder.to_string_lossy().into_owned();
    let mut env = BTreeMap::new();
    for (k, v) in std::env::vars() {
        env.insert(k, v);
    }
    env.insert("GIT_OPTIONAL_LOCKS".into(), "0".into());

    let (_rc, out, _) = run_cmd(
        &[
            "git".into(),
            "-C".into(),
            dir_s.clone(),
            "log".into(),
            "-1".into(),
            "--format=%h\t%cd".into(),
            "--date=format:%m-%d %H:%M".into(),
        ],
        10.0,
        Some(&env),
        None,
    );
    let trimmed = out.trim();
    let (commit, when) = match trimmed.split_once('\t') {
        Some((c, w)) => (if c.is_empty() { "none" } else { c }.to_string(), w.to_string()),
        None => (
            if trimmed.is_empty() { "none" } else { trimmed }.to_string(),
            String::new(),
        ),
    };
    let (rc2, out2, _) = run_cmd(
        &[
            "git".into(),
            "-C".into(),
            dir_s,
            "status".into(),
            "--porcelain".into(),
        ],
        10.0,
        Some(&env),
        None,
    );
    let dirty = if rc2 == Some(0) {
        Some(out2.lines().filter(|l| !l.trim().is_empty()).count())
    } else {
        None
    };
    (commit, when, dirty)
}

#[allow(clippy::too_many_arguments)]
pub fn app_status(
    app: &AppSpec,
    table: &[ProcEntry],
    ctx: &ShellContext,
    real: &[String],
    st_env: &BTreeMap<String, String>,
    dpkg: &BTreeSet<String>,
    wanted_theme: (&str, &str),
    installed: bool,
) -> AppStatusRow {
    let dir_s = app.path.to_string_lossy().into_owned();
    if installed && !app_installed(app, ctx, dpkg) {
        let (commit, when, dirty) = git_info(&app.path);
        return AppStatusRow {
            id: app.id.clone(),
            name: app.name.clone(),
            kind: app.kind.clone(),
            dir: dir_s,
            pid: None,
            rss_mb: None,
            processes: Vec::new(),
            test_copies: 0,
            own_status: None,
            own_status_detail: "not installed".into(),
            own_status_data: None,
            theme: None,
            state: "not installed".into(),
            missing_parts: Vec::new(),
            started_by: "not installed".into(),
            commit,
            when,
            dirty,
        };
    }

    let (live, tests) = find_procs(app, table, ctx, real);
    let main = live
        .iter()
        .filter(|p| p.role == "main")
        .min_by(|a, b| a.started.total_cmp(&b.started));

    let mut said = OwnTiming::default();
    let (mut own, mut own_pid, mut detail) = own_status(app, ctx, st_env, installed, Some(&mut said));
    // The status command of the old program cannot see a native one: ask that itself.
    let native = main.and_then(|m| m.applet.as_deref());
    if let Some(name) = native {
        if matches!(own.as_deref(), Some("down") | Some("unknown") | None) {
            if let Some(bin) = ctx
                .launcher_path(name)
                .or_else(|| app.launcher.as_deref().and_then(|l| ctx.launcher_path(l)))
            {
                let asks = AppSpec {
                    status: Some(vec![bin.to_string_lossy().into_owned(), "--status".into()]),
                    ..app.clone()
                };
                (own, own_pid, detail) = own_status(&asks, ctx, st_env, installed, Some(&mut said));
            }
        }
    }
    if own.as_deref() == Some("silent") && main.is_none() {
        own = Some("down".into());
    }

    let rss_mb = if !live.is_empty() {
        let sum: u64 = live.iter().map(|p| p.rss).sum();
        Some(round1(sum as f64 / 1_048_576.0))
    } else {
        None
    };
    let processes: Vec<ProcRow> = live
        .iter()
        .map(|p| ProcRow {
            pid: p.pid,
            role: p.role.clone(),
            rss_mb: round1(p.rss as f64 / 1_048_576.0),
        })
        .collect();
    let theme = theme_of(said.data.as_ref(), wanted_theme);
    let seen = main.is_some();
    let implicit_up = own.as_deref() == Some("up")
        && own_pid.is_none()
        && said
            .data
            .as_ref()
            .and_then(JsonValue::as_object)
            .map(|o| !o.contains_key("running"))
            .unwrap_or(false);

    let mains_env_known = live
        .iter()
        .filter(|p| p.role == "main")
        .all(|p| p.env_known);

    // A native program is known for certain by its file and name, whatever its status command says.
    let mute = native.is_some() && own.as_deref() == Some("down");
    // Guarded processes (`PR_SET_DUMPABLE=0`) hide their environment; their own status or active
    // binary/unit settles it without reporting `unknown`.
    let vouched = own.as_deref() == Some("up")
        && main.is_some_and(|m| own_pid.as_ref().is_some_and(|ps| ps.contains(&m.pid)));
    let guarded_active = main.is_some_and(|m| {
        !m.env_known
            && crate::proc_scan::is_guarded_non_dumpable(m, app.unit.as_deref(), ctx)
    });
    let state = if app.kind == "theme" && session::nfua_wm_active() {
        detail = "the window manager draws its own frames".into();
        "not selected".into()
    } else if app.kind == "theme" {
        let (rc, out, _) = run_cmd(
            &[
                "xfconf-query".into(),
                "-c".into(),
                "xfwm4".into(),
                "-p".into(),
                "/general/theme".into(),
            ],
            5.0,
            None,
            None,
        );
        let cur = out.trim().to_string();
        detail = if rc == Some(0) {
            cur.clone()
        } else {
            "xfconf-query failed".into()
        };
        if rc != Some(0) {
            "unknown".into()
        } else if theme_names(app).iter().any(|t| t == &cur) {
            "selected".into()
        } else {
            "not selected".into()
        }
    } else if app.kind == "off" {
        if seen {
            "not switched on (but running)".into()
        } else {
            "not switched on".into()
        }
    } else if app.kind == "data" {
        if app.path.is_dir() || app_in_dpkg(app, dpkg) {
            "installed".into()
        } else {
            "missing".into()
        }
    } else if app.kind == "library" {
        let there = app.path.is_dir()
            && app
                .launcher
                .as_deref()
                .map(|l| ctx.launcher_path(l).is_some())
                .unwrap_or(true);
        if there { "installed".into() } else { "missing".into() }
    } else if mute && app.kind != "off" {
        detail = "the process runs, its own status command does not see it".into();
        "running".into()
    } else if matches!(own.as_deref(), Some("up") | Some("down"))
        && (own.as_deref() == Some("up")) != seen
        && !(implicit_up && !seen)
    {
        detail = format!(
            "process {} but own status says {}",
            if seen { "found" } else { "not found" },
            own.as_deref().unwrap_or("")
        );
        "unknown".into()
    } else if own.as_deref() == Some("silent") {
        let m = main.unwrap();
        let has_old = m.files.iter().any(|f| {
            f.is_file()
                && fs::metadata(f)
                    .and_then(|md| md.modified())
                    .ok()
                    .and_then(|mt| mt.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs_f64() > m.started)
                    .unwrap_or(false)
        });
        detail = format!(
            "{}; {}",
            detail,
            if has_old {
                "old code, restart pending"
            } else {
                "busy or hung, its code has not changed since it started"
            }
        );
        "running".into()
    } else if own.as_deref() == Some("down")
        && !seen
        && app.status_needs.is_some()
        && (!live.is_empty() || tests > 0)
    {
        detail = format!(
            "a process runs but its status answers only in {}",
            app.status_needs.as_deref().unwrap_or("")
        );
        "unknown".into()
    } else if own.as_deref() == Some("up")
        && own_pid
            .as_ref()
            .map(|ps| !ps.iter().any(|op| live.iter().any(|lp| lp.pid == *op)))
            .unwrap_or(false)
    {
        let first_op = own_pid.as_ref().unwrap()[0];
        let found_pid = main
            .map(|m| m.pid.to_string())
            .unwrap_or_else(|| "None".into());
        detail = format!("own status names pid {}, found {}", first_op, found_pid);
        "unknown".into()
    } else if seen && !mains_env_known && !((native.is_some() && vouched) || guarded_active) {
        detail = "cannot read the process environment".into();
        "unknown".into()
    } else {
        if implicit_up && !seen {
            own = Some("info".into());
            detail = "its status gives no \"running\" field".into();
        }
        if seen {
            "running".into()
        } else if app.kind == "resident" {
            "stopped".into()
        } else {
            "not open".into()
        }
    };

    let live_roles: BTreeSet<&str> = live.iter().map(|p| p.role.as_str()).collect();
    let missing_parts: Vec<String> = app
        .procs
        .iter()
        .filter(|p| {
            p.role != "main"
                && app.kind == "resident"
                && seen
                && !p.optional
                // Native programs do these jobs themselves.
                && !(native.is_some() && matches!(p.role.as_str(), "keeper" | "reader" | "indexer"))
                && !live_roles.contains(p.role.as_str())
        })
        .map(|p| p.role.clone())
        .collect();

    let sb = started_by(app, main.map(|m| m.pid), ctx);
    let (commit, when, dirty) = git_info(&app.path);

    AppStatusRow {
        id: app.id.clone(),
        name: app.name.clone(),
        kind: app.kind.clone(),
        dir: dir_s,
        pid: main.map(|m| m.pid),
        rss_mb,
        processes,
        test_copies: tests,
        own_status: own,
        own_status_detail: detail,
        own_status_data: said.data,
        theme,
        state,
        missing_parts,
        started_by: sb,
        commit,
        when,
        dirty,
    }
}

pub fn table_print(rows: &[Vec<String>], heads: &[&str]) {
    let ncols = heads.len();
    let mut widths: Vec<usize> = heads.iter().map(|h| h.chars().count()).collect();
    for r in rows {
        for (i, c) in r.iter().enumerate().take(ncols) {
            let len = c.chars().count();
            if len > widths[i] {
                widths[i] = len;
            }
        }
    }
    let print_row = |cols: &[String]| {
        let mut line = String::new();
        for (i, (c, &w)) in cols.iter().zip(&widths).enumerate() {
            if i > 0 {
                line.push_str("  ");
            }
            line.push_str(c);
            let pad = w.saturating_sub(c.chars().count());
            for _ in 0..pad {
                line.push(' ');
            }
        }
        println!("{}", line.trim_end());
    };
    let head_vec: Vec<String> = heads.iter().map(|s| (*s).to_string()).collect();
    print_row(&head_vec);
    for r in rows {
        print_row(r);
    }
}

pub fn cmd_status(
    ctx: &ShellContext,
    names: &[String],
    as_json: bool,
    force_installed: bool,
) -> Result<i32, String> {
    let installed = force_installed || ctx.installed_system();
    let table = scan();
    let real = real_displays(ctx);
    let dpkg = dpkg_packages();
    let st_env = status_env(ctx, &real);
    let (th_apps, th_shell) = shell_theme(ctx);
    let chosen = ctx.pick(names, "--status")?;

    let rows: Vec<AppStatusRow> = if chosen.len() > 1 {
        let n_workers = chosen.len().min(16);
        let results: std::sync::Mutex<Vec<Option<AppStatusRow>>> =
            std::sync::Mutex::new(vec![None; chosen.len()]);
        let next_idx = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..n_workers {
                let results = &results;
                let next_idx = &next_idx;
                let chosen = &chosen;
                let table = &table;
                let real = &real;
                let st_env = &st_env;
                let dpkg = &dpkg;
                let wanted = (th_apps.as_str(), th_shell.as_str());
                s.spawn(move || loop {
                    let i = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if i >= chosen.len() {
                        break;
                    }
                    let row = app_status(chosen[i], table, ctx, real, st_env, dpkg, wanted, installed);
                    results.lock().unwrap()[i] = Some(row);
                });
            }
        });
        results
            .into_inner()
            .unwrap()
            .into_iter()
            .map(Option::unwrap)
            .collect()
    } else {
        chosen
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
            .collect()
    };

    if as_json {
        println!("{}", pretty_json_1(&rows));
    } else {
        let show_git = !installed
            && rows
                .iter()
                .any(|r| r.dirty.is_some() || r.commit != "unknown");
        let mut out_rows = Vec::with_capacity(rows.len());
        for r in &rows {
            let mut state = r.state.clone();
            if !r.missing_parts.is_empty() {
                state.push_str(&format!(" (no {})", r.missing_parts.join(", ")));
            }
            if r.test_copies > 0 {
                state.push_str(&format!(" +{} test", r.test_copies));
            }
            let mut own = match r.own_status.as_deref() {
                None => "-".to_string(),
                Some("up") => "ok".to_string(),
                Some("down") => {
                    if r.kind != "resident" {
                        "not running".to_string()
                    } else {
                        "down".to_string()
                    }
                }
                Some("info") => "answers".to_string(),
                Some("unknown") => "unknown".to_string(),
                Some("silent") => "no answer".to_string(),
                Some(o) => o.to_string(),
            };
            if r.state == "unknown"
                || (!r.own_status_detail.is_empty()
                    && matches!(r.own_status.as_deref(), Some("up") | Some("silent")))
            {
                own.push_str(&format!(" ({})", r.own_status_detail));
            }
            let pid_s = r
                .pid
                .map(|p| p.to_string())
                .unwrap_or_else(|| "-".to_string());
            let mem_s = r
                .rss_mb
                .map(|m| format!("{:.0} MB", m))
                .unwrap_or_else(|| "-".to_string());
            let theme_s = r
                .theme
                .as_ref()
                .map(|t| t.text.clone())
                .unwrap_or_else(|| "-".to_string());
            let mut cols = vec![
                r.id.clone(),
                state,
                pid_s,
                mem_s,
                r.started_by.clone(),
                own,
                theme_s,
            ];
            if show_git {
                let dirty = match r.dirty {
                    None => "unknown".to_string(),
                    Some(0) => "clean".to_string(),
                    Some(n) => format!("{} changed", n),
                };
                cols.push(format!("{} {}", r.commit, r.when).trim().to_string());
                cols.push(dirty);
            }
            out_rows.push(cols);
        }
        let mut heads = vec![
            "APP",
            "STATE",
            "PID",
            "MEMORY",
            "STARTED BY",
            "OWN STATUS",
            "DARK/LIGHT",
        ];
        if show_git {
            heads.push("LAST COMMIT");
            heads.push("REPO");
        }
        table_print(&out_rows, &heads);
        let tf_shown = ctx.tilde(&ctx.theme_file());
        println!(
            "\nMEMORY = resident memory of all its processes. OWN STATUS = the app's own status command \
             (- = it has none). DARK/LIGHT = what its --status says it shows (apps / shell mode) against \
             {} (apps {}, shell {}); - = it does not say.",
            tf_shown, th_apps, th_shell
        );
    }

    let bad = rows
        .iter()
        .any(|r| r.kind == "resident" && r.state != "running" && r.state != "not installed");
    Ok(if bad { 1 } else { 0 })
}

/// Format JSON with 1-space indentation (matching Python `json.dumps(x, indent=1)`).
pub fn pretty_json_1<T: Serialize + ?Sized>(val: &T) -> String {
    let mut buf = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b" ");
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, formatter);
    let _ = val.serialize(&mut ser);
    String::from_utf8(buf).unwrap_or_else(|_| "null".into())
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn json_display(v: &JsonValue) -> String {
    match v {
        JsonValue::String(s) => s.clone(),
        JsonValue::Null => String::new(),
        other => other.to_string(),
    }
}
