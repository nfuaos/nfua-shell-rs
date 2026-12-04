//! Command-line interface matching `run.py` 1:1.
//!
//! Supported modes:
//! - `--keys [--json]`
//! - `--help` | `-h`
//! - `--profile list|show NAME|status|apply NAME|undo [--dry-run] [--yes] [--now] [--json]`
//! - `--check [--no-live] [--no-wait]`
//! - `--set ID on|off [--now] [--yes]`
//! - `--get ID`
//! - `--status [--json]`
//! - `--standalone` (opens the standalone GUI window)

use crate::engine::{self, Engine};
use crate::profiles;
use nfua_common_rs::theme::{self, ThemeTarget};
use serde_json::{json, Map, Value};
use std::env;
use std::thread;
use std::time::Duration;

const HELP_TEXT: &str = "\
NFUA Startup: switch the custom login items on and off.

    nfua-startup              open the window
    nfua-startup --standalone open the standalone window
    nfua-startup --check      login check: re-apply saved choices, then (after 30 s) record start costs
    nfua-startup --status     print the inventory as text (strictly read-only)
    nfua-startup --status --json   the same as JSON (strictly read-only)
    nfua-startup --get ID     print on / off (read-only)
    nfua-startup --set ID on|off [--now] [--yes]
                        switch one item like the window's Save (--now = Save and apply now);
                        anything the window would ask about first needs --yes
    nfua-startup --keys [--json]   the keys --get / --set take (the item ids, each on / off);
                        read-only, no window and no display
    nfua-startup --profile list [--json]          the session profiles with a memory estimate (read-only)
    nfua-startup --profile show NAME [--json]     what NAME changes here, item by item (read-only)
    nfua-startup --profile status [--json]        current profile, the hardware recommendation, undo (read-only)
    nfua-startup --profile apply NAME [--dry-run] [--yes] [--now]
                        back up the current choices, then switch to NAME (full, balanced, low-ram, headless);
                        essential / warned items need --yes, as with --set; --dry-run changes nothing
    nfua-startup --profile undo [--dry-run] [--yes] [--now]
                        back to exactly the choices saved by the last apply
    nfua-startup --help | -h  this text (no window)";

const KNOWN: &[&str] = &[
    "--keys",
    "--json",
    "--check",
    "--no-live",
    "--no-wait",
    "--set",
    "--now",
    "--yes",
    "--get",
    "--status",
    "--profile",
    "--dry-run",
    "--standalone",
];

pub enum CliAction {
    Exit(i32),
    LaunchGui,
}

fn fmt_mb(b: Option<u64>) -> String {
    match b {
        None => "-".into(),
        Some(v) => format!("{} MB", (v as f64 / 1048576.0).round() as u64),
    }
}

pub fn status_json(e: &mut Engine) -> Value {
    let st = e.status();
    let mut rows = Vec::new();
    for it in &e.items {
        let s = &st[&it.id];
        let pids: Vec<u32> = s.pids.iter().map(|p| p.pid).collect();
        let pss: u64 = s.total_pss();
        let saved_choice = e
            .cfg
            .get("choices")
            .and_then(|v| v.get(&it.id))
            .cloned()
            .unwrap_or(Value::Null);
        rows.push(json!({
            "id": it.id,
            "name": it.name,
            "group": it.group,
            "kind": it.kind.as_str(),
            "owner": it.owner,
            "on": s.on_disk,
            "saved_choice": saved_choice,
            "running": !s.pids.is_empty(),
            "pids": pids,
            "pss": pss,
            "next_run": s.next,
            "only": s.only,
            "essential": it.essential,
            "off_means": it.off_means,
            "confirm": it.confirm.as_deref().unwrap_or(""),
            "warn": it.warn.as_deref().unwrap_or(""),
            "warn_on": it.warn_on.as_deref().unwrap_or(""),
            "user_catalog": it.user,
        }));
    }
    let hidden: Vec<Value> = e
        .gone
        .iter()
        .map(|it| json!({ "id": it.id, "name": it.name, "reason": "program removed" }))
        .collect();
    let prof = profiles::status(e, None).summary_json();
    let t_fields = theme::status_fields(ThemeTarget::Apps);
    let mut out = Map::new();
    out.insert("items".into(), Value::Array(rows));
    out.insert("hidden".into(), Value::Array(hidden));
    out.insert(
        "desktop".into(),
        if e.p.desktop.is_empty() {
            Value::Null
        } else {
            json!(e.p.desktop)
        },
    );
    out.insert("profile".into(), prof);
    out.insert(
        "user_catalog".into(),
        json!({
            "file": e.catalog.user_file.to_string_lossy(),
            "exists": e.catalog.user_file.exists(),
            "items": e.catalog.user_ids,
            "errors": e.catalog.errors,
        }),
    );
    for (k, v) in t_fields {
        out.insert(k, v);
    }
    Value::Object(out)
}

fn cmd_keys(args: &[String]) -> i32 {
    let idx = args.iter().position(|a| a == "--keys").unwrap();
    let rest = &args[idx + 1..];
    let want_json = rest == ["--json"];
    if !(rest.is_empty() || want_json) || args.len() != rest.len() + 1 {
        eprintln!("usage: nfua-startup --keys [--json]");
        return 2;
    }
    let mut e = match Engine::new(true) {
        Ok(e) => e,
        Err(err) => {
            eprintln!("nfua-startup: {err}");
            return 1;
        }
    };
    let items = e.items.clone();
    let mut keys = Vec::new();
    for it in &items {
        let def = e
            .cfg
            .get("defaults")
            .and_then(|v| v.get(&it.id))
            .and_then(|v| v.as_bool())
            .unwrap_or_else(|| e.enabled_on_disk(it));
        keys.push((it.id.clone(), def, format!("{} ({})", it.name, it.group)));
    }
    if want_json {
        let mut obj = Map::new();
        for (id, def, help) in keys {
            obj.insert(
                id,
                json!({
                    "kind": "bool",
                    "default": def,
                    "help": help,
                    "takes": "on | off",
                }),
            );
        }
        println!("{}", serde_json::to_string_pretty(&Value::Object(obj)).unwrap());
    } else {
        println!("| Key | Takes | Default | Meaning |");
        println!("|---|---|---|---|");
        for (id, def, help) in keys {
            println!(
                "| `{id}` | `on` / `off` | `{}` | {help} |",
                if def { "on" } else { "off" }
            );
        }
    }
    0
}

fn cmd_set(args: &[String]) -> i32 {
    let idx = args.iter().position(|a| a == "--set").unwrap();
    let rest: Vec<&str> = args[idx + 1..]
        .iter()
        .filter(|a| !a.starts_with("--"))
        .map(String::as_str)
        .collect();
    if rest.len() != 2 || !matches!(rest[1], "on" | "off") {
        eprintln!("usage: nfua-startup --set ID on|off [--now] [--yes]");
        return 2;
    }
    let iid = rest[0];
    let on = rest[1] == "on";
    let live = args.iter().any(|a| a == "--now");
    let yes = args.iter().any(|a| a == "--yes");

    let mut e = match Engine::new(false) {
        Ok(e) => e,
        Err(err) => {
            eprintln!("nfua-startup: {err}");
            return 1;
        }
    };
    e.interactive = true;
    let it = match e.item(iid) {
        Ok(it) => it.clone(),
        Err(err) => {
            eprintln!("{iid}: {err}");
            return 2;
        }
    };
    let ask = engine::asks_first(&it, on, live);
    if !ask.is_empty() && !yes {
        eprintln!(
            "{iid}: not changed; the window asks first:\n  {}\nRun again with --yes to go ahead.",
            ask.join("\n  ")
        );
        return 3;
    }
    let report = e.apply(&[(iid.to_string(), on)], live);
    let msgs: Vec<String> = report.iter().map(|(_, m)| m.clone()).collect();
    if msgs.is_empty() {
        println!("{iid}: already {}", rest[1]);
    } else {
        println!("{}", msgs.join("; "));
    }
    if msgs.iter().any(|m| m.starts_with("failed")) {
        1
    } else {
        0
    }
}

fn cmd_profile(args: &[String]) -> i32 {
    let idx = args.iter().position(|a| a == "--profile").unwrap();
    let before_words = args[..idx].iter().any(|a| !a.starts_with("--"));
    let rest = &args[idx + 1..];
    let words: Vec<&str> = rest
        .iter()
        .filter(|a| !a.starts_with("--"))
        .map(String::as_str)
        .collect();
    let flags: Vec<&str> = args
        .iter()
        .filter(|a| a.starts_with("--") && a.as_str() != "--profile")
        .map(String::as_str)
        .collect();
    let usage = "usage: nfua-startup --profile list|show NAME|status|apply NAME [--dry-run] [--yes] [--now]|undo [--dry-run] [--yes] [--now]";
    let Some(&sub) = words.first() else {
        eprintln!("{usage}");
        return 2;
    };
    let (nwords, allowed): (usize, &[&str]) = match sub {
        "list" => (1, &["--json"]),
        "show" => (2, &["--json"]),
        "status" => (1, &["--json"]),
        "apply" => (2, &["--dry-run", "--yes", "--now", "--json"]),
        "undo" => (1, &["--dry-run", "--yes", "--now", "--json"]),
        _ => {
            eprintln!("{usage}");
            return 2;
        }
    };
    if before_words || words.len() != nwords || flags.iter().any(|f| !allowed.contains(f)) {
        eprintln!("{usage}");
        return 2;
    }

    let want_json = flags.contains(&"--json");
    let dry_run = flags.contains(&"--dry-run");
    let yes = flags.contains(&"--yes");
    let live = flags.contains(&"--now");

    let resolved_name = if matches!(sub, "show" | "apply") {
        match profiles::resolve(words[1]) {
            Ok(n) => Some(n),
            Err(err) => {
                eprintln!("nfua-startup: {err}");
                return 2;
            }
        }
    } else {
        None
    };

    let writes = matches!(sub, "apply" | "undo") && !dry_run;
    let mut e = match Engine::new(!writes) {
        Ok(e) => e,
        Err(err) => {
            eprintln!("nfua-startup: {err}");
            return 1;
        }
    };
    e.interactive = writes;

    match sub {
        "list" => {
            let fp = profiles::footprints(&mut e, None);
            let st = profiles::status(&mut e, Some(&fp));
            let ests = st.estimates.as_ref().unwrap();
            if want_json {
                let list: Vec<Value> = profiles::PROFILES
                    .iter()
                    .map(|p| {
                        json!({
                            "id": p.id,
                            "title": p.title,
                            "desc": p.desc,
                            "estimate": ests[p.id].to_json(),
                        })
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string(&json!({
                        "profiles": list,
                        "current": st.current,
                        "recommended": st.recommended,
                    }))
                    .unwrap()
                );
                return 0;
            }
            for p in profiles::PROFILES {
                let est = &ests[p.id];
                let mark = format!(
                    "{}{}",
                    if p.id == st.current { "*" } else { " " },
                    if p.id == st.recommended { "R" } else { " " }
                );
                let tgt = est
                    .target_mb
                    .map(|t| format!(" (target under {t} MB)"))
                    .unwrap_or_default();
                println!(
                    "{mark} {:9} {:16} ~{} MB idle shell{tgt}",
                    p.id, p.title, est.mb
                );
            }
            println!(
                "* = current, R = recommended for this computer. Estimates: the shell's own items as measured now on this computer (nfua-startup --profile show NAME for each item)."
            );
            0
        }
        "status" => {
            let st = profiles::status(&mut e, None);
            if want_json {
                println!("{}", serde_json::to_string(&st.to_json()).unwrap());
                return 0;
            }
            let applied_tail = match &st.applied {
                Some(ap) if ap != &st.current => format!(" (last applied: {})", profiles::title(ap)),
                _ => String::new(),
            };
            println!("current profile: {}{applied_tail}", profiles::title(&st.current));
            let reasons = if st.reasons.is_empty() {
                "no hints".into()
            } else {
                st.reasons.join("; ")
            };
            println!(
                "recommended here: {} ({reasons}); shown only, never applied by itself",
                profiles::title(st.recommended)
            );
            if let Some(ref od) = st.outdated {
                let names: Vec<String> = od.items.iter().map(|i| e.name_of(i)).collect();
                println!(
                    "{} changed since it was applied here: apply it again (nfua-startup --profile apply {}) to turn back on: {}",
                    profiles::title(&od.profile),
                    od.profile,
                    names.join(", ")
                );
            }
            if let Some(ref u) = st.undo {
                println!(
                    "undo: back to {} (before {} on {}; {} backup(s))",
                    profiles::title(&u.to),
                    profiles::title(&u.profile),
                    u.time,
                    st.backups
                );
            } else {
                println!("undo: nothing to undo");
            }
            0
        }
        "show" => {
            let name = resolved_name.unwrap();
            let d = profiles::describe_json(&mut e, name);
            if want_json {
                println!("{}", serde_json::to_string(&d).unwrap());
                return 0;
            }
            println!(
                "{} ({}): {}",
                d["title"].as_str().unwrap_or(""),
                d["id"].as_str().unwrap_or(""),
                d["desc"].as_str().unwrap_or("")
            );
            let mut listed = Vec::new();
            if let Some(arr) = d["items"].as_array() {
                for r in arr {
                    let id = r["id"].as_str().unwrap_or("");
                    listed.push(id.to_string());
                    let now_on = r["now"].as_bool().unwrap_or(false);
                    let prof_on = r["profile"].as_bool().unwrap_or(false);
                    let ch = if now_on == prof_on { "" } else { "  <- changes" };
                    let ess = if r["asks"].as_array().map(|a| !a.is_empty()).unwrap_or(false) {
                        "  [asks first]"
                    } else {
                        ""
                    };
                    println!(
                        "  {} {:18} now {}  {:>7} ({})  {}{ch}{ess}",
                        if prof_on { "on " } else { "off" },
                        id,
                        if now_on { "on " } else { "off" },
                        fmt_mb(r["mem"].as_u64()),
                        r["how"].as_str().unwrap_or(""),
                        r["name"].as_str().unwrap_or("")
                    );
                }
            }
            if let Some(arr) = d["keep"].as_array() {
                for k in arr {
                    let id = k["id"].as_str().unwrap_or("");
                    if !listed.iter().any(|x| x == id) {
                        println!("  kept {:17} {}", id, k["name"].as_str().unwrap_or(""));
                    }
                }
            }
            if let Some(arr) = d["not_here"].as_array() {
                for i in arr {
                    println!("  --  {:18} not installed here", i.as_str().unwrap_or(""));
                }
            }
            let est = &d["estimate"];
            let mb = est["mb"].as_i64().unwrap_or(0);
            let now_mb = est["now_mb"].as_i64().unwrap_or(0);
            let tgt_str = est["target_mb"]
                .as_i64()
                .map(|t| {
                    format!(
                        "; target under {t} MB: {}",
                        if mb < t { "met" } else { "NOT met" }
                    )
                })
                .unwrap_or_default();
            let unm: Vec<&str> = est["unmeasured"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
                .unwrap_or_default();
            let unm_str = if unm.is_empty() {
                String::new()
            } else {
                format!("; not measured (off now): {}", unm.join(", "))
            };
            println!("estimate: ~{mb} MB idle shell (now ~{now_mb} MB{tgt_str}){unm_str}");
            if let Some(notes) = d["notes"].as_array() {
                for n in notes {
                    println!("note: {}", n.as_str().unwrap_or(""));
                }
            }
            let nch = d["changes"].as_object().map(|m| m.len()).unwrap_or(0);
            println!(
                "{nch} change(s) here{}",
                if nch == 0 {
                    String::new()
                } else {
                    format!("; apply: nfua-startup --profile apply {name} (takes effect at the next login)")
                }
            );
            0
        }
        "apply" | "undo" => {
            let (ch, what) = if sub == "apply" {
                let name = resolved_name.unwrap();
                (
                    profiles::changes_for(&mut e, name, None),
                    format!("profile {}", profiles::title(name)),
                )
            } else {
                match profiles::plan_undo(&mut e) {
                    Ok((last, ch)) => {
                        let p = last.get("profile").and_then(|v| v.as_str()).unwrap_or("");
                        let from = last.get("from").and_then(|v| v.as_str()).unwrap_or("");
                        (
                            ch,
                            format!(
                                "undo of {} (back to {})",
                                profiles::title(p),
                                profiles::title(from)
                            ),
                        )
                    }
                    Err(err) => {
                        eprintln!("nfua-startup: {err}");
                        return 1;
                    }
                }
            };
            let mut ask = profiles::asks(&e, &ch);
            let lines: Vec<String> = ch
                .iter()
                .map(|(iid, on)| {
                    format!(
                        "{} {iid}  {}",
                        if *on { "on " } else { "off" },
                        e.name_of(iid)
                    )
                })
                .collect();
            if dry_run {
                println!(
                    "dry run, nothing changed: {what}: {} change(s){}",
                    ch.len(),
                    if ch.is_empty() { "" } else { ":" }
                );
                for ln in lines {
                    println!("  {ln}");
                }
                for (iid, ls) in ask {
                    println!("  asks first ({iid}): {}", ls.join(" "));
                }
                return 0;
            }
            if live {
                ask.push(("--now".into(), vec!["Applies now (starts or stops them).".into()]));
            }
            if !ask.is_empty() && !yes {
                let body: Vec<String> = ask
                    .iter()
                    .map(|(iid, ls)| format!("{iid}: {}", ls.join(" ")))
                    .collect();
                eprintln!(
                    "not changed: {what}; the window asks first:\n  {}\nRun again with --yes to go ahead.",
                    body.join("\n  ")
                );
                return 3;
            }
            let report = if sub == "apply" {
                match profiles::apply(&mut e, resolved_name.unwrap(), live) {
                    Ok((rep, ch2)) => {
                        if ch2.is_empty() {
                            println!("{what}: already in place, nothing changed");
                            return 0;
                        }
                        rep
                    }
                    Err(err) => {
                        eprintln!("nfua-startup: {err}");
                        return 1;
                    }
                }
            } else {
                match profiles::undo(&mut e, live) {
                    Ok((rep, _, _)) => rep,
                    Err(err) => {
                        eprintln!("nfua-startup: {err}");
                        return 1;
                    }
                }
            };
            let msgs: Vec<String> = report.iter().map(|(i, m)| format!("{i}: {m}")).collect();
            println!(
                "{what}: {}{}",
                if msgs.is_empty() {
                    "nothing to switch".into()
                } else {
                    msgs.join("; ")
                },
                if live {
                    ""
                } else {
                    " (takes effect at the next login)"
                }
            );
            if report.iter().any(|(_, m)| m.starts_with("failed")) {
                1
            } else {
                0
            }
        }
        _ => 2,
    }
}

pub fn dispatch(args: &[String]) -> CliAction {
    if args.iter().any(|a| a == "--keys") {
        return CliAction::Exit(cmd_keys(args));
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{HELP_TEXT}");
        return CliAction::Exit(0);
    }
    if let Some(bad) = args
        .iter()
        .find(|a| a.starts_with('-') && !KNOWN.contains(&a.as_str()))
    {
        eprintln!("nfua-startup: unknown option {bad} (see nfua-startup --help)");
        return CliAction::Exit(2);
    }
    if args.iter().any(|a| a == "--profile") {
        return CliAction::Exit(cmd_profile(args));
    }
    if args.iter().any(|a| a == "--dry-run") {
        eprintln!("nfua-startup: --dry-run goes with --profile apply / undo (see nfua-startup --help)");
        return CliAction::Exit(2);
    }
    if args.iter().any(|a| a == "--check") {
        let mut e = match Engine::new(false) {
            Ok(e) => e,
            Err(err) => {
                eprintln!("nfua-startup: {err}");
                return CliAction::Exit(1);
            }
        };
        let live = !args.iter().any(|a| a == "--no-live");
        let fixed = e.check(live);
        if fixed.is_empty() {
            println!("login check: all saved choices held");
        } else {
            println!("login check: re-applied {}", fixed.join(", "));
        }
        if !args.iter().any(|a| a == "--no-wait") {
            let secs: f64 = env::var("NFUA_STARTUP_COST_DELAY")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(30.0);
            thread::sleep(Duration::from_secs_f64(secs.max(0.0)));
            e.snapshot_costs();
        }
        return CliAction::Exit(0);
    }
    if args.iter().any(|a| a == "--set") {
        return CliAction::Exit(cmd_set(args));
    }
    if let Some(idx) = args.iter().position(|a| a == "--get") {
        let rest: Vec<&str> = args[idx + 1..]
            .iter()
            .filter(|a| !a.starts_with("--"))
            .map(String::as_str)
            .collect();
        let mut e = match Engine::new(true) {
            Ok(e) => e,
            Err(err) => {
                eprintln!("nfua-startup: {err}");
                return CliAction::Exit(1);
            }
        };
        let Some(&iid) = rest.first() else {
            eprintln!("usage: nfua-startup --get ID (unknown item id)");
            return CliAction::Exit(2);
        };
        let Ok(it) = e.item(iid).cloned() else {
            eprintln!("usage: nfua-startup --get ID (unknown item id)");
            return CliAction::Exit(2);
        };
        println!("{}", if e.enabled_on_disk(&it) { "on" } else { "off" });
        return CliAction::Exit(0);
    }
    if args.iter().any(|a| a == "--status") {
        let mut e = match Engine::new(true) {
            Ok(e) => e,
            Err(err) => {
                eprintln!("nfua-startup: {err}");
                return CliAction::Exit(1);
            }
        };
        if args.iter().any(|a| a == "--json") {
            println!("{}", serde_json::to_string(&status_json(&mut e)).unwrap());
            return CliAction::Exit(0);
        }
        let st = e.status();
        // Column wide enough for the longest id (e.g. `other:third-party-sync`), at least 18.
        let id_w = e
            .items
            .iter()
            .chain(e.gone.iter())
            .map(|it| it.id.chars().count())
            .max()
            .unwrap_or(0)
            .max(18);
        for it in &e.items {
            let Some(s) = st.get(&it.id) else {
                continue;
            };
            let run = if s.pids.is_empty() {
                "-".to_string()
            } else {
                s.pids
                    .iter()
                    .map(|p| p.pid.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            };
            let mut extra = String::new();
            if let Some(ref nxt) = s.next {
                extra.push_str(&format!("  (next {nxt})"));
            }
            if let Some(ref only) = s.only {
                extra.push_str(&format!("  [{only} only]"));
            }
            println!(
                "{} {:id_w$} {:20} pids={:12} {}{extra}",
                if s.on_disk { "on " } else { "off" },
                it.id,
                it.group,
                run,
                it.name
            );
        }
        for it in &e.gone {
            println!(
                "--  {:id_w$} {:20} hidden: program removed ({})",
                it.id, it.group, it.name
            );
        }
        println!(
            "user catalog: {} {}",
            e.catalog.user_file.display(),
            if e.catalog.user_file.exists() {
                format!("({} items)", e.catalog.user_ids.len())
            } else {
                "(none)".into()
            }
        );
        for err in &e.catalog.errors {
            println!("user catalog error: {err}");
        }
        println!(
            "desktop: {}",
            if e.p.desktop.is_empty() {
                "(not set)"
            } else {
                &e.p.desktop
            }
        );
        let t_mode = theme::current_theme().mode(ThemeTarget::Apps).as_str();
        println!("theme: {t_mode} (follows the shell's app mode)");
        return CliAction::Exit(0);
    }
    CliAction::LaunchGui
}
