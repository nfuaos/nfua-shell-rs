//! Exact 1:1 CLI parser & handlers matching `nfua_cleanup/cli.py`.

use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, Write};

use nfua_common_rs::theme::{self, ThemeTarget};
use serde_json::{json, Value};

use crate::categories;
use crate::dbus_client::{self, CleanupClient};
use crate::drives;
use crate::fmt_size::fmt_size;
use crate::gate;
use crate::model::{Ctx, APP, NAME, VERSION};
use crate::sense;

pub const USAGE: &str = "\
Command line of Disk Cleanup.

    nfua-cleanup [--drive PATH]                     the window (drive picker first when there are several)
    nfua-cleanup --scan [--json] [--drive PATH] [--system]
                                                    sizes per category, read only
    nfua-cleanup --plan [--drive PATH] [--only ID,ID] [--journal SIZE|AGE] [--kernel VERSION]...
                                                    what a clean would remove now, read only
    nfua-cleanup --list --json                      drives and categories (names, descriptions)
    nfua-cleanup --clean ID,ID [--drive PATH] [--journal ...] [--kernel ...] [--yes]
                                                    delete (asks first unless --yes; refused from automation sessions)
    nfua-cleanup --status                           JSON: version, helper installed, read-only or not
    nfua-cleanup --keys [--json]                    Storage Sense settings schema
    nfua-cleanup --get KEY                          read one Storage Sense setting
    nfua-cleanup --set KEY=VALUE                    update one Storage Sense setting
    nfua-cleanup --storage-sense [--on|--off|--dry-run|--force]
                                                    run or toggle Storage Sense
";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliMode {
    Gui,
    Scan,
    Plan,
    List,
    Clean,
    Status,
    Version,
    Keys,
    Get,
    Set,
    StorageSense,
    Help,
}

#[derive(Debug, Clone)]
pub struct ParsedArgs {
    pub mode: CliMode,
    pub json: bool,
    pub drive: Option<String>,
    pub system: bool,
    pub only: Option<Vec<String>>,
    pub journal: Option<String>,
    pub kernels: Vec<String>,
    pub yes: bool,
    pub dry_run: bool,
    pub force: bool,
    pub standalone: bool,
    pub theme_override: Option<String>,
    pub shot: Option<String>,
    pub rest: Vec<String>,
}

impl Default for ParsedArgs {
    fn default() -> Self {
        Self {
            mode: CliMode::Gui,
            json: false,
            drive: None,
            system: false,
            only: None,
            journal: None,
            kernels: Vec::new(),
            yes: false,
            dry_run: false,
            force: false,
            standalone: false,
            theme_override: None,
            shot: None,
            rest: Vec::new(),
        }
    }
}

pub fn parse_args(argv: &[String]) -> Result<ParsedArgs, i32> {
    let mut a = ParsedArgs::default();
    let mut has_mode = false;
    let mut i = 0;

    while i < argv.len() {
        let x = argv[i].as_str();
        i += 1;
        match x {
            "--help" | "-h" => {
                a.mode = CliMode::Help;
                return Ok(a);
            }
            "--scan" | "--plan" | "--list" | "--status" | "--version" | "--keys" | "--get"
            | "--set" | "--storage-sense" => {
                if has_mode {
                    return Err(2);
                }
                has_mode = true;
                a.mode = match x {
                    "--scan" => CliMode::Scan,
                    "--plan" => CliMode::Plan,
                    "--list" => CliMode::List,
                    "--status" => CliMode::Status,
                    "--version" => CliMode::Version,
                    "--keys" => CliMode::Keys,
                    "--get" => CliMode::Get,
                    "--set" => CliMode::Set,
                    "--storage-sense" => CliMode::StorageSense,
                    _ => unreachable!(),
                };
                if matches!(a.mode, CliMode::Get | CliMode::Set | CliMode::StorageSense) {
                    a.rest = argv[i..].to_vec();
                    break;
                }
            }
            "--clean" => {
                if has_mode {
                    return Err(2);
                }
                has_mode = true;
                a.mode = CliMode::Clean;
                let v = argv.get(i).cloned().unwrap_or_default();
                if i < argv.len() {
                    i += 1;
                }
                a.only = Some(
                    v.split(',')
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .collect(),
                );
            }
            "--json" => a.json = true,
            "--system" => a.system = true,
            "--yes" => a.yes = true,
            "--dry-run" => a.dry_run = true,
            "--force" => a.force = true,
            "--standalone" => a.standalone = true,
            "--drive" | "--only" | "--journal" | "--kernel" | "--theme" | "--shot" => {
                let Some(v) = argv.get(i) else {
                    return Err(2);
                };
                i += 1;
                match x {
                    "--drive" => a.drive = Some(v.clone()),
                    "--only" => {
                        a.only = Some(
                            v.split(',')
                                .filter(|s| !s.is_empty())
                                .map(ToString::to_string)
                                .collect(),
                        );
                    }
                    "--journal" => a.journal = Some(v.clone()),
                    "--kernel" => a.kernels.push(v.clone()),
                    "--theme" => a.theme_override = Some(v.clone()),
                    "--shot" => a.shot = Some(v.clone()),
                    _ => {}
                }
            }
            s if s.starts_with("--drive=") => {
                a.drive = Some(s[8..].to_string());
            }
            s if s.starts_with("--theme=") => {
                a.theme_override = Some(s[8..].to_string());
            }
            s if s.starts_with("--shot=") => {
                a.shot = Some(s[7..].to_string());
            }
            _ => return Err(2),
        }
    }
    Ok(a)
}

pub fn options_of(a: &ParsedArgs) -> HashMap<String, Value> {
    let mut o = HashMap::new();
    if let Some(ref j) = a.journal {
        let is_size = j.ends_with('K') || j.ends_with('M') || j.ends_with('G');
        if is_size {
            o.insert("journal".into(), json!({"vacuum_size": j}));
        } else {
            o.insert("journal".into(), json!({"vacuum_time": j}));
        }
    }
    if !a.kernels.is_empty() {
        o.insert("kernels".into(), json!({"versions": a.kernels}));
    }
    o
}

/// Run non-GUI CLI mode. Returns `Some(exit_code)` if handled, or `None` to launch GUI.
pub fn run_cli(a: &ParsedArgs) -> Option<i32> {
    if a.mode == CliMode::Gui {
        return None;
    }
    if a.mode == CliMode::Help {
        print!("{USAGE}");
        return Some(0);
    }

    let ctx = Ctx::for_user();
    match a.mode {
        CliMode::Version => {
            println!("{VERSION}");
            Some(0)
        }
        CliMode::Status => {
            let mut obj = serde_json::Map::new();
            obj.insert("app".into(), json!(APP));
            obj.insert("name".into(), json!(NAME));
            obj.insert("version".into(), json!(VERSION));
            obj.insert("read_only".into(), json!(gate::refusal(None).is_some()));
            obj.insert("helper".into(), json!(dbus_client::installed(None)));
            obj.insert("settings".into(), json!(sense::load_settings(&ctx)));
            obj.insert("timer".into(), json!(sense::timer_status(&ctx)));
            for (k, v) in theme::status_fields(ThemeTarget::Apps) {
                obj.insert(k, v);
            }
            println!("{}", serde_json::to_string_pretty(&Value::Object(obj)).unwrap_or_default());
            Some(0)
        }
        CliMode::Keys => {
            if a.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&sense::keys_json()).unwrap_or_default()
                );
            } else {
                println!(
                    "{:<18} {:<6} default=false  automatically empty Recycle Bin items older than 30 days and notify on low disk space",
                    "storage_sense", "bool"
                );
                println!(
                    "{:<18} {:<6} default=30     age in days before Recycle Bin items are automatically removed",
                    "trash_days", "int"
                );
                println!(
                    "{:<18} {:<6} default=10     notify in Action Center when free space on / drops below this percent",
                    "low_space_percent", "int"
                );
            }
            Some(0)
        }
        CliMode::Get => {
            if a.rest.len() != 1 {
                return Some(2);
            }
            let key = a.rest[0].as_str();
            let cfg = sense::load_settings(&ctx);
            let val = match key {
                "storage_sense" => json!(cfg.storage_sense),
                "trash_days" => json!(cfg.trash_days),
                "low_space_percent" => json!(cfg.low_space_percent),
                _ => {
                    eprintln!("nfua-cleanup: unknown key {key:?}");
                    return Some(1);
                }
            };
            println!("{val}");
            Some(0)
        }
        CliMode::Set => {
            if let Some(why) = gate::refusal(None) {
                eprintln!("nfua-cleanup: {why}");
                return Some(1);
            }
            let (k, v) = if a.rest.len() == 1 {
                let Some((k, v)) = a.rest[0].split_once('=') else {
                    return Some(2);
                };
                (k, v)
            } else if a.rest.len() == 2 && !a.rest[0].contains('=') {
                (a.rest[0].as_str(), a.rest[1].as_str())
            } else {
                return Some(2);
            };
            match sense::save_setting(&ctx, k, v) {
                Ok((_cfg, val_json)) => {
                    println!("{val_json}");
                    Some(0)
                }
                Err(e) => {
                    eprintln!("nfua-cleanup: {e}");
                    Some(1)
                }
            }
        }
        CliMode::StorageSense => {
            let dry = a.dry_run
                || a.rest.iter().any(|x| x == "--dry-run" || x == "--plan");
            let force = a.force || a.rest.iter().any(|x| x == "--force");
            let other: Vec<&str> = a
                .rest
                .iter()
                .map(String::as_str)
                .filter(|x| !matches!(*x, "--dry-run" | "--plan" | "--force" | "--json"))
                .collect();
            if other.len() == 1 && matches!(other[0], "--on" | "on" | "--off" | "off") {
                if let Some(why) = gate::refusal(None) {
                    eprintln!("nfua-cleanup: {why}");
                    return Some(1);
                }
                let enable = matches!(other[0], "--on" | "on");
                match sense::save_setting(&ctx, "storage_sense", if enable { "true" } else { "false" }) {
                    Ok((cfg, _)) => {
                        let out = json!({
                            "ok": true,
                            "enabled": enable,
                            "settings": cfg,
                            "timer": sense::timer_status(&ctx),
                        });
                        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
                        return Some(0);
                    }
                    Err(e) => {
                        eprintln!("nfua-cleanup: {e}");
                        return Some(1);
                    }
                }
            }
            if !other.is_empty() {
                return Some(2);
            }
            let rep = sense::run(&ctx, dry, force);
            println!("{}", serde_json::to_string_pretty(&rep).unwrap_or_default());
            let ok = rep.get("ok").and_then(Value::as_bool).unwrap_or(false);
            Some(if ok { 0 } else { 1 })
        }
        CliMode::List => {
            let cats = categories::all_meta(Some(&ctx));
            let ds = drives::drives(&ctx);
            let out = json!({
                "drives": ds,
                "categories": cats,
            });
            println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
            Some(0)
        }
        CliMode::Scan => {
            let only_set: Option<HashSet<String>> =
                a.only.as_ref().map(|v| v.iter().cloned().collect());
            match categories::scan_run::<fn(usize, usize, &str)>(
                &ctx,
                a.drive.as_deref(),
                a.system,
                only_set.as_ref(),
                None,
            ) {
                Ok(rep) => {
                    if a.json {
                        println!("{}", serde_json::to_string_pretty(&rep).unwrap_or_default());
                    } else {
                        let dname = rep
                            .drive
                            .as_ref()
                            .map(|d| d.name.as_str())
                            .unwrap_or("?");
                        println!("{NAME} for {dname}");
                        for e in &rep.categories {
                            let tick = if e.default { "x" } else { " " };
                            let why = if e.available {
                                String::new()
                            } else {
                                format!("  ({})", e.reason)
                            };
                            println!("  [{tick}] {:<40} {:>12}{why}", e.name, fmt_size(e.size));
                        }
                        println!("Total of ticked categories: {}", fmt_size(rep.total_default));
                    }
                    Some(0)
                }
                Err(e) => {
                    eprintln!("nfua-cleanup: {e}");
                    Some(1)
                }
            }
        }
        CliMode::Plan => {
            let ids = match &a.only {
                Some(v) => v.clone(),
                None => match categories::scan_run::<fn(usize, usize, &str)>(
                    &ctx,
                    a.drive.as_deref(),
                    a.system,
                    None,
                    None,
                ) {
                    Ok(rep) => rep
                        .categories
                        .into_iter()
                        .filter(|e| e.default)
                        .map(|e| e.id)
                        .collect(),
                    Err(e) => {
                        eprintln!("nfua-cleanup: {e}");
                        return Some(1);
                    }
                },
            };
            let opts = options_of(a);
            match categories::plan_run(&ctx, &ids, a.drive.as_deref(), &opts) {
                Ok(val) => {
                    println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
                    Some(0)
                }
                Err(e) => {
                    eprintln!("nfua-cleanup: {e}");
                    Some(1)
                }
            }
        }
        CliMode::Clean => {
            if let Some(why) = gate::refusal(None) {
                eprintln!("nfua-cleanup: {why}");
                return Some(1);
            }
            let ids = a.only.clone().unwrap_or_default();
            if ids.is_empty() {
                eprintln!("nfua-cleanup --clean: name the categories (see --scan)");
                return Some(2);
            }
            let opts = options_of(a);
            let plan = match categories::plan_run(&ctx, &ids, a.drive.as_deref(), &opts) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("nfua-cleanup: {e}");
                    return Some(1);
                }
            };
            if let Some(missing) = plan.get("unknown_or_other_drive").and_then(Value::as_array) {
                if !missing.is_empty() {
                    let joined: Vec<&str> = missing.iter().filter_map(Value::as_str).collect();
                    eprintln!(
                        "nfua-cleanup: not on this drive or unknown: {}",
                        joined.join(", ")
                    );
                    return Some(1);
                }
            }
            if !a.yes {
                let tot = plan.get("total").and_then(Value::as_u64).unwrap_or(0);
                print!(
                    "Are you sure you want to permanently delete these files? ({}) [y/N] ",
                    fmt_size(tot)
                );
                let _ = io::stdout().flush();
                let mut line = String::new();
                let _ = io::stdin().lock().read_line(&mut line);
                let ans = line.trim().to_ascii_lowercase();
                if ans != "y" && ans != "yes" {
                    println!("nothing deleted");
                    return Some(1);
                }
            }
            let need_helper = ids.iter().any(|id| categories::is_system_id(id));
            let helper = if need_helper && dbus_client::installed(None) {
                CleanupClient::connect(None).ok()
            } else {
                None
            };
            match categories::clean_run::<fn(&str, u64)>(&ctx, &ids, &opts, helper.as_ref(), None) {
                Ok(res) => {
                    let freed: u64 = res.iter().map(|r| r.freed).sum();
                    let has_prob = res.iter().any(|r| !r.problems.is_empty());
                    let out = json!({"results": res, "freed": freed});
                    println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
                    Some(if has_prob { 1 } else { 0 })
                }
                Err(e) => {
                    eprintln!("nfua-cleanup: {e}");
                    Some(1)
                }
            }
        }
        CliMode::Gui | CliMode::Help => unreachable!(),
    }
}
