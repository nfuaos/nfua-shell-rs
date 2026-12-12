//! `nfua-hwsetup-rs` — Drop-in Rust rewrite of NFUA OS Hardware Setup (`nfua-hwsetup`).
//!
//! 1:1 behavior parity with `nfua-hwsetup`:
//! - `--plan [--json]`
//! - `--system [--dry-run | --undo | --status] [--skip ID[,ID] | --skip none]`
//! - `--system --destdir DIR`
//! - `--user [--dry-run | --undo | --status | --refresh | --auto] [--browser APP-ID=NAME-flags.conf]`
//! - `--distro --target ROOT [--ram-bytes N] [--locale L] [--timezone TZ] [--dry-run [--json] | --undo [--dry-run]]`
//! - `--boot [--root DIR] [--dry-run [--json] | --undo [--dry-run]]`
//! - `--version`
//! - Built-in drop-in helpers: `--helper` (`io.github.nfuaos.HwSetup1`), `--route-heal`, `--firstboot`
//!   (also dispatched automatically via `argv[0]` basename).

mod automation;
mod boot_mode;
mod detect;
mod distro_mode;
mod firstboot;
mod plan;
mod regdom;
mod route_heal;
mod sha256;
mod system_mode;
mod user_mode;

#[cfg(test)]
mod tests_parity;

use std::collections::BTreeMap;
use std::path::Path;
use std::process;

use automation::EnvMap;

pub const VERSION: &str = "0.3.1";

const USAGE: &str = "usage: nfua-hwsetup --plan [--json] | --system [--dry-run | --undo | --status] [--skip ID[,ID] | --skip none] | \
--system --destdir DIR | \
--user [--dry-run | --undo | --status | --refresh | --auto] [--browser APP-ID=NAME-flags.conf] | --version | \
--distro --target ROOT [--ram-bytes N] [--locale L] [--timezone TZ] [--dry-run [--json] | --undo [--dry-run]] | \
--boot [--root DIR] [--dry-run [--json] | --undo [--dry-run]]";

const MODES: &[&str] = &[
    "--plan",
    "--system",
    "--user",
    "--version",
    "--distro",
    "--boot",
];
const VALUED: &[&str] = &[
    "--skip",
    "--target",
    "--ram-bytes",
    "--locale",
    "--timezone",
    "--browser",
    "--root",
    "--destdir",
];

fn allowed_modifiers(mode: &str) -> &'static [&'static str] {
    match mode {
        "--plan" => &["--json"],
        "--system" => &["--dry-run", "--undo", "--status", "--skip", "--destdir"],
        "--user" => &[
            "--dry-run",
            "--undo",
            "--status",
            "--refresh",
            "--auto",
            "--browser",
        ],
        "--version" => &[],
        "--distro" => &[
            "--target",
            "--ram-bytes",
            "--locale",
            "--timezone",
            "--dry-run",
            "--json",
            "--undo",
        ],
        "--boot" => &["--root", "--dry-run", "--json", "--undo"],
        _ => &[],
    }
}

#[derive(Debug, Clone)]
enum OptVal {
    Flag,
    Value(String),
}

fn parse_args(argv: &[String]) -> Option<(String, BTreeMap<String, OptVal>)> {
    let mut modes: Vec<String> = Vec::new();
    let mut opts: BTreeMap<String, OptVal> = BTreeMap::new();
    let mut i = 0;
    while i < argv.len() {
        let a = &argv[i];
        let (key, eq_val) = match a.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (a.as_str(), None),
        };
        if MODES.contains(&a.as_str()) {
            modes.push(a.clone());
            i += 1;
            continue;
        }
        if VALUED.contains(&key) {
            let val = match eq_val {
                Some(v) => v.to_string(),
                None => {
                    i += 1;
                    let next = argv.get(i)?;
                    if next.starts_with("--") {
                        return None;
                    }
                    next.clone()
                }
            };
            if opts.contains_key(key) || val.is_empty() {
                return None;
            }
            opts.insert(key.to_string(), OptVal::Value(val));
            i += 1;
            continue;
        }
        if eq_val.is_some() || opts.contains_key(a.as_str()) {
            return None;
        }
        opts.insert(a.clone(), OptVal::Flag);
        i += 1;
    }
    if modes.len() != 1 {
        return None;
    }
    let mode = modes.remove(0);
    let allowed = allowed_modifiers(&mode);
    if opts.keys().any(|k| !allowed.contains(&k.as_str())) {
        return None;
    }
    Some((mode, opts))
}

fn opt_str<'a>(opts: &'a BTreeMap<String, OptVal>, key: &str) -> Option<&'a str> {
    match opts.get(key) {
        Some(OptVal::Value(v)) => Some(v.as_str()),
        _ => None,
    }
}

fn plan_all(as_json: bool, env: &EnvMap, out: &mut dyn FnMut(&str)) -> i32 {
    let (h, n, parts) = system_mode::gather(env, None);
    let u = plan::user_plan(&h);
    if as_json {
        let rows: Vec<serde_json::Value> = parts.iter().map(|p| p.to_plan_json()).collect();
        let payload = serde_json::json!({
            "graphics": h,
            "network": n,
            "system": rows,
            "user": u,
        });
        out(&serde_json::to_string_pretty(&payload).unwrap_or_default());
        return 0;
    }
    for line in system_mode::detected(&h, &n) {
        out(&line);
    }
    out("\nRoot parts (install.py --system):");
    for p in &parts {
        system_mode::show_part(p, out);
    }
    out("\nYour part (install.py --user):");
    system_mode::show_user_part(&u, out);
    0
}

pub fn dispatch(
    argv: &[String],
    env: &EnvMap,
    euid_override: Option<u32>,
    out: &mut dyn FnMut(&str),
    err: &mut dyn FnMut(&str),
) -> i32 {
    // Sub-helper entry points.
    if let Some(first) = argv.first() {
        if first == "--helper" {
            return regdom::run_helper_daemon(&argv[1..]);
        }
        if first == "--route-heal" {
            return route_heal::main_route_heal(&argv[1..]);
        }
        if first == "--firstboot" {
            let root = if argv.get(1).map(String::as_str) == Some("--root") {
                argv.get(2).map(String::as_str)
            } else {
                None
            };
            return firstboot::main_firstboot(root, env, out);
        }
    }

    let Some((mode, opts)) = parse_args(argv) else {
        err(USAGE);
        return 2;
    };

    // Package staging (`--system --destdir DIR`) comes before euid 0 check (contract K1).
    if mode == "--system" && opts.contains_key("--destdir") {
        if opts.len() != 1 {
            err(USAGE);
            return 2;
        }
        let dir = opt_str(&opts, "--destdir").unwrap_or("");
        return system_mode::stage_destdir(dir, out);
    }

    if mode == "--version" {
        out(VERSION);
        return 0;
    }

    let euid = euid_override.unwrap_or_else(nfua_common_rs::paths::effective_uid);
    if euid == 0 && mode != "--distro" && mode != "--boot" {
        err(&format!(
            "install.py {mode}: not as root. Under euid 0 only --distro and --boot run; \
             run {mode} as your own user (it asks sudo itself where it needs root)"
        ));
        return 2;
    }

    if mode == "--distro" {
        let dry = opts.contains_key("--dry-run");
        let js = opts.contains_key("--json");
        let und = opts.contains_key("--undo");
        if (js && !dry)
            || (und
                && (js
                    || opts.contains_key("--ram-bytes")
                    || opts.contains_key("--locale")
                    || opts.contains_key("--timezone")))
        {
            err(USAGE);
            return 2;
        }
        let ram = match opt_str(&opts, "--ram-bytes") {
            None => None,
            Some(raw) => match raw.parse::<u64>() {
                Ok(n) if n > 0 => Some(n),
                _ => {
                    err("install.py --distro: --ram-bytes takes a positive whole number of bytes");
                    return 2;
                }
            },
        };
        return distro_mode::main_distro(
            distro_mode::DistroOpts {
                target: opt_str(&opts, "--target"),
                ram,
                locale: opt_str(&opts, "--locale"),
                timezone: opt_str(&opts, "--timezone"),
                dry,
                js,
                do_undo: und,
            },
            env,
            out,
        );
    }

    if mode == "--boot" {
        let dry = opts.contains_key("--dry-run");
        let js = opts.contains_key("--json");
        let und = opts.contains_key("--undo");
        if (js && !dry) || (und && js) {
            err(USAGE);
            return 2;
        }
        return boot_mode::main_boot(opt_str(&opts, "--root"), dry, js, und, env, euid_override, out);
    }

    if mode == "--plan" {
        return plan_all(opts.contains_key("--json"), env, out);
    }

    let acts: Vec<&str> = ["--undo", "--status", "--refresh", "--auto"]
        .iter()
        .copied()
        .filter(|k| opts.contains_key(*k))
        .collect();
    if acts.len() > 1
        || (opts.contains_key("--dry-run")
            && (opts.contains_key("--status") || opts.contains_key("--refresh")))
    {
        err(USAGE);
        return 2;
    }

    if mode == "--system" {
        let skip = if let Some(val) = opt_str(&opts, "--skip") {
            if !acts.is_empty() {
                err(USAGE);
                return 2;
            }
            match system_mode::parse_skip(val) {
                Ok(v) => Some(v),
                Err(e) => {
                    err(&e);
                    return 2;
                }
            }
        } else {
            None
        };
        if opts.contains_key("--status") {
            let st = system_mode::status(env);
            out(&serde_json::to_string_pretty(&st).unwrap_or_default());
            return 0;
        }
        let dry = opts.contains_key("--dry-run");
        if opts.contains_key("--undo") {
            return system_mode::undo(dry, env, out);
        }
        return system_mode::install(dry, env, skip.as_deref(), out);
    }

    // --user
    let dry = opts.contains_key("--dry-run");
    if opts.contains_key("--browser") && !acts.is_empty() {
        err(USAGE);
        return 2;
    }
    if opts.contains_key("--status") {
        let st = user_mode::status(env);
        out(&serde_json::to_string_pretty(&st).unwrap_or_default());
        return 0;
    }
    if opts.contains_key("--undo") {
        return user_mode::undo(dry, env, out);
    }
    if opts.contains_key("--refresh") {
        return user_mode::refresh(env, out);
    }
    if opts.contains_key("--auto") {
        return user_mode::auto(dry, env, out);
    }
    user_mode::install(dry, env, opt_str(&opts, "--browser"), out)
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let raw_args: Vec<String> = std::env::args().collect();
    let bin_name = raw_args
        .first()
        .and_then(|s| Path::new(s).file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("");
    // An empty argv (execve with argv[0] = NULL) must not panic.
    let args = raw_args.get(1..).unwrap_or(&[]);
    let env = automation::current_env();

    let code = match bin_name {
        "nfua-hwsetup-helper" => regdom::run_helper_daemon(args),
        "90-nfua-route-heal" => route_heal::main_route_heal(args),
        "nfua-gpu-firstboot" => {
            let root = if args.first().map(String::as_str) == Some("--root") {
                args.get(1).map(String::as_str)
            } else {
                None
            };
            firstboot::main_firstboot(root, &env, &mut |s| println!("{s}"))
        }
        _ => dispatch(
            args,
            &env,
            None,
            &mut |s| println!("{s}"),
            &mut |s| eprintln!("{s}"),
        ),
    };
    process::exit(code);
}
