//! Fixed resident user units (`units.toml`), `--units [--json]`, and the
//! shared systemd restart + leftover-holding-scope helper (`units.py` 1:1).

use crate::env_paths::{fnmatch, format_local_time, now_epoch_f64, run_cmd, ShellContext};
use crate::status::pretty_json_1;
use crate::toml_lite::{self, Value};
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use zbus::blocking::Connection;

#[derive(Debug, Clone)]
pub struct UnitSpec {
    pub name: String,
    pub app: String,
    pub description: String,
    pub exec: Vec<String>,
    pub old: Vec<String>,
    pub main: bool,
    pub restart: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UnitStateRow {
    pub name: String,
    pub app: String,
    pub description: String,
    pub state: String,
    pub running_description: String,
    pub old: Vec<(String, String)>,
}

pub fn load_units(ctx: &ShellContext, path_override: Option<&Path>) -> Result<Vec<UnitSpec>, String> {
    let path = path_override
        .map(PathBuf::from)
        .unwrap_or_else(|| ctx.here.join("units.toml"));
    let text = fs::read_to_string(&path)
        .map_err(|e| format!("cannot read {}: {}", path.display(), e))?;
    let top = toml_lite::parse(&text)
        .map_err(|e| format!("cannot parse {}: {}", path.display(), e))?;
    let extra_old = if path_override.is_none() {
        legacy_old_map(ctx)
    } else {
        BTreeMap::new()
    };
    let arr = top
        .get("unit")
        .and_then(Value::as_array)
        .unwrap_or(&[]);

    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let t = item
            .as_table()
            .ok_or_else(|| "units.toml: entry is not a table".to_string())?;
        let name = t
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "units.toml: an entry lacks 'name'".to_string())?
            .to_string();
        let description = t
            .get("description")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("units.toml: an entry lacks 'description': '{}'", name))?
            .to_string();
        let exec = t.get("exec").map(Value::str_vec).unwrap_or_default();
        if exec.is_empty() {
            return Err(format!("units.toml: an entry lacks 'exec': '{}'", name));
        }
        if !valid_unit_name(&name) {
            return Err(format!(
                "units.toml: '{}' is not a fixed nfua-<app> name (no numbers)",
                name
            ));
        }
        if bad_description(&description) {
            return Err(format!(
                "units.toml: description of {} is not plain words: '{}'",
                name, description
            ));
        }
        if !seen.insert(name.clone()) {
            return Err(format!("units.toml: {} twice", name));
        }
        let app = t
            .get("app")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let u_old = t.get("old").map(Value::str_vec).unwrap_or_default();
        let mut old = extra_old.get(&name).cloned().unwrap_or_default();
        for g in u_old {
            if !old.contains(&g) {
                old.push(g);
            }
        }
        let main = t.get("main").and_then(Value::as_bool).unwrap_or(false);
        let restart = t.get("restart").and_then(Value::as_str).map(String::from);
        out.push(UnitSpec {
            name,
            app,
            description,
            exec,
            old,
            main,
            restart,
        });
    }
    Ok(out)
}

fn valid_unit_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("nfua-") else {
        return false;
    };
    let mut parts = rest.split('-');
    let Some(first) = parts.next() else {
        return false;
    };
    if first.is_empty() || !first.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()) {
        return false;
    }
    for p in parts {
        let mut bs = p.bytes();
        let Some(b0) = bs.next() else {
            return false;
        };
        if !b0.is_ascii_lowercase() {
            return false;
        }
        if !bs.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()) {
            return false;
        }
    }
    true
}

fn bad_description(desc: &str) -> bool {
    let low = desc.to_ascii_lowercase();
    low.contains("systemd-run")
        || low.contains('[')
        || low.contains("/home/")
        || low.contains("/usr/")
        || low.ends_with(".py")
        || low.contains(".py ")
}

fn lib_data_file(ctx: &ShellContext, rel: &str) -> Option<PathBuf> {
    let mut cands = Vec::new();
    if let Some(d) = ctx.lib_dir() {
        cands.push(d.join("nfua_common/data").join(rel));
    }
    if let Some(dist) = crate::env_paths::installed_library_dir() {
        cands.push(dist.join("data").join(rel));
    }
    cands.into_iter().find(|p| p.is_file())
}

fn legacy_old_map(ctx: &ShellContext) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let units_json = lib_data_file(ctx, "units.json");
    if let Some(p) = &units_json {
        if let Ok(text) = fs::read_to_string(p) {
            if let Ok(val) = serde_json::from_str::<JsonValue>(&text) {
                if let Some(rows) = val.get("units").and_then(JsonValue::as_array) {
                    for u in rows {
                        if let Some(name) = u.get("name").and_then(JsonValue::as_str) {
                            let olds = u
                                .get("old")
                                .and_then(JsonValue::as_array)
                                .map(|a| {
                                    a.iter()
                                        .filter_map(|v| v.as_str().map(String::from))
                                        .collect()
                                })
                                .unwrap_or_default();
                            out.insert(name.to_string(), olds);
                        }
                    }
                }
            }
        }
    }
    let lp = units_json
        .as_ref()
        .and_then(|p| p.parent().map(|d| d.join("legacy-names.txt")))
        .filter(|p| p.is_file())
        .or_else(|| lib_data_file(ctx, "legacy-names.txt"));
    if let Some(p) = lp {
        let known: BTreeSet<String> = out.keys().cloned().collect();
        if let Ok(text) = fs::read_to_string(&p) {
            for line in text.lines() {
                let words: Vec<&str> = line
                    .split('#')
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .collect();
                if words.len() < 3 || words[0] != "name" {
                    continue;
                }
                let new_name = words[1];
                if !known.is_empty() && !known.contains(new_name) {
                    continue;
                }
                let olds = out.entry(new_name.to_string()).or_default();
                for &old in &words[2..] {
                    for g in [old.to_string(), format!("{}-*", old)] {
                        if !olds.contains(&g) {
                            olds.push(g);
                        }
                    }
                }
            }
        }
    }
    out
}

pub fn is_old(unit: &str, u: &UnitSpec) -> bool {
    if unit == u.name {
        return false;
    }
    for g in &u.old {
        if let Some(base) = g.strip_suffix("-*") {
            if let Some(rest) = unit.strip_prefix(&format!("{}-", base)) {
                if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
                    return true;
                }
            }
        } else if fnmatch(unit, g) {
            return true;
        }
    }
    false
}

/// List all user `.service` units: `{name_without_service: (active, sub, description)}`.
/// Uses native `zbus` session bus first (when using default systemd), falling back to `systemctl`.
pub fn list_units(systemctl: Option<&[String]>) -> BTreeMap<String, (String, String, String)> {
    if systemctl.is_none() {
        if let Some(map) = list_units_dbus() {
            return map;
        }
    }
    let cmd_base: Vec<String> = match systemctl {
        Some(c) => c.to_vec(),
        None => vec!["systemctl".into(), "--user".into()],
    };
    let mut argv = cmd_base;
    argv.extend([
        "list-units".into(),
        "--all".into(),
        "--plain".into(),
        "--no-legend".into(),
        "--type=service".into(),
    ]);
    let (rc, out, _) = run_cmd(&argv, 20.0, None, None);
    let mut found = BTreeMap::new();
    if rc != Some(0) {
        return found;
    }
    for line in out.lines() {
        let mut parts = line.split_whitespace();
        let Some(unit) = parts.next() else { continue };
        let Some(_load) = parts.next() else { continue };
        let Some(active) = parts.next() else { continue };
        let Some(sub) = parts.next() else { continue };
        let desc: String = parts.collect::<Vec<_>>().join(" ");
        if let Some(name) = unit.strip_suffix(".service") {
            found.insert(name.to_string(), (active.to_string(), sub.to_string(), desc));
        }
    }
    found
}

fn list_units_dbus() -> Option<BTreeMap<String, (String, String, String)>> {
    let conn = Connection::session().ok()?;
    let proxy = zbus::blocking::Proxy::new(
        &conn,
        "org.freedesktop.systemd1",
        "/org/freedesktop/systemd1",
        "org.freedesktop.systemd1.Manager",
    )
    .ok()?;
    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        String,
        String,
        String,
        String,
        String,
        String,
        zbus::zvariant::OwnedObjectPath,
        u32,
        String,
        zbus::zvariant::OwnedObjectPath,
    )> = proxy.call("ListUnits", &()).ok()?;
    let mut found = BTreeMap::new();
    for (unit, desc, _load, active, sub, ..) in rows {
        if let Some(name) = unit.strip_suffix(".service") {
            found.insert(name.to_string(), (active, sub, desc));
        }
    }
    Some(found)
}

pub fn unit_state(
    u: &UnitSpec,
    table: &BTreeMap<String, (String, String, String)>,
) -> UnitStateRow {
    let me = table.get(&u.name);
    let old: Vec<(String, String)> = table
        .iter()
        .filter(|(n, _)| is_old(n, u))
        .map(|(n, v)| (n.clone(), v.0.clone()))
        .collect();
    UnitStateRow {
        name: u.name.clone(),
        app: u.app.clone(),
        description: u.description.clone(),
        state: me.map(|v| v.0.clone()).unwrap_or_else(|| "not loaded".into()),
        running_description: me.map(|v| v.2.clone()).unwrap_or_default(),
        old,
    }
}

pub fn start_command(
    u: &UnitSpec,
    env: &BTreeMap<String, String>,
    ctx: &ShellContext,
    systemd_run: &[String],
) -> Vec<String> {
    let mut cmd = systemd_run.to_vec();
    cmd.extend([
        "--collect".into(),
        "--quiet".into(),
        "-p".into(),
        "KillMode=process".into(),
        format!("--unit={}", u.name),
        format!("--description={}", u.description),
    ]);
    for (k, v) in env {
        cmd.push("-E".into());
        cmd.push(format!("{}={}", k, v));
    }
    cmd.extend(ctx.argv_of(&u.exec));
    cmd
}

pub fn shown_cmd(cmd: &[String]) -> (Vec<String>, usize) {
    let mut out = Vec::new();
    let mut n = 0usize;
    let mut skip = false;
    for c in cmd {
        if skip {
            skip = false;
        } else if c == "-E" {
            n += 1;
            skip = true;
        } else {
            out.push(c.clone());
        }
    }
    (out, n)
}

fn already_loaded(text: &str) -> bool {
    let low = text.to_ascii_lowercase();
    low.contains("already loaded")
        || low.contains("already exists")
        || low.contains("already active")
        || low.contains("fragment file")
}

fn bus_call(busctl: &[String], method: &str, signature: &str, args: &[String]) -> (i32, Option<JsonValue>, String) {
    let mut argv = busctl.to_vec();
    argv.extend([
        "--json=short".into(),
        "call".into(),
        "org.freedesktop.systemd1".into(),
        "/org/freedesktop/systemd1".into(),
        "org.freedesktop.systemd1.Manager".into(),
        method.into(),
        signature.into(),
    ]);
    argv.extend(args.iter().cloned());
    let (rc, out, err) = run_cmd(&argv, 10.0, None, None);
    let code = rc.unwrap_or(127);
    let data = if code == 0 && !out.trim().is_empty() {
        serde_json::from_str::<JsonValue>(&out).ok()
    } else {
        None
    };
    let msg = if !err.trim().is_empty() {
        err.trim().to_string()
    } else {
        out.trim().to_string()
    };
    (code, data, msg)
}

pub fn unit_processes(name: &str, busctl: &[String]) -> Vec<(i32, String)> {
    let (_rc, data, _) = bus_call(busctl, "GetUnitProcesses", "s", &[format!("{}.service", name)]);
    let mut set = BTreeSet::new();
    if let Some(rows) = data
        .as_ref()
        .and_then(|d| d.get("data"))
        .and_then(JsonValue::as_array)
        .and_then(|a| a.first())
        .and_then(JsonValue::as_array)
    {
        for row in rows {
            if let Some(arr) = row.as_array() {
                if arr.len() >= 3 {
                    if let Some(pid) = arr[1].as_i64() {
                        let cmd = arr[2].as_str().unwrap_or("").to_string();
                        set.insert((pid as i32, cmd));
                    }
                }
            }
        }
    }
    set.into_iter().collect()
}

pub fn leftover_scope(name: &str, epoch: Option<i64>, n: usize) -> String {
    let ts = epoch.unwrap_or_else(|| now_epoch_f64() as i64);
    let stamp = format_local_time(ts, "%Y%m%d-%H%M%S");
    if n > 0 {
        format!("{}-leftovers-{}-{}.scope", name, stamp, n)
    } else {
        format!("{}-leftovers-{}.scope", name, stamp)
    }
}

pub fn keep_leftovers(
    name: &str,
    app_name: &str,
    systemctl: &[String],
    busctl: &[String],
) -> bool {
    let procs = unit_processes(name, busctl);
    if procs.is_empty() {
        return true;
    }
    let desc = format!("Programs started from the old {} (kept running)", app_name);
    let mut scope = String::new();
    let mut last_rc = 1;
    let mut last_err = String::new();
    for n in 0..3 {
        scope = leftover_scope(name, None, n);
        let mut args = vec![
            scope.clone(),
            "fail".into(),
            "3".into(),
            "PIDs".into(),
            "au".into(),
            procs.len().to_string(),
        ];
        for (p, _) in &procs {
            args.push(p.to_string());
        }
        args.extend([
            "Description".into(),
            "s".into(),
            desc.clone(),
            "CollectMode".into(),
            "s".into(),
            "inactive-or-failed".into(),
            "0".into(),
        ]);
        let (rc, _, err) = bus_call(busctl, "StartTransientUnit", "ssa(sv)a(sa(sv))", &args);
        last_rc = rc;
        last_err = err;
        if rc == 0 || !already_loaded(&last_err) {
            break;
        }
    }
    let list_str = procs
        .iter()
        .map(|(p, c)| format!("{} {}", p, c))
        .collect::<Vec<_>>()
        .join(", ");
    if last_rc != 0 {
        println!(
            "    FAILED: {}.service still holds {} program{} it started ({}) and they could not be moved to a \
             holding scope: {}; not started again (nothing was killed)",
            name,
            procs.len(),
            if procs.len() == 1 { "" } else { "s" },
            list_str,
            last_err.chars().take(200).collect::<String>()
        );
        return false;
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while !unit_processes(name, busctl).is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    let left = unit_processes(name, busctl);
    println!(
        "    moved {} program{} the old unit started into {}, kept running: {}",
        procs.len(),
        if procs.len() == 1 { "" } else { "s" },
        scope,
        list_str
    );
    if !left.is_empty() {
        let left_s = left
            .iter()
            .map(|(p, c)| format!("{} {}", p, c))
            .collect::<Vec<_>>()
            .join(", ");
        println!("    FAILED: still in {}.service after the move: {}", name, left_s);
        return false;
    }
    let mut rf = systemctl.to_vec();
    rf.extend(["reset-failed".into(), format!("{}.service", name)]);
    let _ = run_cmd(&rf, 10.0, None, None);
    true
}

#[allow(clippy::too_many_arguments)]
pub fn restart_unit(
    u: &UnitSpec,
    env: &BTreeMap<String, String>,
    ctx: &ShellContext,
    dry: bool,
    wait_gone: Option<&dyn Fn() -> bool>,
    app_name: Option<&str>,
    systemctl: Option<&[String]>,
    systemd_run: Option<&[String]>,
    busctl: Option<&[String]>,
) -> bool {
    let default_sc = vec!["systemctl".into(), "--user".into()];
    let default_sr = vec!["systemd-run".into(), "--user".into()];
    let default_bc = vec!["busctl".into(), "--user".into()];
    let false_bc = vec!["false".into()];

    let sc = systemctl.unwrap_or(&default_sc);
    let sr = systemd_run.unwrap_or(&default_sr);
    let bc = match busctl {
        Some(b) => b,
        None => {
            if sc == default_sc.as_slice() {
                &default_bc
            } else {
                &false_bc
            }
        }
    };

    let table = list_units(systemctl);
    let mut targets: Vec<String> = table
        .keys()
        .filter(|n| is_old(n, u))
        .cloned()
        .collect();
    let has_fixed = table.contains_key(&u.name);
    if has_fixed {
        targets.push(u.name.clone());
    }
    let cmd = start_command(u, env, ctx, sr);
    for n in &targets {
        let tag = if n != &u.name { "  (old name)" } else { "" };
        println!("    run: {} stop {}.service; reset-failed{}", sc.join(" "), n, tag);
    }
    if has_fixed {
        println!(
            "    then: programs still in {}.service's group move to a {}-leftovers-<time>.scope (kept running)",
            u.name, u.name
        );
    }
    let (words, n_env) = shown_cmd(&cmd);
    println!(
        "    run: {}   (+ {} session variables as -E)",
        words.join(" "),
        n_env
    );
    if dry {
        return true;
    }

    for n in &targets {
        let mut stop_cmd = sc.to_vec();
        stop_cmd.extend(["stop".into(), format!("{}.service", n)]);
        let _ = run_cmd(&stop_cmd, 30.0, None, None);
        let mut rf_cmd = sc.to_vec();
        rf_cmd.extend(["reset-failed".into(), format!("{}.service", n)]);
        let _ = run_cmd(&rf_cmd, 10.0, None, None);
    }
    if let Some(wg) = wait_gone {
        if !wg() {
            return false;
        }
    }
    if has_fixed && !keep_leftovers(&u.name, app_name.unwrap_or(&u.description), sc, bc) {
        return false;
    }

    let deadline = Instant::now() + Duration::from_secs(3);
    let (rc, out, err) = loop {
        let (rc, out, err) = run_cmd(&cmd, 30.0, None, None);
        let combined = format!("{}{}", out, err);
        if rc == Some(0) || !already_loaded(&combined) || Instant::now() >= deadline {
            break (rc, out, err);
        }
        let mut rf_cmd = sc.to_vec();
        rf_cmd.extend(["reset-failed".into(), format!("{}.service", u.name)]);
        let _ = run_cmd(&rf_cmd, 10.0, None, None);
        std::thread::sleep(Duration::from_millis(250));
    };
    if rc != Some(0) {
        let combined = format!("{}{}", out, err);
        println!(
            "    FAILED: systemd-run exit {}: {}",
            rc.map(|c| c.to_string()).unwrap_or_else(|| "None".into()),
            combined.trim().chars().take(300).collect::<String>()
        );
        return false;
    }
    let end = Instant::now() + Duration::from_secs(15);
    while Instant::now() < end {
        let mut check_cmd = sc.to_vec();
        check_cmd.extend(["is-active".into(), format!("{}.service", u.name)]);
        let (_rc, out, _) = run_cmd(&check_cmd, 5.0, None, None);
        if out.trim() == "active" {
            return true;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    println!("    FAILED: {} is not active after 15 s", u.name);
    false
}

pub fn cmd_units(ctx: &ShellContext, as_json: bool) -> Result<i32, String> {
    let units = load_units(ctx, None)?;
    let table = list_units(None);
    let rows: Vec<UnitStateRow> = units.iter().map(|u| unit_state(u, &table)).collect();
    if as_json {
        println!("{}", pretty_json_1(&rows));
        return Ok(0);
    }
    println!("{:<32} {:<13} {:<11} {}", "unit", "app", "state", "description");
    for r in &rows {
        let app_s = if r.app.is_empty() { "-" } else { &r.app };
        println!("{:<32} {:<13} {:<11} {}", r.name, app_s, r.state, r.description);
        for (n, act) in &r.old {
            println!("    old name still loaded: {} ({})", n, act);
        }
    }
    let active = rows.iter().filter(|r| r.state == "active").count();
    let old: usize = rows.iter().map(|r| r.old.len()).sum();
    println!(
        "\n{} units, {} active under the fixed name, {} old-name units still loaded",
        rows.len(),
        active,
        old
    );
    Ok(0)
}
