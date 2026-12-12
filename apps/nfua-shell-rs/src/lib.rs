//! `nfua-shell-rs` — 1:1 native Rust drop-in rewrite of the master `nfua-shell` CLI:
//! `--status`, `--restart`, `--test`, `--doctor`, `--brand-check`, `--copyright`,
//! `--units`, and `--list`.

mod brand;
mod brand_rust;
mod doctor;
mod env_paths;
mod licences;
mod proc_scan;
mod regex_lite;
mod restart;
mod sha256;
mod status;
mod test_runner;
mod toml_lite;
mod units;

#[cfg(test)]
mod tests;

use env_paths::ShellContext;
use std::env;
use std::path::Path;
use std::process;
use test_runner::{TestArgs, PROFILES, WAIT_DEFAULT};

const USAGE_TEXT: &str = r#"nfua-shell: one command over all the shell apps in <apps>.

Both `nfua-shell` and its legacy compat link run the same code.

    nfua-shell --status [--json]            one line per app: running, pid, memory, how it starts, git
    nfua-shell --restart [app…] [--dry-run] restart resident apps, each by its own documented path
    nfua-shell --test [app[:suite]…]        run the projects' own safe test suites (--jobs at once);
                                            with NO app named: every app (the whole-shell run).
                                            `--test shell` is only nfua-shell's own suites
                     [--slow] [--force] [--list] [--dry-run]
                     [--jobs N]             up to N suites of this run at once (default: test_slots in
                                            apps.toml, 6); never two of one app, exclusive ones alone
                     [--wait [MIN]|--no-wait]  when the first suite has no slot: wait in line up to MIN
                                            minutes (default 90) instead of being refused; on by itself
                                            (90) when stdin is not a terminal (a non-interactive call)
                     [--orphans]            only list the Xvfb servers that belong to no running test slot
    nfua-shell --brand-check [app…|--all] [--detail] [--json] [--tree PATH]…
                                            banned third-party brand words in tracked text and file
                                            names, known asset hashes, personal details and the slot
                                            manifest, per repo with counts, and the root LICENSE
                                            (needs nfua_common 0.2.0+; every --test run ends with it,
                                            report only). --tree: a worktree OR an exported tree
                                            without git (build/src/<repo>); trees and no app = only them
                                            or the native Rust workspace (Cargo.toml [workspace] +
                                            crates/nfua-common-rs): its apps/ and crates/ files as one
                                            repo "nfua-rust", agent-session env names (hashed
                                            prefixes, agent_gate) and test deny-lists allowed
                     [--shipped]            brand hits of the files the package carries only (no tests/,
                                            docs, packaging; apps.toml not_shipped): gate A's budget
                     [--release]            the release gate (phase 4b): also FAILS on slot origins
                                            that are third-party / unknown, missing sources, known
                                            asset hashes (the library's assets.release_check, 0.2.10+)
                                            and on files with no known licence or no root LICENSE
    nfua-shell --units [--json]             the residents' fixed user units (units.toml): state, old
                                            names still loaded; --restart APP|UNIT uses them
    nfua-shell --copyright APP [--write PATH] [--tree PATH] [--json]
                                            the app's DEP-5 debian/copyright: NFUA code = Unlicense,
                                            NFUA art = CC0-1.0, third-party folders with their own
                                            licence; a dry print by default, --write PATH writes it;
                                            --tree also an exported tree without git
                     [--committed]          test each named app's LAST COMMIT, not its working tree
                     [--live-tree]          whole-shell test: working trees, no commit snapshots
                     [--tree PATH]…         test the HEAD commit of that git worktree of the named
                                            app (e.g. `--test run --tree <apps>/nfua-run-dev`):
                                            exported like --committed, the live folder untouched;
                                            repeatable, one per repo (the library's -dev tree may
                                            go with an app's: both are exported together)
                     [--profile vm|laptop|small|intel|amd|all]
                                            hardware profile: fake /sys + /proc (NFUA_SYSROOT), PATH
                                            without the tools that machine lacks, small = 1366x768 and
                                            1280x800 at 1x; plus a REPORT-ONLY check for tracebacks and
                                            windows bigger than / outside the screen (profiles.py)
    nfua-shell --doctor [--json] [--installed]
                                            consistency checks over the whole shell; --installed (or a
                                            shell run from /usr/lib/nfua): a packaged system, the checks
                                            for a development PC (repos, tests/, code checks) are skipped
    nfua-shell --list                       the app ids

The apps live in apps.toml next to this file (one entry per app).  --status and --doctor only
read; nothing here clicks, types on or pictures the real screen."#;

#[derive(Debug, Default)]
pub struct ParsedCli {
    pub mode: Option<String>,
    pub names: Vec<String>,
    pub json: bool,
    pub dry_run: bool,
    pub slow: bool,
    pub force: bool,
    pub list: bool,
    pub committed: bool,
    pub live_tree: bool,
    pub orphans: bool,
    pub all: bool,
    pub detail: bool,
    pub release: bool,
    pub installed: bool,
    pub shipped: bool,
    pub no_static_gate: bool,
    pub help: bool,
    pub wait_min: u64,
    pub jobs: Option<usize>,
    pub write: Option<String>,
    pub profile: Option<String>,
    pub trees: Vec<String>,
}

pub fn parse_cli(raw_args: &[String], stdin_is_tty: bool) -> Result<ParsedCli, String> {
    let mut cli = ParsedCli::default();
    let mut wait_opt: Option<u64> = None;
    let mut argv = raw_args.to_vec();

    // Handle --wait [MIN] / --wait=MIN / --no-wait (right-to-left like Python).
    let mut i = argv.len();
    while i > 0 {
        i -= 1;
        if argv[i] == "--no-wait" {
            wait_opt = Some(0);
            argv.remove(i);
        } else if argv[i] == "--wait" {
            if i + 1 < argv.len() && argv[i + 1].bytes().all(|b| b.is_ascii_digit()) && !argv[i + 1].is_empty() {
                let mins = argv[i + 1]
                    .parse::<u64>()
                    .map_err(|_| "--wait takes minutes: --wait 90".to_string())?;
                wait_opt = Some(mins);
                argv.drain(i..=i + 1);
            } else {
                wait_opt = Some(WAIT_DEFAULT);
                argv.remove(i);
            }
        } else if let Some(val) = argv[i].strip_prefix("--wait=") {
            if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                return Err("--wait takes minutes: --wait 90".into());
            }
            wait_opt = Some(val.parse::<u64>().unwrap_or(WAIT_DEFAULT));
            argv.remove(i);
        }
    }
    cli.wait_min = wait_opt.unwrap_or(if stdin_is_tty { 0 } else { WAIT_DEFAULT });

    // --jobs N / --jobs=N
    let mut idx = 0;
    while idx < argv.len() {
        if argv[idx] == "--jobs" {
            if idx + 1 >= argv.len() {
                return Err("--jobs needs a number from 1 up: --jobs 6".into());
            }
            let n = argv[idx + 1]
                .parse::<usize>()
                .ok()
                .filter(|&v| v >= 1)
                .ok_or_else(|| "--jobs needs a number from 1 up: --jobs 6".to_string())?;
            cli.jobs = Some(n);
            argv.drain(idx..=idx + 1);
        } else if let Some(val) = argv[idx].strip_prefix("--jobs=") {
            let n = val
                .parse::<usize>()
                .ok()
                .filter(|&v| v >= 1)
                .ok_or_else(|| "--jobs needs a number from 1 up: --jobs 6".to_string())?;
            cli.jobs = Some(n);
            argv.remove(idx);
        } else {
            idx += 1;
        }
    }

    // --write PATH
    let mut idx = 0;
    while idx < argv.len() {
        if argv[idx] == "--write" {
            if idx + 1 >= argv.len() {
                return Err("--write needs a path: --write debian/copyright".into());
            }
            cli.write = Some(argv[idx + 1].clone());
            argv.drain(idx..=idx + 1);
        } else {
            idx += 1;
        }
    }

    // --profile NAME / --profile=NAME
    let mut idx = 0;
    while idx < argv.len() {
        if argv[idx] == "--profile" {
            if idx + 1 >= argv.len() {
                return Err(format!("--profile needs a name: {} or all", PROFILES.join("|")));
            }
            cli.profile = Some(argv[idx + 1].clone());
            argv.drain(idx..=idx + 1);
        } else if let Some(val) = argv[idx].strip_prefix("--profile=") {
            cli.profile = Some(val.to_string());
            argv.remove(idx);
        } else {
            idx += 1;
        }
    }
    if let Some(p) = &cli.profile {
        if p != "all" && !PROFILES.contains(&p.as_str()) {
            return Err(format!(
                "--profile: one of {} or all (not '{}')",
                PROFILES.join("|"),
                p
            ));
        }
    }

    // --tree PATH / --tree=PATH (repeatable)
    let mut idx = 0;
    while idx < argv.len() {
        if argv[idx] == "--tree" {
            if idx + 1 >= argv.len() {
                return Err("--tree needs a path: --tree <apps>/<app>-dev".into());
            }
            cli.trees.push(argv[idx + 1].clone());
            argv.drain(idx..=idx + 1);
        } else if let Some(val) = argv[idx].strip_prefix("--tree=") {
            cli.trees.push(val.to_string());
            argv.remove(idx);
        } else {
            idx += 1;
        }
    }

    for a in argv {
        match a.as_str() {
            "-h" | "--help" => {
                cli.help = true;
                return Ok(cli);
            }
            "--status" | "--restart" | "--test" | "--doctor" | "--brand-check" | "--copyright"
            | "--units" => {
                if cli.mode.is_some() {
                    return Err("one of --status --restart --test --doctor --brand-check --copyright --units at a time".into());
                }
                cli.mode = Some(a);
            }
            "--json" => cli.json = true,
            "--dry-run" => cli.dry_run = true,
            "--slow" => cli.slow = true,
            "--force" => cli.force = true,
            "--list" => cli.list = true,
            "--committed" => cli.committed = true,
            "--live-tree" => cli.live_tree = true,
            "--orphans" => cli.orphans = true,
            "--all" => cli.all = true,
            "--detail" => cli.detail = true,
            "--release" => cli.release = true,
            "--installed" => cli.installed = true,
            "--shipped" => cli.shipped = true,
            "--no-static-gate" => cli.no_static_gate = true,
            other if other.starts_with('-') => {
                return Err(format!("unknown option {} (see --help)", other));
            }
            _ => cli.names.push(a),
        }
    }

    Ok(cli)
}

fn usage_for(argv0: &str, ctx: Option<&ShellContext>) -> String {
    let base = Path::new(argv0)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("nfua-shell");
    if let Some(c) = ctx {
        for old in c.legacy_vals("command", "nfua-shell") {
            if base.starts_with(&old) {
                return format!(
                    "({} is the old name of nfua-shell; both run the same code)\n\n{}",
                    old, USAGE_TEXT
                );
            }
        }
    }
    USAGE_TEXT.to_string()
}

fn run_main(argv0: &str, args: &[String]) -> Result<i32, String> {
    let stdin_tty = unsafe { libc::isatty(libc::STDIN_FILENO) == 1 };
    let cli = parse_cli(args, stdin_tty)?;
    if cli.help {
        let ctx = ShellContext::from_env().ok();
        println!("{}", usage_for(argv0, ctx.as_ref()));
        return Ok(0);
    }

    let ctx = ShellContext::from_env()?;
    let Some(mode) = cli.mode.as_deref() else {
        if cli.list {
            for a in &ctx.apps {
                println!("{:<20} {:<9} {}", a.id, a.kind, a.name);
            }
            return Ok(0);
        }
        println!("{}", usage_for(argv0, Some(&ctx)));
        return Ok(2);
    };

    match mode {
        "--status" => status::cmd_status(&ctx, &cli.names, cli.json, cli.installed),
        "--units" => units::cmd_units(&ctx, cli.json),
        "--restart" => restart::cmd_restart(&ctx, &cli.names, cli.dry_run),
        "--brand-check" => brand::cmd_brand(
            &ctx,
            &cli.names,
            cli.all,
            cli.detail,
            cli.json,
            &cli.trees,
            cli.shipped,
            cli.release,
        ),
        "--copyright" => licences::cmd_copyright(
            &ctx,
            &cli.names,
            cli.trees.last().map(String::as_str),
            cli.write.as_deref(),
            cli.json,
        ),
        "--doctor" => doctor::cmd_doctor(&ctx, cli.json, cli.installed),
        "--test" => {
            let targs = TestArgs {
                names: cli.names,
                slow: cli.slow,
                force: cli.force,
                list: cli.list,
                dry_run: cli.dry_run,
                committed: cli.committed,
                live_tree: cli.live_tree,
                orphans: cli.orphans,
                as_json: cli.json,
                no_static_gate: cli.no_static_gate,
                trees: cli.trees,
                jobs: cli.jobs,
                wait_min: cli.wait_min,
                profile: cli.profile,
            };
            test_runner::cmd_test(&ctx, &targs)
        }
        other => Err(format!("unknown mode {}", other)),
    }
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let raw: Vec<String> = env::args().collect();
    let argv0 = raw.first().map(String::as_str).unwrap_or("nfua-shell");
    let args = if raw.len() > 1 { &raw[1..] } else { &[] };
    match run_main(argv0, args) {
        Ok(code) => process::exit(code),
        Err(msg) => {
            eprintln!("{}", msg);
            process::exit(1);
        }
    }
}
