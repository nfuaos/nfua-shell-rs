//! NFUA OS Task Scheduler (`nfua-tasksched-rs`) — 1:1 native Rust rewrite of `nfua-tasksched`.

mod dialogs;
mod i18n;
mod model;
mod sched;
mod theme_ts;
mod ui;
mod units;
mod wake;

use nfua_common_rs::cli;
use nfua_common_rs::config;
use nfua_common_rs::ipc::{self, AskResult};
use nfua_common_rs::theme::{self, ThemeTarget};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::env;
use std::io;
use std::path::PathBuf;
use std::time::Duration;
use ui::{EmbedSpec, RunOptions};

const HELP_TEXT: &str = "\
Task Scheduler for NFUA OS.

    nfua-tasksched                      open Task Scheduler, or bring the open window to the front
    nfua-tasksched --select TASK        open it on a task (name, unit or id)
    nfua-tasksched --list [--json]      every task with its folder, status, triggers, next / last
                                        run and last result (no window; read-only)
    nfua-tasksched --create OPTIONS --dry-run
                                        print the unit files Create Task WOULD write (nothing
                                        is written; safe for scripts and sessions)
    nfua-tasksched --create OPTIONS     open the Create Task dialog filled in: the task is made
                                        only when the user presses OK
    nfua-tasksched --status             JSON: running, pid, task counts per folder, theme fields
    nfua-tasksched --get KEY | --set KEY=VALUE | --do refresh
    nfua-tasksched --keys [--json]      describe setting and action keys
    nfua-tasksched --quit               close the open window
    nfua-tasksched --embed-into SLOT [--embed-top TOP]
                                        embed inside Computer Management
    nfua-tasksched --standalone         run without single-instance lock or socket server

--create OPTIONS: --name NAME --program PATH [--arguments TEXT] [--start-in DIR]
    [--description TEXT] [--trigger daily|weekly|monthly|once|boot|logon] [--time HH:MM]
    [--days Mon,Fri] [--months 1,7] [--monthdays 1,15,last] [--date YYYY-MM-DD] [--delay SPAN]
    [--repeat SPAN] [--random-delay SPAN] [--timeout SPAN] [--no-persistent] [--ac-power]
    [--disabled]                                 (SPAN as systemd writes it: 30s, 15min, 1h)";

const CREATE_VALUES: &[&str] = &[
    "name",
    "program",
    "arguments",
    "start-in",
    "description",
    "trigger",
    "time",
    "days",
    "months",
    "monthdays",
    "date",
    "delay",
    "repeat",
    "random-delay",
    "timeout",
    "author",
];

const CREATE_FLAGS: &[&str] = &["no-persistent", "ac-power", "disabled", "dry-run"];

fn parse_u32_auto(s: &str) -> Option<u32> {
    let t = s.trim();
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok()
    } else {
        t.parse::<u32>().ok()
    }
}

fn strip_embed_args(args: &mut Vec<String>) -> Result<Option<EmbedSpec>, String> {
    let mut slot: Option<u32> = None;
    let mut top: u32 = 0;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--" {
            break;
        }
        let arg = args[i].clone();
        let (name, eq_val) = match arg.split_once('=') {
            Some((k, v)) => (k.to_string(), Some(v.to_string())),
            None => (arg, None),
        };
        if name == "--embed-into" || name == "--embed-top" {
            let val_str = if let Some(v) = eq_val {
                args.remove(i);
                v
            } else {
                if i + 1 >= args.len() {
                    return Err(format!("{name} needs a window id"));
                }
                let v = args[i + 1].clone();
                args.drain(i..=i + 1);
                v
            };
            let id = parse_u32_auto(&val_str)
                .filter(|&v| v > 0)
                .ok_or_else(|| format!("{name}: bad window id {val_str:?}"))?;
            if name == "--embed-into" {
                slot = Some(id);
            } else {
                top = id;
            }
            continue;
        }
        i += 1;
    }
    Ok(slot.map(|s| EmbedSpec { slot: s, top }))
}

fn parse_create_args(args: &[String]) -> Result<(BTreeMap<String, String>, bool), String> {
    let mut opts = BTreeMap::new();
    let mut dry_run = false;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let Some(k_raw) = a.strip_prefix("--") else {
            return Err(format!("unexpected {a:?}"));
        };
        if let Some((k, v)) = k_raw.split_once('=') {
            if !CREATE_VALUES.contains(&k) {
                return Err(format!("unknown option --{k}"));
            }
            opts.insert(k.to_string(), v.to_string());
        } else if CREATE_FLAGS.contains(&k_raw) {
            if k_raw == "dry-run" {
                dry_run = true;
            } else {
                opts.insert(k_raw.to_string(), "1".to_string());
            }
        } else if CREATE_VALUES.contains(&k_raw) {
            if i + 1 >= args.len() {
                return Err(format!("--{k_raw} needs a value"));
            }
            opts.insert(k_raw.to_string(), args[i + 1].clone());
            i += 1;
        } else {
            return Err(format!("unknown option --{k_raw}"));
        }
        i += 1;
    }
    Ok((opts, dry_run))
}

fn stopped_state() -> Map<String, Value> {
    let mut st = Map::new();
    st.insert("visible".into(), json!(false));
    let settings = config::read(&model::settings_path());
    let pin = settings
        .get("theme")
        .and_then(Value::as_str)
        .unwrap_or("follow");
    let mut tf = theme::status_fields(ThemeTarget::Apps);
    let snap = theme::current_theme();
    let eff = match pin {
        "dark" => "dark",
        "light" => "light",
        _ => snap.mode(ThemeTarget::Apps).as_str(),
    };
    tf.insert("theme".into(), json!(eff));
    tf.insert("mode".into(), json!(eff));
    tf.insert("theme_setting".into(), json!(pin));
    tf.insert("has_light".into(), json!(true));
    for (k, v) in tf {
        st.insert(k, v);
    }
    let tools = model::Tools::new();
    st.insert("counts".into(), Value::Object(model::quick_counts(&tools)));
    st
}

fn list_tasks(as_json: bool) -> i32 {
    let tools = model::Tools::new();
    let snap = model::scan(&tools);
    if as_json {
        let tasks_json: Vec<Value> = snap.tasks.iter().map(model::Task::as_json).collect();
        let payload = json!({
            "counts": snap.counts(),
            "errors": snap.errors,
            "tasks": tasks_json,
        });
        println!("{}", serde_json::to_string_pretty(&payload).unwrap_or_default());
        return 0;
    }
    let by_folder = snap.by_folder();
    for folder in model::FOLDERS {
        let heading = if folder.is_empty() {
            "\\ (Task Scheduler Library)".to_string()
        } else {
            format!("\\{folder}")
        };
        println!("{heading}");
        if let Some(tasks) = by_folder.get(folder) {
            for t in tasks {
                let nr = if t.next_run.is_some() {
                    sched::format_datetime(t.next_run)
                } else {
                    "-".to_string()
                };
                let lr = if t.last_run.is_some() {
                    sched::format_datetime(t.last_run)
                } else {
                    "-".to_string()
                };
                let short_name: String = t.name.chars().take(34).collect();
                println!(
                    "  {:<34} {:<8} next {:<20} last {:<20} {}",
                    short_name, t.status, nr, lr, t.last_result
                );
                println!("      {}", t.trigger_text());
            }
        }
    }
    for e in &snap.errors {
        eprintln!("error: {e}");
    }
    0
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::Termination::report(())
}

fn __nfua_orig_main() {
    crate::i18n::reload();
    // `env::args()` panics on a non-UTF-8 argument; decode lossily instead.
    let mut args: Vec<String> = env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let embed = match strip_embed_args(&mut args) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("{}: {e}", units::APP);
            std::process::exit(2);
        }
    };

    if matches!(args.first().map(String::as_str), Some("--help" | "-h")) {
        println!("{HELP_TEXT}");
        std::process::exit(0);
    }

    let sock = ipc::socket_path(units::APP, false);
    let keys = ui::build_keys();

    // CLI hook flags (--status, --get, --set, --do, --keys)
    if let Some(first) = args.first().map(String::as_str) {
        if cli::HOOKS.contains(&first) {
            let mut stdout = io::stdout();
            let mut stderr = io::stderr();
            if let Some(rc) = cli::run_hooks(
                &args,
                units::APP,
                &keys,
                Some(&sock),
                &model::settings_path(),
                true,
                stopped_state,
                || ipc::lock_pid(units::APP),
                &mut stdout,
                &mut stderr,
            ) {
                std::process::exit(rc);
            }
        }
    }

    if args.first().map(String::as_str) == Some("--list") {
        let as_json = args[1..].iter().any(|a| a == "--json");
        std::process::exit(list_tasks(as_json));
    }

    if args.first().map(String::as_str) == Some("--quit") {
        let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(3));
        std::process::exit(0);
    }

    // Parse remaining GUI/test flags
    let mut standalone = false;
    let mut theme_override: Option<String> = None;
    let mut shot_path: Option<PathBuf> = None;
    let mut shot_create_path: Option<PathBuf> = None;
    let mut select: Option<String> = None;
    let mut create: Option<units::TaskSpec> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--standalone" => {
                standalone = true;
                i += 1;
            }
            "--theme" => {
                if i + 1 >= args.len() {
                    eprintln!("{}: --theme needs dark|light", units::APP);
                    std::process::exit(2);
                }
                theme_override = Some(args[i + 1].clone());
                i += 2;
            }
            "--shot" => {
                if i + 1 >= args.len() {
                    eprintln!("{}: --shot needs a path", units::APP);
                    std::process::exit(2);
                }
                shot_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--shot-create" => {
                if i + 1 >= args.len() {
                    eprintln!("{}: --shot-create needs a path", units::APP);
                    std::process::exit(2);
                }
                shot_create_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--select" => {
                if i + 1 >= args.len() {
                    eprintln!("{}: --select needs a task name", units::APP);
                    std::process::exit(2);
                }
                select = Some(args[i + 1].clone());
                i += 2;
            }
            "--create" => {
                // Collect remaining options for --create (stop before --shot/--shot-create/--theme/--standalone)
                let mut create_slice = Vec::new();
                i += 1;
                while i < args.len()
                    && !matches!(
                        args[i].as_str(),
                        "--standalone" | "--theme" | "--shot" | "--shot-create" | "--select"
                    )
                {
                    create_slice.push(args[i].clone());
                    i += 1;
                }
                let (opts, dry) = match parse_create_args(&create_slice) {
                    Ok(v) => v,
                    Err(e) => {
                        eprintln!("{}: {e}", units::APP);
                        std::process::exit(2);
                    }
                };
                let spec = match units::spec_from_args(&opts) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("{}: {e}", units::APP);
                        std::process::exit(2);
                    }
                };
                if dry {
                    match model::dry_run(&spec) {
                        Ok(files) => {
                            for (p, txt) in files {
                                println!("# ---- {} (would be written; nothing was)", p.display());
                                println!("{txt}");
                            }
                            std::process::exit(0);
                        }
                        Err(e) => {
                            eprintln!("{}: {e}", units::APP);
                            std::process::exit(2);
                        }
                    }
                }
                create = Some(spec);
            }
            other => {
                eprintln!("{}: unknown argument {other} (see --help)", units::APP);
                std::process::exit(2);
            }
        }
    }

    // Single-instance hand-over when not embedded / standalone / screenshot
    if embed.is_none() && !standalone && shot_path.is_none() && shot_create_path.is_none() {
        let line = if let Some(ref sel) = select {
            format!("SELECT\t{sel}")
        } else if let Some(ref sp) = create {
            format!("CREATE\t{}", serde_json::to_string(sp).unwrap_or_default())
        } else {
            "SHOW".to_string()
        };
        match ipc::ask(&sock, &line, Duration::from_secs(5)) {
            AskResult::Reply(r) => {
                if let Some(err) = r.strip_prefix("ERR ") {
                    eprintln!("{}: {err}", units::APP);
                    std::process::exit(1);
                }
                std::process::exit(0);
            }
            AskResult::NoReply => {
                eprintln!("{}: the open Task Scheduler does not answer", units::APP);
                std::process::exit(1);
            }
            AskResult::NoServer => {}
        }
    }

    let opts = RunOptions {
        select,
        create,
        embed,
        standalone,
        theme_override,
        shot_path,
        shot_create_path,
    };
    std::process::exit(ui::run_gui(opts));
}
