//! NFUA Security (`nfua-security`) — native Rust X11 Security Center.
//!
//! 100% 1:1 CLI, IPC, safety-gate, check, and visual parity with `nfua-security`.

mod app;
mod checks;
mod icons;
mod launch;
mod probes;
mod render;
mod safety;
mod settings;

use nfua_common_rs::cli;
use nfua_common_rs::i18n;
use nfua_common_rs::ipc::{self, AskResult};
use serde_json::{json, Map, Value};
use std::env;
use std::path::PathBuf;
use std::time::Duration;

const HELP_TEXT: &str = "\
Security (NFUA OS): whether this PC is protected, one tile per area, each opening the app
that owns the fix. It reads only; it changes nothing on the system itself.

    nfua-security                       open the window (home page)
    nfua-security --page AREA           open it at one area's page
    nfua-security --standalone          open an isolated window (no single-instance handover)
    nfua-security --list --json         every check (the tiles as JSON); --area AREA[,AREA] for some
    nfua-security --summary --json      the headline only (state, counts)
    nfua-security --plan open AREA      what the area's button would open (dry run, JSON)
    nfua-security --status | --get KEY | --set KEY=VALUE [...] | --keys
    nfua-security --quit | --version

AREA: firewall, updates, restore, backup, encryption, secureboot, account, firmware, antivirus, mitigations.
Opening an app and saving settings are refused from an automation session (the plan still prints).
Exit code of --list / --summary: 0 protected, 1 something to look at, 2 usage error.";

fn fail(msg: &str, rc: i32) -> i32 {
    eprintln!("{}: {msg}", settings::APP);
    rc
}

fn dump_json(v: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(v).unwrap_or_else(|_| "{}".into())
    );
}

fn opt_value(args: &[String], flag: &str) -> Result<Option<String>, i32> {
    if let Some(pos) = args.iter().position(|a| a == flag) {
        let Some(val) = args.get(pos + 1) else {
            return Err(fail(&format!("{flag} needs a value"), cli::USAGE));
        };
        Ok(Some(val.clone()))
    } else {
        Ok(None)
    }
}

fn parse_areas_arg(args: &[String]) -> Result<Option<Vec<String>>, i32> {
    let Some(raw) = opt_value(args, "--area")? else {
        return Ok(None);
    };
    let names: Vec<String> = raw
        .split(',')
        .map(|x| x.trim().to_string())
        .filter(|x| !x.is_empty())
        .collect();
    let bad: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|x| !checks::is_valid_area(x))
        .collect();
    if !bad.is_empty() {
        return Err(fail(
            &format!(
                "unknown area {} (known: {})",
                bad.join(", "),
                checks::ORDER.join(", ")
            ),
            cli::USAGE,
        ));
    }
    Ok(Some(names))
}

fn handle_status(sock: &std::path::Path) -> i32 {
    if let AskResult::Reply(r) = ipc::ask(sock, "STATUS", Duration::from_millis(800)) {
        if let Ok(v) = serde_json::from_str::<Value>(&r) {
            dump_json(&v);
            return cli::OK;
        }
    }
    let mut st = Map::new();
    match ipc::lock_pid(settings::APP) {
        Some(pid) => {
            st.insert("running".into(), json!(true));
            st.insert("pid".into(), json!(pid));
            st.insert("answering".into(), json!(false));
        }
        None => {
            st.insert("running".into(), json!(false));
            st.insert("pid".into(), json!(0));
        }
    }
    for (k, v) in settings::stopped_state() {
        st.insert(k, v);
    }
    st.insert(
        "settings".into(),
        Value::Object(settings::effective_map()),
    );
    dump_json(&Value::Object(st));
    cli::OK
}

fn handle_get(args: &[String], sock: &std::path::Path) -> i32 {
    if args.len() != 2 {
        return fail(&format!("usage: {} --get KEY", settings::APP), cli::USAGE);
    }
    let key = args[1].as_str();
    if !matches!(key, "dismissed" | "theme") {
        return fail(
            &format!("unknown key {key:?} (known: dismissed, theme)"),
            cli::REFUSED,
        );
    }
    if let AskResult::Reply(r) = ipc::ask(sock, &format!("GET {key}"), Duration::from_millis(800)) {
        if let Some(rest) = r.strip_prefix("OK ") {
            println!("{rest}");
            return cli::OK;
        }
        if let Some(err) = r.strip_prefix("ERR ") {
            return fail(err, cli::REFUSED);
        }
    }
    let eff = settings::effective_map();
    let val = eff.get(key).cloned().unwrap_or(Value::Null);
    println!(
        "{}",
        serde_json::to_string(&val).unwrap_or_else(|_| "null".into())
    );
    cli::OK
}

fn parse_set_pairs(rest: &[String]) -> Result<Map<String, Value>, String> {
    if rest.is_empty() {
        return Err(format!("usage: {} --set KEY=VALUE [...]", settings::APP));
    }
    let mut pairs = Map::new();
    if rest.len() == 2 && !rest[0].contains('=') {
        let key = rest[0].clone();
        let val = Value::String(rest[1].clone());
        pairs.insert(key, val);
        return Ok(pairs);
    }
    for arg in rest {
        let Some((k, v)) = arg.split_once('=') else {
            return Err(format!("usage: {} --set KEY=VALUE [...]", settings::APP));
        };
        pairs.insert(k.to_string(), Value::String(v.to_string()));
    }
    Ok(pairs)
}

fn handle_set(args: &[String], sock: &std::path::Path) -> i32 {
    if let Some(why) = safety::gate() {
        dump_json(&json!({"done": false, "why": why}));
        return cli::REFUSED;
    }
    let pairs = match parse_set_pairs(&args[1..]) {
        Ok(p) => p,
        Err(msg) => return fail(&msg, cli::USAGE),
    };

    // Validate before touching socket or disk (all-or-nothing), resolving bare area names
    // to exact warning fingerprints so wildcards never hide future warnings.
    let probe = probes::Probe::new();
    let mut validated = Map::new();
    for (k, v) in &pairs {
        let parsed_res = if k == "dismissed" {
            settings::resolve_dismissed_value(v, |area| {
                let t = checks::run_one(area, &probe);
                matches!(
                    t.state.as_str(),
                    checks::WARN | checks::OFF | checks::UNKNOWN
                )
                .then(|| checks::fingerprint(&t))
            })
            .map_err(|e| format!("dismissed: {e}"))
        } else {
            settings::parse_key(k, v)
        };
        match parsed_res {
            Ok(parsed) => {
                validated.insert(k.clone(), parsed);
            }
            Err(e) => return fail(&e, cli::REFUSED),
        }
    }

    // If a live window is running, send via IPC so it updates live immediately!
    let msg = if validated.len() == 1 {
        let (k, v) = validated.iter().next().unwrap();
        format!(
            "SET {k} {}",
            serde_json::to_string(v).unwrap_or_else(|_| "null".into())
        )
    } else {
        format!(
            "SETMANY {}",
            serde_json::to_string(&Value::Object(validated.clone()))
                .unwrap_or_else(|_| "{}".into())
        )
    };
    match ipc::ask(sock, &msg, Duration::from_secs(3)) {
        AskResult::Reply(r) => {
            if let Some(ok_val) = r.strip_prefix("OK ") {
                println!("{ok_val}");
                return cli::OK;
            }
            if let Some(err) = r.strip_prefix("ERR ") {
                dump_json(&json!({"done": false, "why": err}));
                return cli::REFUSED;
            }
        }
        AskResult::NoReply => {
            return fail("the open window did not answer", cli::REFUSED);
        }
        AskResult::NoServer => {}
    }

    match settings::save_changes(&validated) {
        Ok(saved) => {
            if saved.len() == 1 {
                let v = saved.values().next().unwrap();
                println!(
                    "{}",
                    serde_json::to_string(v).unwrap_or_else(|_| "null".into())
                );
            } else {
                dump_json(&Value::Object(saved));
            }
            cli::OK
        }
        Err(e) => fail(&e, cli::REFUSED),
    }
}

fn run(args: &[String]) -> i32 {
    let _ = i18n::reload_active_locale();
    if let Some(first) = args.first().map(String::as_str) {
        if first == "--help" || first == "-h" {
            println!("{HELP_TEXT}");
            return cli::OK;
        }
        if first == "--version" || first == "-V" {
            println!("{} {}", settings::APP, settings::VERSION);
            return cli::OK;
        }
        if first == "--keys" {
            if args.len() == 1 {
                println!("{}", settings::markdown_table());
                return cli::OK;
            }
            if args.len() == 2 && args[1] == "--json" {
                dump_json(&settings::keys_json());
                return cli::OK;
            }
            return fail(&format!("usage: {} --keys [--json]", settings::APP), cli::USAGE);
        }
    }

    let sock = ipc::socket_path(settings::APP, false);

    if let Some(first) = args.first().map(String::as_str) {
        match first {
            "--status" => return handle_status(&sock),
            "--get" => return handle_get(args, &sock),
            "--set" => return handle_set(args, &sock),
            "--do" => {
                if let Some(why) = safety::gate() {
                    dump_json(&json!({"done": false, "why": why}));
                    return cli::REFUSED;
                }
                return fail("no actions defined", cli::REFUSED);
            }
            "--quit" => {
                let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
                return cli::OK;
            }
            "--plan" => {
                if args.get(1).map(String::as_str) != Some("open") || args.len() < 3 {
                    return fail("--plan open AREA", cli::USAGE);
                }
                let area = args[2].as_str();
                if !checks::is_valid_area(area) {
                    return fail(&format!("unknown area {area}"), cli::USAGE);
                }
                let probe = probes::Probe::new();
                let tile = checks::run_one(area, &probe);
                dump_json(&launch::plan(&tile, &probe));
                return cli::OK;
            }
            _ => {}
        }
    }

    let has_list = args.iter().any(|a| a == "--list");
    let has_summary = args.iter().any(|a| a == "--summary");
    if has_list || has_summary {
        if !args.iter().any(|a| a == "--json") {
            let which = if has_list { "--list" } else { "--summary" };
            return fail(&format!("{which} needs --json (the only output form)"), cli::USAGE);
        }
        let areas = match parse_areas_arg(args) {
            Ok(a) => a,
            Err(rc) => return rc,
        };
        let probe = probes::Probe::new();
        let mut tiles = checks::run_all(areas.as_deref(), &probe, |_| {});
        let dis = settings::load().dismissed;
        checks::apply_dismissed(&mut tiles, &dis);
        let s = checks::summary(&tiles);
        if has_list {
            dump_json(&json!({"summary": s, "tiles": tiles}));
        } else {
            dump_json(&json!(s));
        }
        return if s.state == checks::GOOD { 0 } else { 1 };
    }

    // Parse GUI options: --page AREA, --standalone, --shot PATH, --theme light|dark|follow
    let mut page = String::new();
    let mut standalone = false;
    let mut shot_path: Option<PathBuf> = None;
    let mut theme_override: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--page" => {
                let Some(val) = args.get(i + 1) else {
                    return fail("--page needs a value", cli::USAGE);
                };
                page = val.clone();
                i += 2;
            }
            "--standalone" => {
                standalone = true;
                i += 1;
            }
            "--shot" => {
                let Some(val) = args.get(i + 1) else {
                    return fail("--shot needs a path", cli::USAGE);
                };
                shot_path = Some(PathBuf::from(val));
                i += 2;
            }
            "--theme" => {
                let Some(val) = args.get(i + 1) else {
                    return fail("--theme needs a value", cli::USAGE);
                };
                match settings::parse_theme(&Value::String(val.clone())) {
                    Ok(t) => theme_override = Some(t),
                    Err(e) => return fail(&format!("theme: {e}"), cli::USAGE),
                }
                i += 2;
            }
            other if other.starts_with('-') => {
                return fail(&format!("unknown argument {other} (see --help)"), cli::USAGE);
            }
            _ => {
                i += 1;
            }
        }
    }

    if !page.is_empty() && page != "home" && !checks::is_valid_area(&page) {
        return fail(
            &format!("unknown page {page} (home, {})", checks::ORDER.join(", ")),
            cli::USAGE,
        );
    }

    // Fast path: hand over to existing open window unless --standalone or --shot
    if !standalone && shot_path.is_none() {
        let msg = if page.is_empty() {
            "SHOW".to_string()
        } else {
            format!("SHOW\t{page}")
        };
        match ipc::ask(&sock, &msg, Duration::from_secs(5)) {
            AskResult::Reply(r) if !r.is_empty() => return cli::OK,
            AskResult::NoReply => {
                return fail(
                    &format!("the open {} window does not answer", settings::APP),
                    cli::REFUSED,
                );
            }
            _ => {}
        }
    }

    app::run_gui(app::GuiOptions {
        initial_page: page,
        standalone,
        shot_path,
        theme_override,
    })
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let args: Vec<String> = env::args().skip(1).collect();
    std::process::exit(run(&args));
}
