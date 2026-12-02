//! `--restart [app|unit...] [--dry-run]` implementation matching `nfua_shell.py` 1:1.

use crate::env_paths::{now_epoch_f64, run_cmd, shlex_join, AppSpec, ShellContext};
use crate::proc_scan::{
    find_procs, real_displays, restart_env_problems, scan, session_env, status_env,
};
use crate::status::{own_status, read_json, status_cmd};
use crate::units::{keep_leftovers, load_units, restart_unit, UnitSpec};
use serde_json::Value as JsonValue;
use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

pub fn app_units<'a>(units: &'a [UnitSpec], app_id: &str) -> Vec<&'a UnitSpec> {
    let mut out: Vec<&UnitSpec> = units
        .iter()
        .filter(|u| !app_id.is_empty() && u.app == app_id && u.restart.as_deref() != Some("own"))
        .collect();
    out.sort_by_key(|u| !u.main);
    out
}

pub fn restart_plan<'a>(
    ctx: &'a ShellContext,
    units: &[UnitSpec],
    names: &[String],
) -> Result<Vec<(&'a AppSpec, Option<String>)>, String> {
    let by_id: HashMap<&str, &AppSpec> = ctx.apps.iter().map(|a| (a.id.as_str(), a)).collect();
    let chosen: Vec<&AppSpec> = if !names.is_empty() {
        ctx.pick(names, "--restart")?
    } else {
        ctx.apps
            .iter()
            .filter(|a| a.kind == "resident" || !app_units(units, &a.id).is_empty())
            .collect()
    };

    let mut ids: Vec<String> = chosen.iter().map(|a| a.id.clone()).collect();
    for a in &chosen {
        if let Some(r) = &a.restart {
            if !names.is_empty() || r.default_restart {
                for other in &r.also {
                    if !ids.contains(other) && by_id.contains_key(other.as_str()) {
                        ids.push(other.clone());
                    }
                }
            }
        }
    }

    let mut ordered: Vec<&AppSpec> = ids.iter().filter_map(|id| by_id.get(id.as_str()).copied()).collect();
    ordered.sort_by_key(|a| a.order);

    let mut plan = Vec::with_capacity(ordered.len());
    for a in ordered {
        let r = a.restart.as_ref();
        let has_units = !app_units(units, &a.id).is_empty();
        if has_units && (!names.is_empty() || a.kind == "resident" || r.is_none()) {
            let skip = if !names.is_empty() || r.map(|x| x.default_restart).unwrap_or(true) {
                None
            } else {
                let why = r
                    .map(|x| x.why.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("must be named");
                Some(format!("left out: {}", why))
            };
            plan.push((a, skip));
        } else if a.kind != "resident" || r.is_none() {
            plan.push((
                a,
                Some("not resident: nothing to restart (the next start uses the new code)".into()),
            ));
        } else if names.is_empty() && !r.unwrap().default_restart {
            let why = if r.unwrap().why.is_empty() {
                "must be named"
            } else {
                r.unwrap().why.as_str()
            };
            plan.push((a, Some(format!("left out: {}", why))));
        } else {
            plan.push((a, None));
        }
    }
    Ok(plan)
}

pub fn busy_reason(app: &AppSpec, ctx: &ShellContext) -> Option<String> {
    let r = app.restart.as_ref()?;
    let mut keys = Vec::new();
    if let Some(k) = &r.busy_key {
        keys.push(k.as_str());
    }
    for k in &r.busy_keys {
        keys.push(k.as_str());
    }
    if keys.is_empty() {
        return None;
    }
    let cmd = status_cmd(app, ctx, ctx.installed_system())?;
    let argv = ctx.argv_of(cmd);
    let clean = ctx.clean_env(&[]);
    let (_rc, out, _) = run_cmd(&argv, 5.0, Some(&clean), None);
    let d = read_json(&out)?;
    let obj = d.as_object()?;
    let why = if r.why.is_empty() {
        "a restart would close them"
    } else {
        r.why.as_str()
    };
    for key in keys {
        if let Some(val) = obj.get(key) {
            match val {
                JsonValue::Bool(true) => {
                    return Some(format!(
                        "left out: {} = true ({}); name it to restart it",
                        key, why
                    ));
                }
                JsonValue::Number(n) => {
                    if let Some(f) = n.as_f64() {
                        if f > 0.0 {
                            return Some(format!(
                                "left out: {} = {} ({}); name it to restart it",
                                key, f as i64, why
                            ));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    None
}

pub fn unit_command(
    app: &AppSpec,
    env: &BTreeMap<String, String>,
    stamp: i64,
    ctx: &ShellContext,
) -> (String, Vec<String>) {
    let r = app.restart.as_ref().unwrap();
    let filtered: BTreeMap<String, String> = env
        .iter()
        .filter(|(k, _)| ctx.keep_env(k, &r.drop_env))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let unit = r.unit.clone().unwrap_or_else(|| {
        let base = app
            .path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&app.id);
        format!("{}-{}", base, stamp)
    });
    let mut cmd = vec![
        "systemd-run".into(),
        "--user".into(),
        "--collect".into(),
        "--quiet".into(),
        "-p".into(),
        "KillMode=process".into(),
        format!("--unit={}", unit),
    ];
    for (k, v) in filtered {
        cmd.push("-E".into());
        cmd.push(format!("{}={}", k, v));
    }
    cmd.extend(ctx.argv_of(&r.exec));
    (unit, cmd)
}

fn wait_until<F: Fn() -> bool>(cond: F, secs: f64, step_ms: u64) -> bool {
    let end = Instant::now() + Duration::from_secs_f64(secs);
    while Instant::now() < end {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(step_ms));
    }
    cond()
}

fn send_sigterm(pid: i32) {
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
}

fn restart_one(
    app: &AppSpec,
    env: &BTreeMap<String, String>,
    dry: bool,
    ctx: &ShellContext,
    real: &[String],
) -> bool {
    let r = app.restart.as_ref().unwrap();
    let doc = if r.doc.is_empty() {
        "not documented by the project: systemd-run unit with session environment"
    } else {
        r.doc.as_str()
    };
    println!("{}  [{}]", app.id, doc);
    let mains = || -> Vec<i32> {
        let tbl = scan();
        let (live, _) = find_procs(app, &tbl, ctx, real);
        live.into_iter()
            .filter(|p| p.role == "main")
            .map(|p| p.pid)
            .collect()
    };

    if r.how == "own" {
        let cmd = ctx.argv_of(&r.cmd);
        println!("    run: {}", shlex_join(&cmd));
        if dry {
            return true;
        }
        let (rc, out, err) = run_cmd(&cmd, 60.0, Some(env), Some(&ctx.home));
        let text = format!("{}{}", out, err);
        let text = text.trim();
        if !text.is_empty() {
            let indented = text.replace('\n', "\n    ");
            println!("    {}", indented.chars().take(600).collect::<String>());
        }
        if rc != Some(0) {
            println!(
                "    FAILED (exit {})",
                rc.map(|c| c.to_string()).unwrap_or_else(|| "None".into())
            );
            return false;
        }
    } else {
        let (unit, cmd) = unit_command(app, env, now_epoch_f64() as i64, ctx);
        if r.unit.is_some() {
            println!(
                "    run: systemctl --user stop {}; programs left in its group move to a {}-leftovers-<time>.scope (kept running)",
                unit,
                unit.trim_end_matches(".service")
            );
        }
        if !r.quit.is_empty() {
            println!("    run: {}", shlex_join(&ctx.argv_of(&r.quit)));
        }
        println!("    wait until it is gone (SIGTERM to its own pids after 5 s)");
        let (shown, n_env) = crate::units::shown_cmd(&cmd);
        println!(
            "    run: {}   (+ {} session variables as -E, no ROOT*)",
            shlex_join(&shown),
            n_env
        );
        if dry {
            return true;
        }
        if r.unit.is_some() {
            let _ = run_cmd(
                &["systemctl".into(), "--user".into(), "stop".into(), unit.clone()],
                20.0,
                None,
                None,
            );
            let _ = run_cmd(
                &[
                    "systemctl".into(),
                    "--user".into(),
                    "reset-failed".into(),
                    unit.clone(),
                ],
                10.0,
                None,
                None,
            );
        }
        if !r.quit.is_empty() {
            let _ = run_cmd(&ctx.argv_of(&r.quit), 20.0, Some(env), Some(&ctx.home));
        }
        if !wait_until(|| mains().is_empty(), 5.0, 100) {
            for pid in mains() {
                send_sigterm(pid);
            }
            if !wait_until(|| mains().is_empty(), 5.0, 100) {
                let left: Vec<String> = mains().into_iter().map(|p| p.to_string()).collect();
                println!(
                    "    FAILED: still running (pid {}); not started again",
                    left.join(", ")
                );
                return false;
            }
        }
        if let Some(u) = &r.unit {
            let sc = vec!["systemctl".into(), "--user".into()];
            let bc = vec!["busctl".into(), "--user".into()];
            if !keep_leftovers(u.trim_end_matches(".service"), &app.name, &sc, &bc) {
                return false;
            }
        }
        let (rc, out, err) = run_cmd(&cmd, 30.0, None, Some(&ctx.home));
        if rc != Some(0) {
            let combined = format!("{}{}", out, err);
            println!(
                "    FAILED: systemd-run exit {}: {}",
                rc.map(|c| c.to_string()).unwrap_or_else(|| "None".into()),
                combined.trim().chars().take(300).collect::<String>()
            );
            return false;
        }
    }

    if !wait_until(|| !mains().is_empty(), 15.0, 250) {
        println!("    FAILED: no process after 15 s");
        return false;
    }
    std::thread::sleep(Duration::from_millis(500));
    let st_env = status_env(ctx, real);
    let (own, _, detail) = own_status(app, ctx, &st_env, ctx.installed_system(), None);
    let pid_str = mains()
        .first()
        .map(|p| p.to_string())
        .unwrap_or_else(|| "None".into());
    if matches!(own.as_deref(), Some("down") | Some("unknown") | Some("silent")) {
        println!(
            "    FAILED: process {} is there but its own status says {} ({})",
            pid_str,
            own.as_deref().unwrap_or(""),
            detail
        );
        return false;
    }
    let probs = restart_env_problems(app, ctx, real);
    if !probs.is_empty() {
        println!("    FAILED: {}", probs.join("; "));
        return false;
    }
    println!(
        "    ok: running, pid {}{}",
        pid_str,
        if own.is_none() { "" } else { ", own status ok" }
    );
    true
}

fn restart_units(
    app: Option<&AppSpec>,
    us: &[&UnitSpec],
    env: &BTreeMap<String, String>,
    dry: bool,
    ctx: &ShellContext,
    real: &[String],
) -> bool {
    let mut ok = true;
    let drop_env = app
        .and_then(|a| a.restart.as_ref())
        .map(|r| r.drop_env.as_slice())
        .unwrap_or(&[]);
    let uenv: BTreeMap<String, String> = env
        .iter()
        .filter(|(k, _)| ctx.keep_env(k, drop_env))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    let mains_of = |a: &AppSpec| -> Vec<i32> {
        let tbl = scan();
        let (live, _) = find_procs(a, &tbl, ctx, real);
        live.into_iter()
            .filter(|p| p.role == "main")
            .map(|p| p.pid)
            .collect()
    };

    for u in us {
        let label = app.map(|a| a.id.as_str()).unwrap_or(&u.name);
        println!("{}  [fixed unit {}: {}]", label, u.name, u.description);
        if let Some(a) = app {
            if u.main && !dry {
                if let Some(r) = &a.restart {
                    if !r.quit.is_empty() {
                        let _ = run_cmd(&ctx.argv_of(&r.quit), 20.0, Some(env), Some(&ctx.home));
                    }
                }
            }
        }
        let gone_fn = || -> bool {
            let Some(a) = app else { return true };
            if !wait_until(|| mains_of(a).is_empty(), 5.0, 100) {
                for pid in mains_of(a) {
                    send_sigterm(pid);
                }
                if !wait_until(|| mains_of(a).is_empty(), 5.0, 100) {
                    let left: Vec<String> = mains_of(a).into_iter().map(|p| p.to_string()).collect();
                    println!(
                        "    FAILED: still running (pid {}); not started again",
                        left.join(", ")
                    );
                    return false;
                }
            }
            true
        };
        let wg: Option<&dyn Fn() -> bool> = if u.main && app.is_some() {
            Some(&gone_fn)
        } else {
            None
        };
        if !restart_unit(
            u,
            &uenv,
            ctx,
            dry,
            wg,
            app.map(|a| a.name.as_str()),
            None,
            None,
            None,
        ) {
            ok = false;
            continue;
        }
        if dry || !u.main {
            continue;
        }
        let Some(a) = app else { continue };
        if !wait_until(|| !mains_of(a).is_empty(), 15.0, 250) {
            println!("    FAILED: no process after 15 s");
            ok = false;
            continue;
        }
        std::thread::sleep(Duration::from_millis(500));
        let st_env = status_env(ctx, real);
        let (own, _, detail) = own_status(a, ctx, &st_env, ctx.installed_system(), None);
        if matches!(own.as_deref(), Some("down") | Some("unknown") | Some("silent")) {
            println!(
                "    FAILED: its own status says {} ({})",
                own.as_deref().unwrap_or(""),
                detail
            );
            ok = false;
            continue;
        }
        let probs = restart_env_problems(a, ctx, real);
        if !probs.is_empty() {
            println!("    FAILED: {}", probs.join("; "));
            ok = false;
            continue;
        }
        let pid_s = mains_of(a)
            .first()
            .map(|p| p.to_string())
            .unwrap_or_else(|| "?".into());
        println!("    ok: {} active, pid {}", u.name, pid_s);
    }
    ok
}

pub fn cmd_restart(ctx: &ShellContext, names: &[String], dry_run: bool) -> Result<i32, String> {
    let units = load_units(ctx, None)?;
    let by_unit: HashMap<&str, &UnitSpec> = units.iter().map(|u| (u.name.as_str(), u)).collect();
    let app_ids: std::collections::BTreeSet<&str> = ctx.apps.iter().map(|a| a.id.as_str()).collect();

    let mut unit_names: Vec<String> = names
        .iter()
        .filter(|n| by_unit.contains_key(n.as_str()) && !app_ids.contains(n.as_str()))
        .cloned()
        .collect();
    let app_names: Vec<String> = names
        .iter()
        .filter(|n| !unit_names.contains(n))
        .cloned()
        .collect();

    let plan = if !app_names.is_empty() || unit_names.is_empty() {
        restart_plan(ctx, &units, &app_names)?
    } else {
        Vec::new()
    };
    if app_names.is_empty() && unit_names.is_empty() {
        unit_names = units
            .iter()
            .filter(|u| u.app.is_empty())
            .map(|u| u.name.clone())
            .collect();
    }

    let real = real_displays(ctx);
    let (env, source) = match session_env(ctx, &real) {
        Some(pair) => pair,
        None => {
            if !dry_run {
                return Err(
                    "no Xfce session found on :0 to take the environment from: nothing restarted"
                        .into(),
                );
            }
            (
                BTreeMap::new(),
                "NOT FOUND (a real run would stop here)".to_string(),
            )
        }
    };
    println!(
        "session environment from {}{}\n",
        source,
        if dry_run {
            "   (dry run: nothing is changed)"
        } else {
            ""
        }
    );

    let mut failed = Vec::new();
    for (app, mut skip) in plan {
        if skip.is_none() && app_names.is_empty() {
            skip = busy_reason(app, ctx);
        }
        if let Some(why) = skip {
            println!("{}  {}", app.id, why);
            continue;
        }
        let us = app_units(&units, &app.id);
        let ok = if !us.is_empty() {
            restart_units(Some(app), &us, &env, dry_run, ctx, &real)
        } else {
            restart_one(app, &env, dry_run, ctx, &real)
        };
        if !ok {
            failed.push(app.id.clone());
        }
    }
    for n in unit_names {
        if let Some(&u) = by_unit.get(n.as_str()) {
            if !restart_units(None, &[u], &env, dry_run, ctx, &real) {
                failed.push(n);
            }
        }
    }
    if !failed.is_empty() {
        println!("\nFAILED: {}", failed.join(" "));
    }
    Ok(if failed.is_empty() { 0 } else { 1 })
}
