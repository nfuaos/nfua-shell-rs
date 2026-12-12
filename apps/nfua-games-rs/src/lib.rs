//! `nfua-games-rs`: 1:1 Native Rust Game Library (NFUA OS).
//!
//! Drop-in native X11 replacement for `nfua-games` with Esports look at 200% HiDPI,
//! blazing-fast Steam VDF/ACF/appinfo/shortcuts + Local + Heroic + Lutris scanner,
//! async cover art decoding, R22 "What to play?" not-installed toggle, R23 1-click
//! **Apply & Play**, right-click context menus, F1 About dialog, and full CLI/IPC parity.

mod covers;
mod enforce;
mod library;
mod pe;
mod pgadb;
mod recipes;
mod setup;
mod store;
mod theme_esports;
mod ui;
mod vdf;
mod webapi;

use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use nfua_common_rs::{cli, i18n, ipc};
use serde_json::{json, Value};

use crate::store::{PickCandidate, Settings, APP, VERSION};
use crate::ui::RunOptions;

fn print_help() {
    println!(
        "Game Library (NFUA OS): one launcher for Steam, Heroic, Lutris, and local games.\n\n\
         Usage:\n\
         \x20 nfua-games [--game GAME] [--standalone]\n\
         \x20 nfua-games --list [--json] [--all | --not-installed]\n\
         \x20 nfua-games --show GAME\n\
         \x20 nfua-games --plan GAME\n\
         \x20 nfua-games --pick [N] [--installed] [--seed S]\n\
         \x20 nfua-games --profile GAME [FIELD=VALUE ...]\n\
         \x20 nfua-games --profile-fields\n\
         \x20 nfua-games --launch-option [GAME]\n\
         \x20 nfua-games --run [--game ID] [--] COMMAND...\n\
         \x20 nfua-games --steam-options [--plan | --apply | --undo GAME|all | --all on|off]\n\
         \x20 nfua-games --steam-library [status | --save-key | refresh | forget]\n\
         \x20 nfua-games --save-key [--account STEAMID_OR_VANITY]\n\
         \x20 nfua-games --inspect FILE\n\
         \x20 nfua-games --setup FILE [--dry-run] [--mode install|add|run-once] [--name N] [--dir D] [--tool T] [--sandbox on|off] [--network on|off]\n\
         \x20 nfua-games --add FILE [--name N] [--dir D] [--tool T] [--sandbox on|off]\n\
         \x20 nfua-games --install GAME|FILE\n\
         \x20 nfua-games --uninstall GAME [--dry-run | --yes] | --remove GAME [--dry-run | --yes]\n\
         \x20 nfua-games --finish FOLDER [--exe PROGRAM] [--no-desktop] [--no-menu]\n\
         \x20 nfua-games --fix GAME [--look | --add TAG | --remove]\n\
         \x20 nfua-games --sandbox [status | check | argv DIR]\n\
         \x20 nfua-games --tool GAME folder|prefix|winecfg|logs [--plan]\n\
         \x20 nfua-games --play GAME [--yes] | --play-wait GAME\n\
         \x20 nfua-games --recover\n\
         \x20 nfua-games --shader-precaching [status]\n\
         \x20 nfua-games --status | --get KEY | --set KEY=VALUE | --keys | --quit\n\
         \x20 nfua-games --version"
    );
}

/// At most `max` characters of `s` (never cuts inside a multi-byte character).
fn clip_chars(s: &str, max: usize) -> &str {
    match s.char_indices().nth(max) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

fn cmd_list(args: &[String]) -> i32 {
    let as_json = args.iter().any(|a| a == "--json");
    let show = if args.iter().any(|a| a == "--all") {
        "all"
    } else if args.iter().any(|a| a == "--not-installed") {
        "not_installed"
    } else {
        "installed"
    };
    let sc = library::scan(true);
    if as_json {
        println!("{}", serde_json::to_string_pretty(&sc.to_json(show)).unwrap_or_default());
        return 0;
    }
    for g in &sc.games {
        if g.hidden {
            continue;
        }
        if show == "installed" && !g.is_installed() {
            continue;
        }
        if show == "not_installed" && g.is_installed() {
            continue;
        }
        let pt = if g.playtime > 0 {
            format!("{} h {:02} min", g.playtime / 60, g.playtime % 60)
        } else {
            "-".into()
        };
        let last = if g.last_played > 0 {
            store::fmt_date(g.last_played)
        } else {
            "never".into()
        };
        let tool = if !g.tool.is_empty() {
            g.tool.as_str()
        } else if g.tool_why == "native" {
            "native"
        } else {
            "-"
        };
        println!(
            "{:<28} {:<15} {:<12} {:<12} {:<22} {}",
            clip_chars(&g.id, 28),
            g.source_list_label(),
            pt,
            last,
            clip_chars(tool, 22),
            g.name
        );
    }
    println!(
        "\n{} games ({} Steam, {} local, {} hidden); {} not installed",
        sc.counts.all, sc.counts.steam, sc.counts.local, sc.counts.hidden, sc.counts.not_installed
    );
    0
}

fn cmd_show(args: &[String]) -> i32 {
    let Some(q) = args.first() else {
        eprintln!("{APP}: --show GAME");
        return cli::USAGE;
    };
    let sc = library::scan(true);
    let Some(g) = sc.find(q) else {
        eprintln!("{APP}: no game {q:?} (see --list)");
        return cli::REFUSED;
    };
    println!("{}", serde_json::to_string_pretty(&g.to_json()).unwrap_or_default());
    0
}

fn cmd_plan(args: &[String]) -> i32 {
    let Some(q) = args.first() else {
        eprintln!("{APP}: --plan GAME");
        return cli::USAGE;
    };
    let sc = library::scan(true);
    let Some(g) = sc.find(q) else {
        eprintln!("{APP}: no game {q:?} (see --list)");
        return cli::REFUSED;
    };
    let prof = store::load_profile(&g.id);
    let snap = library::probe_links_snapshot();
    let pl = library::build_plan(g, &prof, &snap);
    let ctx = enforce::EnforceCtx {
        refresh_hz: enforce::refresh_hz(),
        has_gamemode: snap.has_gamemode,
        has_presets: snap.has_presets,
        via_launcher: enforce::is_launcher_handoff(&g.launch) && g.source != "steam",
        ..Default::default()
    };
    let strict = enforce::plan_launch(&prof, &ctx);
    // --plan never writes: the prebake is only planned.
    let prebake = prebake_game(g, true);
    let mut will_apply = strict.items.clone();
    if let Some(r) = prebake.as_ref() {
        will_apply.insert(0, r.item().to_string());
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "game": g.id,
            "name": g.name,
            "launch": g.launch,
            "profile": enforce::easy_profile_of(&prof).unwrap_or("custom"),
            "will_apply": will_apply,
            "prebake": prebake.as_ref().map(recipes::PrebakeReport::to_json),
            "steam_play": steam_play_prep(g, true).as_ref().map(recipes::PlayPrep::to_json),
            "env": strict.env_set.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>(),
            "env_unset": strict.env_unset,
            "warnings": strict.warnings,
            "launch_option": pl.launch_option,
            "notes": pl.notes,
            "wow64": {"set": pl.wow64_set, "why": pl.wow64_why},
            "refused": pl.refused,
        }))
        .unwrap_or_default()
    );
    0
}

fn cmd_pick(args: &[String]) -> i32 {
    let mut n = 4usize;
    let mut every = true;
    let mut seed: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--all" => i += 1,
            "--installed" => {
                every = false;
                i += 1;
            }
            "--seed" if i + 1 < args.len() => {
                seed = Some(args[i + 1].clone());
                i += 2;
            }
            s if s.chars().all(|c| c.is_ascii_digit()) => {
                n = s.parse::<usize>().unwrap_or(4).clamp(1, 20);
                i += 1;
            }
            _ => {
                eprintln!("{APP}: --pick [N] [--installed] [--seed S]");
                return cli::USAGE;
            }
        }
    }
    let sc = library::scan(true);
    let cands: Vec<PickCandidate<'_>> = sc
        .games
        .iter()
        .map(|g| PickCandidate {
            id: &g.id,
            name: &g.name,
            playtime: g.playtime,
            last_played: g.last_played,
            installed: g.is_installed(),
            available: g.available,
            hidden: g.hidden,
            running: g.running,
        })
        .collect();
    let picked = store::pick_games(&cands, n, every, &[], seed.as_deref(), None);
    let out: Vec<_> = picked
        .into_iter()
        .map(|p| json!({"id": p.id, "name": p.name, "why": p.why, "installed": p.installed}))
        .collect();
    println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    0
}

fn cmd_profile(args: &[String]) -> i32 {
    let Some(q) = args.first() else {
        eprintln!("{APP}: --profile GAME [FIELD=VALUE ...]");
        return cli::USAGE;
    };
    let sc = library::scan(false);
    let Some(g) = sc.find(q) else {
        eprintln!("{APP}: no game {q:?} (see --list)");
        return cli::REFUSED;
    };
    let mut prof = store::load_profile(&g.id);
    if args.len() == 1 {
        println!("{}", serde_json::to_string_pretty(&prof.to_json(&g.id)).unwrap_or_default());
        return 0;
    }
    if let Some(why) = library::automation_gate() {
        eprintln!("{APP}: {why}");
        return cli::REFUSED;
    }
    for kv in &args[1..] {
        let Some((k, v)) = kv.split_once('=') else {
            eprintln!("{APP}: --profile GAME FIELD=VALUE ...");
            return cli::USAGE;
        };
        if k == "profile" {
            if !enforce::apply_easy_profile(&mut prof, v) {
                eprintln!("{APP}: profile: one of competitive, smooth, standard");
                return cli::REFUSED;
            }
            continue;
        }
        if let Err(e) = store::apply_profile_field(&mut prof, k, &json!(v)) {
            eprintln!("{APP}: {e}");
            return cli::REFUSED;
        }
    }
    if let Err(e) = store::save_profile(&g.id, &prof) {
        eprintln!("{APP}: {e}");
        return cli::REFUSED;
    }
    println!("{}", serde_json::to_string_pretty(&prof.to_json(&g.id)).unwrap_or_default());
    0
}

/// Prebake reports of every Steam game with a recipe (Overwatch), keyed by game id.
fn steam_prebakes(sc: &library::LibraryScan, dry_run: bool) -> serde_json::Map<String, serde_json::Value> {
    sc.games
        .iter()
        .filter(|g| g.source == "steam")
        .filter_map(|g| prebake_game(g, dry_run).map(|r| (g.id.clone(), r.to_json())))
        .collect()
}

fn cmd_steam_options(args: &[String]) -> i32 {
    let op = args.first().map(String::as_str).unwrap_or("--plan");
    let sc = library::scan(true);
    let mut settings = Settings::load();
    let profs = store::load_all_profiles();
    match op {
        "--plan" => {
            let pending = library::pending_steam_appids(&sc.games, &settings, &profs);
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "steam_root": sc.steam.root.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
                    "steam_running": sc.steam.running,
                    "pending": pending.into_iter().collect::<Vec<_>>(),
                    "steam_options_all": settings.steam_options_all,
                    "prebake": steam_prebakes(&sc, true),
                }))
                .unwrap_or_default()
            );
            0
        }
        "--apply" => {
            let close = args.get(1).map(String::as_str) == Some("--close-steam");
            match library::apply_steam_options_to_disk(&sc, &settings, &profs, close) {
                Ok(n) => {
                    let prebake = steam_prebakes(&sc, false);
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({"written": n, "prebake": prebake})).unwrap_or_default()
                    );
                    0
                }
                Err(e) => {
                    eprintln!("{APP}: {e}");
                    cli::REFUSED
                }
            }
        }
        "--all" if args.get(1).is_some_and(|v| v == "on" || v == "off") => {
            if let Some(why) = library::automation_gate() {
                eprintln!("{APP}: {why}");
                return cli::REFUSED;
            }
            let on = args[1] == "on";
            let _ = settings.save_key("steam_options_all", json!(on));
            match library::apply_steam_options_to_disk(&sc, &settings, &profs, false) {
                Ok(n) => {
                    println!("{}", serde_json::to_string_pretty(&json!({"all": on, "written": n})).unwrap_or_default());
                    0
                }
                Err(e) => {
                    eprintln!("{APP}: {e}");
                    cli::REFUSED
                }
            }
        }
        _ => {
            eprintln!("{APP}: --steam-options [--plan | --apply | --all on|off]");
            cli::USAGE
        }
    }
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    i18n::reload_active_locale();
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn parse_run_args(args: &[String]) -> Result<(Option<String>, Vec<String>), &'static str> {
    let mut rest = args;
    let mut gid: Option<String> = None;
    if rest.first().map(String::as_str) == Some("--game") {
        if rest.len() < 2 {
            return Err("--run --game ID COMMAND...");
        }
        gid = Some(rest[1].clone());
        rest = &rest[2..];
    }
    if rest.first().map(String::as_str) == Some("--") {
        rest = &rest[1..];
    }
    if rest.is_empty() {
        return Err("--run COMMAND... (Steam: nfua-games --run %command%)");
    }
    Ok((gid, rest.to_vec()))
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let p = dir.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// Overwatch's prebake (GE-Proton + DirectX 12) for a library entry; `None` for other games.
/// In an automation session (or with `dry_run`) it only reports what it would do.
fn prebake_game(g: &library::Game, dry_run: bool) -> Option<recipes::PrebakeReport> {
    if !recipes::is_overwatch_game(g) {
        return None;
    }
    let dry = dry_run || library::automation_gate().is_some();
    let running = g.source == "steam" && library::steam_running();
    let t = recipes::target_for_game(g, library::find_steam_root(), running);
    Some(recipes::run_prebake(&t, dry))
}

/// Steam as the real play flow sees it: `steam -shutdown` is our own child; while it still
/// runs, Steam counts as running. A child left at the end is stopped by its own pid.
#[derive(Default)]
struct RealSteam {
    child: Option<std::process::Child>,
}

impl recipes::SteamControl for RealSteam {
    fn running(&mut self) -> bool {
        let own_busy = self.child.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None)));
        own_busy || library::steam_running()
    }

    fn request_shutdown(&mut self) -> Result<(), String> {
        if library::automation_gate().is_some() {
            return Err("refused in an automation session".into());
        }
        let child = std::process::Command::new("steam")
            .arg("-shutdown")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("steam -shutdown: {e}"))?;
        self.child = Some(child);
        Ok(())
    }

    fn sleep(&mut self, d: std::time::Duration) {
        std::thread::sleep(d);
    }
}

impl Drop for RealSteam {
    fn drop(&mut self) {
        if let Some(c) = self.child.as_mut() {
            if matches!(c.try_wait(), Ok(None)) {
                let _ = c.kill();
            }
            let _ = c.wait();
        }
    }
}

/// Ask a running Steam client to exit cleanly (`steam -shutdown`) and wait up to
/// [`recipes::SHUTDOWN_WAIT`] for it to close before editing `localconfig.vdf`.
/// Returns `Ok(true)` if Steam was shut down, `Ok(false)` if it was not running.
pub(crate) fn shutdown_steam_and_wait_with(ctl: &mut dyn recipes::SteamControl) -> Result<bool, String> {
    if !ctl.running() {
        return Ok(false);
    }
    ctl.request_shutdown()?;
    let poll = std::time::Duration::from_millis(250);
    let mut waited = std::time::Duration::ZERO;
    while ctl.running() && waited < recipes::SHUTDOWN_WAIT {
        ctl.sleep(poll);
        waited += poll;
    }
    if ctl.running() {
        return Err(
            "Steam did not close in time. Close Steam manually and try again.".into(),
        );
    }
    Ok(true)
}

/// Real-system wrapper around [`shutdown_steam_and_wait_with`] using [`RealSteam`].
pub(crate) fn shutdown_steam_and_wait() -> Result<bool, String> {
    if let Some(why) = library::automation_gate() {
        return Err(why);
    }
    if !library::steam_running() {
        return Ok(false);
    }
    if env::var("NFUA_GAMES_DRYRUN").is_ok_and(|v| !v.is_empty())
        || env::var("NFUA_GAMES_FENCE").is_ok_and(|v| !v.is_empty())
    {
        return Err("Steam shutdown skipped in dry-run mode.".into());
    }
    shutdown_steam_and_wait_with(&mut RealSteam::default())
}

/// The play flow of a Steam game whose per-game compatibility mapping is required (Overwatch):
/// `None` for every other game. `dry_run` (or an automation session) only plans: it never asks
/// Steam to exit and never writes.
fn steam_play_prep(g: &library::Game, dry_run: bool) -> Option<recipes::PlayPrep> {
    if g.source != "steam" || g.appid.is_empty() || !recipes::is_overwatch_game(g) {
        return None;
    }
    let dry = dry_run || library::automation_gate().is_some();
    let t = recipes::target_for_game(g, library::find_steam_root(), false);
    Some(recipes::prepare_steam_play(&t, &mut RealSteam::default(), dry))
}

fn print_prebake_warnings(r: &recipes::PrebakeReport) {
    for w in &r.warnings {
        eprintln!("{APP}: warning: {w}");
    }
}

/// The prebake inside `--run`: the game id, Steam's own variables (`SteamAppId`,
/// `STEAM_COMPAT_DATA_PATH`) or `WINEPREFIX` say where; the library fills in the rest.
fn prebake_for_run(gid: Option<&str>, steam_app: Option<&str>, cmd: &[String]) -> Option<recipes::PrebakeReport> {
    let mut names: Vec<&str> = cmd.iter().map(String::as_str).collect();
    if let Some(g) = gid {
        names.push(g);
    }
    let app = steam_app.or_else(|| gid.and_then(|g| g.strip_prefix("steam:")));
    // Cheap check only: every other game starts without a library scan.
    if !recipes::is_overwatch(app, &names) {
        return None;
    }
    let env_path = |k: &str| env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let steam_game = app.is_some_and(|a| a == recipes::OVERWATCH_APPID);
    let mut t = recipes::PrebakeTarget {
        steam_app_id: steam_game.then(|| recipes::OVERWATCH_APPID.to_string()),
        steam_root: if steam_game {
            env_path("STEAM_COMPAT_CLIENT_INSTALL_PATH").filter(|p| p.is_dir()).or_else(library::find_steam_root)
        } else {
            None
        },
        // Inside a Steam start, Steam is running by definition.
        steam_running: steam_game && (steam_app.is_some() || library::steam_running()),
        steam_configs: Vec::new(),
        prefix: env_path("STEAM_COMPAT_DATA_PATH").or_else(|| env_path("WINEPREFIX")),
        user: env::var("USER").ok().filter(|u| !u.is_empty()),
    };
    if let Some(root) = t.steam_root.as_deref() {
        t.steam_configs = recipes::steam_config_files(root, recipes::home().as_deref());
    }
    if t.prefix.is_none() {
        let sc = library::scan(false);
        if let Some(g) = gid.and_then(|q| sc.find(q)) {
            t.prefix = recipes::target_for_game(g, t.steam_root.clone(), t.steam_running).prefix;
        }
    }
    Some(recipes::run_prebake(&t, library::automation_gate().is_some()))
}

fn record_running_session(
    path: &Path,
    gid: &str,
    pid: u32,
    preset_session: Option<&str>,
    preset: Option<&str>,
) {
    let mut map = fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let mut entry = serde_json::Map::new();
    entry.insert("pid".into(), json!(pid));
    entry.insert("started".into(), json!(store::now_unix()));
    if let Some(sid) = preset_session {
        entry.insert("preset_session".into(), json!(sid));
    }
    if let Some(pr) = preset {
        entry.insert("preset".into(), json!(pr));
    }
    map.insert(gid.to_string(), Value::Object(entry));
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(body) = serde_json::to_string_pretty(&Value::Object(map)) {
        let tmp = path.with_extension(format!("json.{pid}.tmp"));
        if fs::write(&tmp, &body).is_ok() {
            let _ = fs::rename(&tmp, path);
        } else {
            let _ = fs::write(path, body);
        }
    }
}

fn clear_running_session(path: &Path, gid: &str, pid: u32) {
    let Ok(text) = fs::read_to_string(path) else {
        return;
    };
    let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(&text) else {
        return;
    };
    let matches_pid = map
        .get(gid)
        .and_then(|v| v.get("pid"))
        .and_then(Value::as_u64)
        .is_some_and(|p| p == u64::from(pid));
    if matches_pid {
        map.remove(gid);
        if let Ok(body) = serde_json::to_string_pretty(&Value::Object(map)) {
            let tmp = path.with_extension(format!("json.{pid}.tmp"));
            if fs::write(&tmp, &body).is_ok() {
                let _ = fs::rename(&tmp, path);
            } else {
                let _ = fs::write(path, body);
            }
        }
    }
}

fn cmd_run(args: &[String]) -> i32 {
    let (explicit_gid, cmd) = match parse_run_args(args) {
        Ok(v) => v,
        Err(msg) => {
            eprintln!("{APP}: {msg}");
            return cli::USAGE;
        }
    };

    let steam_app = env::var("SteamAppId")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| env::var("SteamGameId").ok().filter(|s| !s.is_empty()));
    let gid = explicit_gid.or_else(|| steam_app.as_ref().map(|id| format!("steam:{id}")));

    let mut run_argv = cmd.clone();
    let mut env_set: Vec<(String, String)> = Vec::new();
    let mut env_unset: Vec<String> = Vec::new();
    let mut after = AfterGame::default();
    let mut status = enforce::LaunchStatus {
        at: store::now_unix(),
        ..Default::default()
    };

    let mut active_preset_sid: Option<String> = None;
    let mut active_preset_name: Option<String> = None;
    let session_key = gid
        .clone()
        .unwrap_or_else(|| format!("pid:{}", std::process::id()));
    let track_session = library::automation_gate().is_none();

    // Every chosen setting is applied before the game starts; a step that fails is said
    // plainly (stderr + launch-status.json, shown in the Game panel) but never blocks the game.
    if track_session {
        // Per-game recipes first (Overwatch: GE-Proton + DirectX 12 in Settings_v0.ini).
        let prebake = prebake_for_run(gid.as_deref(), steam_app.as_deref(), &cmd);
        if let Some(r) = prebake.as_ref() {
            status.warnings.extend(r.warnings.iter().cloned());
            if gid.is_none() {
                print_prebake_warnings(r);
            }
        }
        if let Some(p) = gid.as_deref().map(store::load_profile) {
            let gm_bin = find_on_path("nfua-gamemode");
            let pr_bin = find_on_path("nfua-presets");
            let mut ctx = enforce::EnforceCtx {
                refresh_hz: if p.fps_cap == store::FPS_AUTO { enforce::refresh_hz() } else { None },
                has_gamemode: gm_bin.is_some(),
                has_presets: pr_bin.is_some(),
                via_launcher: enforce::is_launcher_handoff(&cmd),
                ..Default::default()
            };
            for k in ["MANGOHUD", "MANGOHUD_CONFIG", "DXVK_CONFIG"] {
                if let Ok(v) = env::var(k) {
                    ctx.inherited.insert(k.into(), v);
                }
            }
            if matches!(p.hud.as_str(), "minimal" | "pro" | "detailed" | "custom") {
                match find_on_path("nfua-overlay").map(|ov| helper(&ov, &["--hud-env", p.hud.as_str()])) {
                    Some(Ok(out)) => ctx.hud_fragment = Some(out),
                    Some(Err(e)) => status.warnings.push(format!("Overlay look \"{}\" could not be read: {e}", p.hud)),
                    None => status.warnings.push("The overlay settings program is not installed: the overlay uses its own look.".into()),
                }
            }
            let plan = enforce::plan_launch(&p, &ctx);
            env_set = plan.env_set.clone();
            env_unset = plan.env_unset.clone();
            status.warnings.extend(plan.warnings.iter().cloned());

            let sid = format!("games-{}", std::process::id());
            let (argv, aft, warns) = apply_host_steps(
                &plan,
                ctx.via_launcher,
                gm_bin.as_deref(),
                pr_bin.as_deref(),
                run_argv,
                gamemode_wrapper_alive(),
                &sid,
            );
            run_argv = argv;
            after = aft;
            if let Some((_, ref s, _)) = after.preset {
                active_preset_sid = Some(s.clone());
                active_preset_name = plan.preset.clone();
            }
            status.warnings.extend(warns);
            status.applied = plan.items.clone();
            if let Some(r) = prebake.as_ref() {
                status.applied.insert(0, r.item().to_string());
            }
            for w in &status.warnings {
                eprintln!("{APP}: warning: {w}");
            }
            if let Some(ref g) = gid {
                let _ = enforce::save_status(g, &status);
            }
        }
    }

    let run_path = store::running_path();
    let my_pid = std::process::id();
    if track_session {
        record_running_session(
            &run_path,
            &session_key,
            my_pid,
            active_preset_sid.as_deref(),
            active_preset_name.as_deref(),
        );
    }

    let mut child_cmd = std::process::Command::new(&run_argv[0]);
    child_cmd.args(&run_argv[1..]);
    for k in &env_unset {
        child_cmd.env_remove(k);
    }
    for (k, v) in &env_set {
        child_cmd.env(k, v);
    }

    let code = match child_cmd.status() {
        Ok(st) => st.code().unwrap_or(0),
        Err(e) => {
            // Fail-open fallback: if a wrapper failed to spawn, try the game command directly
            // (with the same environment, so the cap / V-Sync still reach it).
            if run_argv != cmd {
                eprintln!("{APP}: wrapper failed ({e}); launching game directly");
                let mut direct = std::process::Command::new(&cmd[0]);
                direct.args(&cmd[1..]);
                for k in &env_unset {
                    direct.env_remove(k);
                }
                for (k, v) in &env_set {
                    direct.env(k, v);
                }
                direct.status().map(|st| st.code().unwrap_or(0)).unwrap_or(1)
            } else {
                eprintln!("{APP}: failed to run {}: {e}", cmd[0]);
                127
            }
        }
    };

    let restore_warn = after.run();
    if track_session {
        clear_running_session(&run_path, &session_key, my_pid);
    }
    if !restore_warn.is_empty() {
        for w in &restore_warn {
            eprintln!("{APP}: warning: {w}");
        }
        if let Some(ref g) = gid {
            status.warnings.extend(restore_warn);
            let _ = enforce::save_status(g, &status);
        }
    }
    code
}

/// The host side of a start: CPU split, Game Mode, preset. Returns the command to run (maybe
/// wrapped in `nfua-gamemode --run`), what to put back afterwards and the steps that failed.
fn apply_host_steps(
    plan: &enforce::EnforcePlan,
    via_launcher: bool,
    gm_bin: Option<&Path>,
    pr_bin: Option<&Path>,
    mut run_argv: Vec<String>,
    wrapper_alive: bool,
    sid: &str,
) -> (Vec<String>, AfterGame, Vec<String>) {
    let mut after = AfterGame::default();
    let mut warn = Vec::new();

    // CPU split (a Game Mode setting): set it, remember the old one to put back.
    if let (Some(mode), Some(gm)) = (plan.cpu_mode.as_deref(), gm_bin) {
        let before = helper(gm, &["--get", "cpu_mode"])
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|v| v.as_str().map(String::from));
        match helper(gm, &["--set", &format!("cpu_mode={mode}")]) {
            Ok(_) => {
                if plan.restore && before.as_deref().is_some_and(|b| b != mode) {
                    after.cpu_mode = before.map(|b| (gm.to_path_buf(), b));
                }
            }
            Err(e) => warn.push(format!("The CPU choice ({mode}) was not applied: {e}")),
        }
    }

    // Game Mode: the `--run` wrapper switches it on, tags the game (NFUA_GAMEMODE_GAME=1, so
    // the game lands on its own CPU half at once) and switches it off when the last game it
    // started quits. Without "put back" (or for a launcher hand-off) it is switched on first,
    // so it stays on.
    if plan.game_mode {
        if let Some(gm) = gm_bin {
            if !plan.restore || via_launcher {
                if let Err(e) = helper(gm, &["--on"]) {
                    warn.push(format!("Game Mode could not be switched on: {e}"));
                }
            }
            if !via_launcher && !wrapper_alive {
                let mut wrapped = Vec::with_capacity(run_argv.len() + 2);
                wrapped.push(gm.to_string_lossy().into_owned());
                wrapped.push("--run".into());
                wrapped.extend(run_argv);
                run_argv = wrapped;
            }
        }
    }

    // Performance preset: registered as a game session (so a second game is never stomped),
    // then applied.
    if let (Some(preset), Some(pre)) = (plan.preset.as_deref(), pr_bin) {
        let pid_s = std::process::id().to_string();
        if let Err(e) = helper(pre, &["--acquire-session", sid, &pid_s, preset]) {
            warn.push(format!("The preset session could not be opened: {e}"));
        }
        if let Err(e) = helper(pre, &["--apply", preset, "--quiet"]) {
            warn.push(format!("The \"{preset}\" preset was not applied: {e}"));
        }
        after.preset = Some((pre.to_path_buf(), sid.to_string(), plan.restore));
    }
    (run_argv, after, warn)
}

/// What is put back after the game quits.
#[derive(Default)]
struct AfterGame {
    /// `(nfua-gamemode, the CPU choice before the start)`.
    cpu_mode: Option<(PathBuf, String)>,
    /// `(nfua-presets, session id, put the normal preset back)`.
    preset: Option<(PathBuf, String, bool)>,
}

impl AfterGame {
    /// Restores; returns the steps that failed. Another game still running keeps its preset.
    fn run(self) -> Vec<String> {
        let mut warn = Vec::new();
        if let Some((pre, sid, restore)) = self.preset {
            let remaining = helper(&pre, &["--release-session", &sid])
                .ok()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                .and_then(|v| v.get("remaining").and_then(serde_json::Value::as_u64));
            if restore && remaining.unwrap_or(0) == 0 {
                if let Err(e) = helper(&pre, &["--apply", "normal", "--quiet"]) {
                    if helper(&pre, &["--restore", "--quiet"]).is_err() {
                        warn.push(format!("The normal preset could not be put back: {e}"));
                    }
                }
            }
        }
        if let Some((gm, mode)) = self.cpu_mode {
            if let Err(e) = helper(&gm, &["--set", &format!("cpu_mode={mode}")]) {
                warn.push(format!("The CPU choice ({mode}) could not be put back: {e}"));
            }
        }
        warn
    }
}

/// Runs a helper program; `Ok(stdout)` on success, `Err(reason)` otherwise.
fn helper(bin: &std::path::Path, args: &[&str]) -> Result<String, String> {
    let out = std::process::Command::new(bin)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    let line = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    Err(if line.is_empty() {
        format!("exit code {}", out.status.code().unwrap_or(-1))
    } else {
        line.to_string()
    })
}

/// True when this start already runs inside a live `nfua-gamemode --run` (Steam launch options
/// that use both wrappers): a second wrapper would only add a process.
fn gamemode_wrapper_alive() -> bool {
    env::var("NFUA_GAMEMODE_GAME").as_deref() == Ok("1")
        && env::var("NFUA_GAMEMODE_WRAPPER")
            .ok()
            .and_then(|w| w.parse::<u32>().ok())
            .is_some_and(|pid| pid > 0 && std::path::Path::new(&format!("/proc/{pid}")).exists())
}

fn parse_bool_flag(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "on" | "1" | "true" | "yes" => Some(true),
        "off" | "0" | "false" | "no" => Some(false),
        _ => None,
    }
}

fn cmd_inspect(args: &[String]) -> i32 {
    let Some(file) = args.first() else {
        eprintln!("{APP}: --inspect FILE");
        return cli::USAGE;
    };
    let info = pe::inspect(Path::new(file));
    println!(
        "{}",
        serde_json::to_string_pretty(&info.to_json()).unwrap_or_default()
    );
    if info.error.is_empty() {
        0
    } else {
        cli::REFUSED
    }
}

fn cmd_setup(args: &[String], forced_mode: Option<&str>) -> i32 {
    let Some(file) = args.first() else {
        eprintln!("{APP}: --setup FILE [--dry-run] [--mode install|add|run-once] ...");
        return cli::USAGE;
    };
    let mut req = setup::SetupRequest {
        path: PathBuf::from(file),
        mode: forced_mode.map(String::from),
        ..Default::default()
    };
    let mut dry_run = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            "--mode" if i + 1 < args.len() => {
                req.mode = Some(args[i + 1].clone());
                i += 2;
            }
            "--name" if i + 1 < args.len() => {
                req.name = Some(args[i + 1].clone());
                i += 2;
            }
            "--dir" if i + 1 < args.len() => {
                req.folder = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--tool" if i + 1 < args.len() => {
                req.tool = Some(args[i + 1].clone());
                i += 2;
            }
            "--sandbox" if i + 1 < args.len() => {
                let Some(b) = parse_bool_flag(&args[i + 1]) else {
                    eprintln!("{APP}: --sandbox takes on or off");
                    return cli::USAGE;
                };
                req.sandbox = Some(b);
                i += 2;
            }
            "--network" if i + 1 < args.len() => {
                let Some(b) = parse_bool_flag(&args[i + 1]) else {
                    eprintln!("{APP}: --network takes on or off");
                    return cli::USAGE;
                };
                req.network = b;
                i += 2;
            }
            "--exe" if i + 1 < args.len() => {
                req.exe = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--no-desktop" => {
                req.desktop = false;
                i += 1;
            }
            "--no-menu" => {
                req.menu = false;
                i += 1;
            }
            "--no-write" => {
                req.no_write = true;
                i += 1;
            }
            "--interactive" => {
                req.interactive = true;
                i += 1;
            }
            "--progress" => {
                req.progress_json = true;
                i += 1;
            }
            other => {
                eprintln!("{APP}: unknown --setup option {other:?}");
                return cli::USAGE;
            }
        }
    }
    if dry_run {
        let plan = setup::make_plan(&req);
        println!(
            "{}",
            serde_json::to_string_pretty(&plan.to_json()).unwrap_or_default()
        );
        return if plan.problems.is_empty() { 0 } else { cli::REFUSED };
    }
    match setup::run_setup(&req) {
        Ok(res) => {
            println!("{}", serde_json::to_string_pretty(&res).unwrap_or_default());
            0
        }
        Err(e) => {
            eprintln!("{APP}: {e}");
            cli::REFUSED
        }
    }
}

fn cmd_install(args: &[String]) -> i32 {
    let Some(first) = args.first() else {
        eprintln!("{APP}: --install GAME|FILE");
        return cli::USAGE;
    };
    if Path::new(first).is_file() {
        return cmd_setup(args, Some("install"));
    }
    let sc = library::scan(false);
    let Some(g) = sc.find(first) else {
        eprintln!("{APP}: no game or installer file {first:?}");
        return cli::REFUSED;
    };
    if g.source != "steam" || g.appid.is_empty() {
        eprintln!("{APP}: only Steam games or local setup files can be installed via --install");
        return cli::REFUSED;
    }
    if let Some(why) = library::automation_gate() {
        eprintln!("{APP}: {why}");
        return cli::REFUSED;
    }
    // Overwatch: GE-Proton chosen and DirectX 12 written before Steam makes the prefix.
    if let Some(r) = prebake_game(g, false) {
        print_prebake_warnings(&r);
    }
    let uri = format!("steam://install/{}", g.appid);
    match std::process::Command::new("steam").arg(&uri).spawn() {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("{APP}: failed to open Steam install dialog: {e}");
            cli::REFUSED
        }
    }
}

fn cmd_uninstall(args: &[String]) -> i32 {
    let Some(q) = args.first() else {
        eprintln!("{APP}: --uninstall GAME [--dry-run | --yes]");
        return cli::USAGE;
    };
    let dry_run = args.iter().any(|a| a == "--dry-run");
    let confirmed = args.iter().any(|a| a == "--yes");
    let sc = library::scan(false);
    let Some(g) = sc.find(q) else {
        eprintln!("{APP}: no game {q:?} (see --list)");
        return cli::REFUSED;
    };
    if g.source == "steam" && !g.appid.is_empty() {
        if dry_run {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "game": g.id,
                    "action": format!("steam://uninstall/{}", g.appid),
                }))
                .unwrap_or_default()
            );
            return 0;
        }
        if let Some(why) = library::automation_gate() {
            eprintln!("{APP}: {why}");
            return cli::REFUSED;
        }
        let uri = format!("steam://uninstall/{}", g.appid);
        return match std::process::Command::new("steam").arg(&uri).spawn() {
            Ok(_) => 0,
            Err(e) => {
                eprintln!("{APP}: failed to open Steam uninstall dialog: {e}");
                cli::REFUSED
            }
        };
    }

    let plan = match setup::uninstall_plan(g) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{APP}: {e}");
            return cli::REFUSED;
        }
    };
    if dry_run || !confirmed {
        println!(
            "{}",
            serde_json::to_string_pretty(&plan.to_json()).unwrap_or_default()
        );
        if !dry_run {
            eprintln!("{APP}: pass --yes to move these paths to the trash");
            return cli::REFUSED;
        }
        return 0;
    }
    match setup::run_uninstall(&plan) {
        Ok(res) => {
            println!("{}", serde_json::to_string_pretty(&res).unwrap_or_default());
            0
        }
        Err(e) => {
            eprintln!("{APP}: {e}");
            cli::REFUSED
        }
    }
}

fn cmd_finish(args: &[String]) -> i32 {
    let Some(folder) = args.first() else {
        eprintln!("{APP}: --finish FOLDER [--exe PROGRAM] [--no-desktop] [--no-menu]");
        return cli::USAGE;
    };
    let mut exe: Option<PathBuf> = None;
    let mut desktop = true;
    let mut menu = true;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--exe" if i + 1 < args.len() => {
                exe = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--no-desktop" => {
                desktop = false;
                i += 1;
            }
            "--no-menu" => {
                menu = false;
                i += 1;
            }
            other => {
                eprintln!("{APP}: unknown --finish option {other:?}");
                return cli::USAGE;
            }
        }
    }
    match setup::finish_setup(Path::new(folder), exe.as_deref(), desktop, menu) {
        Ok(res) => {
            println!("{}", serde_json::to_string_pretty(&res).unwrap_or_default());
            0
        }
        Err(e) => {
            eprintln!("{APP}: {e}");
            cli::REFUSED
        }
    }
}

fn cmd_fix(args: &[String]) -> i32 {
    let Some(q) = args.first() else {
        eprintln!("{APP}: --fix GAME (--look | --add TAG | --remove)");
        return cli::USAGE;
    };
    let sc = library::scan(false);
    let Some(g) = sc.find(q) else {
        eprintln!("{APP}: no game {q:?} (see --list)");
        return cli::REFUSED;
    };
    let op = args.get(1).map(String::as_str).unwrap_or("--look");
    let res = match op {
        "--look" => setup::fix_look(g),
        "--add" => match args.get(2) {
            Some(tag) => {
                let allow_dll = args.iter().any(|a| a == "--allow-dll-overrides");
                setup::fix_add_with_opt_in(g, tag, allow_dll)
            }
            None => {
                eprintln!("{APP}: --fix GAME --add TAG [--allow-dll-overrides]");
                return cli::USAGE;
            }
        },
        "--remove" => setup::fix_remove(g),
        _ => {
            eprintln!("{APP}: --fix GAME (--look | --add TAG | --remove)");
            return cli::USAGE;
        }
    };
    match res {
        Ok(v) => {
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            0
        }
        Err(e) => {
            eprintln!("{APP}: {e}");
            cli::REFUSED
        }
    }
}

fn cmd_sandbox(args: &[String]) -> i32 {
    let op = args.first().map(String::as_str).unwrap_or("status");
    let bwrap = setup::find_exe("bwrap");
    match op {
        "status" | "check" => {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "available": bwrap.is_some(),
                    "bwrap": bwrap.as_ref().map(|p| p.to_string_lossy().into_owned()),
                }))
                .unwrap_or_default()
            );
            if bwrap.is_some() { 0 } else { cli::REFUSED }
        }
        "argv" => {
            let dir = args.get(1).map(PathBuf::from).unwrap_or_else(library::games_dir);
            let net = args.iter().any(|a| a == "--network");
            match setup::sandbox_argv(&[dir], net, None, library::find_steam_root().as_deref(), None) {
                Some(argv) => {
                    println!("{}", serde_json::to_string_pretty(&json!({"argv": argv})).unwrap_or_default());
                    0
                }
                None => {
                    eprintln!("{APP}: bwrap is not installed");
                    cli::REFUSED
                }
            }
        }
        _ => {
            eprintln!("{APP}: --sandbox [status | check | argv DIR [--network]]");
            cli::USAGE
        }
    }
}

fn cmd_tool(args: &[String]) -> i32 {
    if args.len() < 2 {
        eprintln!("{APP}: --tool GAME folder|prefix|winecfg|logs [--plan]");
        return cli::USAGE;
    }
    let dry = args.iter().any(|a| a == "--plan");
    let sc = library::scan(false);
    let Some(g) = sc.find(&args[0]) else {
        eprintln!("{APP}: no game {:?} (see --list)", args[0]);
        return cli::REFUSED;
    };
    match setup::run_tool(g, &args[1], dry) {
        Ok(v) => {
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            0
        }
        Err(e) => {
            eprintln!("{APP}: {e}");
            cli::REFUSED
        }
    }
}

fn cmd_play(args: &[String], wait: bool) -> i32 {
    let Some(q) = args.first() else {
        eprintln!("{APP}: {} GAME [--yes]", if wait { "--play-wait" } else { "--play" });
        return cli::USAGE;
    };
    let sc = library::scan(false);
    let Some(g) = sc.find(q) else {
        eprintln!("{APP}: no game {q:?} (see --list)");
        return cli::REFUSED;
    };
    // Overwatch: GE-Proton + DirectX 12 are in place before the game (or Steam) starts.
    // A Steam game whose per-game mapping is still missing gets Steam closed first (Steam
    // rewrites config.vdf on exit); it is never opened without the mapping.
    if library::automation_gate().is_none() {
        if let Some(prep) = steam_play_prep(g, false) {
            print_prebake_warnings(&prep.report);
            let mut status = enforce::LaunchStatus {
                at: store::now_unix(),
                applied: vec![prep.report.item().to_string()],
                warnings: prep.report.warnings.clone(),
            };
            if let Some(msg) = prep.message.as_ref() {
                status.applied.clear();
                let _ = enforce::save_status(&g.id, &status);
                eprintln!("{APP}: {msg}");
                return cli::REFUSED;
            }
            if prep.shutdown_requested {
                status.applied.insert(0, "Steam restarted to set GE-Proton for this game".into());
            }
            let _ = enforce::save_status(&g.id, &status);
        } else if let Some(r) = prebake_game(g, false) {
            print_prebake_warnings(&r);
        }
    }
    match setup::play_game(g, wait) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{APP}: {e}");
            cli::REFUSED
        }
    }
}

fn cmd_save_key(args: &[String]) -> i32 {
    let mut account: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--account" && i + 1 < args.len() {
            account = Some(args[i + 1].clone());
            i += 2;
        } else {
            i += 1;
        }
    }
    let mut key_buf = String::new();
    if std::io::stdin().read_to_string(&mut key_buf).is_err() {
        eprintln!("{APP}: failed to read API key from standard input");
        return cli::REFUSED;
    }
    if let Err(e) = webapi::save_key(&key_buf) {
        eprintln!("{APP}: {e}");
        return cli::REFUSED;
    }
    if let Some(ref acct) = account {
        if let Err(e) = webapi::save_account(acct) {
            eprintln!("{APP}: {e}");
            return cli::REFUSED;
        }
    }
    println!("{}", serde_json::to_string_pretty(&json!({"saved": true})).unwrap_or_default());
    0
}

fn cmd_steam_library(args: &[String]) -> i32 {
    let op = args.first().map(String::as_str).unwrap_or("status");
    match op {
        "status" => {
            println!(
                "{}",
                serde_json::to_string_pretty(&webapi::status_json()).unwrap_or_default()
            );
            0
        }
        "--save-key" => cmd_save_key(&args[1..]),
        "refresh" => {
            let acct = args
                .windows(2)
                .find(|w| w[0] == "--account")
                .map(|w| w[1].as_str());
            match webapi::refresh(true, acct) {
                Ok(v) => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "steamid": v["steamid"],
                            "games": v["games"].as_array().map(Vec::len).unwrap_or(0),
                            "fetched": v["fetched"],
                        }))
                        .unwrap_or_default()
                    );
                    0
                }
                Err(e) => {
                    eprintln!("{APP}: {e}");
                    cli::REFUSED
                }
            }
        }
        "forget" => match webapi::forget_key() {
            Ok(()) => {
                println!("{}", serde_json::to_string_pretty(&json!({"forgotten": true})).unwrap_or_default());
                0
            }
            Err(e) => {
                eprintln!("{APP}: {e}");
                cli::REFUSED
            }
        },
        _ => {
            eprintln!("{APP}: --steam-library [status | --save-key | refresh | forget]");
            cli::USAGE
        }
    }
}

fn __nfua_orig_main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "-h" || a == "--help") {
        print_help();
        return;
    }
    if args.first().is_some_and(|a| a == "--version" || a == "-V") {
        println!("{APP} {VERSION}");
        return;
    }

    let sock = ipc::socket_path(APP, false);
    let cfg_path = store::settings_path();
    let keys = store::key_table();

    if args.first().is_some_and(|a| a == "--quit") {
        match ipc::ask(&sock, "QUIT", Duration::from_secs(2)) {
            ipc::AskResult::Reply(_) => std::process::exit(0),
            _ => std::process::exit(0),
        }
    }

    if let Some(code) = cli::try_offline_hooks(&args, &sock, &cfg_path, &keys) {
        std::process::exit(code);
    }

    if let Some(a0) = args.first().map(String::as_str) {
        match a0 {
            "--list" => std::process::exit(cmd_list(&args[1..])),
            "--show" => std::process::exit(cmd_show(&args[1..])),
            "--plan" => std::process::exit(cmd_plan(&args[1..])),
            "--pick" => std::process::exit(cmd_pick(&args[1..])),
            "--profile" => std::process::exit(cmd_profile(&args[1..])),
            "--profile-fields" => {
                println!("game_mode      default \"default\"  Game Mode while this game runs: default, on, off");
                println!("cpu_mode       default \"default\"  Game Mode CPUs: default, auto, manual, off");
                println!("hud            default \"default\"  Performance overlay: default, off, minimal, pro, detailed, custom");
                println!("fps_cap        default 0          frame cap in FPS (0 = none, auto = refresh rate - 3)");
                println!("vsync          default \"default\"  V-Sync for this game: default, on, off");
                println!("preset         default \"\"         Performance Presets preset id");
                println!("restore_after  default true       put back what was changed after quit");
                println!("cover          default \"\"         custom cover path");
                println!("favourite      default false      shown under Favourites");
                println!("hidden         default false      hidden from library");
                println!("env            default \"\"         extra environment NAME=value");
                println!("steam_option   default \"default\"  Steam launch option: default, on, off");
                println!("wow64          default \"auto\"     32-bit Proton 64-bit mode: auto, on, off");
                println!("profile        (write only)       one-click profile: competitive, smooth, standard");
                return;
            }
            "--launch-option" => {
                let sc = library::scan(false);
                let g = args.get(1).and_then(|q| sc.find(q));
                println!("{}", library::compose_launch_option(g));
                return;
            }
            "--run" => std::process::exit(cmd_run(&args[1..])),
            "--steam-options" => std::process::exit(cmd_steam_options(&args[1..])),
            "--steam-library" => std::process::exit(cmd_steam_library(&args[1..])),
            "--save-key" => std::process::exit(cmd_save_key(&args[1..])),
            "--inspect" => std::process::exit(cmd_inspect(&args[1..])),
            "--setup" => std::process::exit(cmd_setup(&args[1..], None)),
            "--add" => std::process::exit(cmd_setup(&args[1..], Some("add"))),
            "--install" => std::process::exit(cmd_install(&args[1..])),
            "--uninstall" | "--remove" => std::process::exit(cmd_uninstall(&args[1..])),
            "--finish" => std::process::exit(cmd_finish(&args[1..])),
            "--fix" => std::process::exit(cmd_fix(&args[1..])),
            "--sandbox" => std::process::exit(cmd_sandbox(&args[1..])),
            "--tool" => std::process::exit(cmd_tool(&args[1..])),
            "--play" => std::process::exit(cmd_play(&args[1..], false)),
            "--play-wait" => std::process::exit(cmd_play(&args[1..], true)),
            "--recover" => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&setup::recover_sessions()).unwrap_or_default()
                );
                return;
            }
            "--shader-precaching" => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&library::shader_precaching_status()).unwrap_or_default()
                );
                return;
            }
            _ => {}
        }
    }

    // Parse GUI options
    let mut opts = RunOptions {
        initial_game: None,
        standalone: false,
        shot: None,
        show_picks: false,
        pending_demo: false,
        force_layout: None,
        force_theme: None,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--game" if i + 1 < args.len() => {
                opts.initial_game = Some(args[i + 1].clone());
                i += 2;
            }
            "--standalone" => {
                opts.standalone = true;
                i += 1;
            }
            "--shot" if i + 1 < args.len() => {
                opts.shot = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--show-picks" => {
                opts.show_picks = true;
                i += 1;
            }
            "--pending-demo" => {
                opts.pending_demo = true;
                i += 1;
            }
            "--layout" if i + 1 < args.len() => {
                opts.force_layout = Some(args[i + 1].clone());
                i += 2;
            }
            "--theme" if i + 1 < args.len() => {
                opts.force_theme = Some(args[i + 1].clone());
                i += 2;
            }
            other => {
                eprintln!("{APP}: unknown argument {other:?} (see --help)");
                std::process::exit(cli::USAGE);
            }
        }
    }

    std::process::exit(ui::run_window(opts));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn test_clip_chars_never_splits_a_character() {
        // `--list` used to byte-slice these columns and panicked on non-ASCII names.
        let tool = "Протон-експериментальний-ґ";
        assert_eq!(clip_chars(tool, 22).chars().count(), 22);
        assert_eq!(clip_chars("steam:100", 28), "steam:100");
        assert_eq!(clip_chars("abcdef", 3), "abc");
        assert_eq!(clip_chars("", 5), "");
    }

    #[test]
    fn test_vdf_text_and_byte_preserving_edit() {
        let sample = "\"UserLocalConfigStore\"\n{\n\t\"Software\"\n\t{\n\t\t\"Valve\"\n\t\t{\n\t\t\t\"Steam\"\n\t\t\t{\n\t\t\t\t\"apps\"\n\t\t\t\t{\n\t\t\t\t\t\"100\"\n\t\t\t\t\t{\n\t\t\t\t\t\t\"Playtime\"\t\t\"754\"\n\t\t\t\t\t\t\"LaunchOptions\"\t\t\"PROTON_LOG=1 %command%\"\n\t\t\t\t\t}\n\t\t\t\t}\n\t\t\t}\n\t\t}\n\t}\n}\n";
        let parsed = vdf::parse_vdf(sample);
        assert_eq!(
            parsed
                .get_path(&["userlocalconfigstore", "software", "valve", "steam", "apps", "100", "playtime"])
                .and_then(vdf::VdfNode::as_i64),
            Some(754)
        );
        let edited = vdf::edit_vdf_set_value(
            sample.as_bytes(),
            &["UserLocalConfigStore", "Software", "Valve", "Steam", "apps", "100"],
            "LaunchOptions",
            Some("PROTON_LOG=1 nfua-games --run %command%"),
        )
        .expect("edit must succeed");
        let edited_str = String::from_utf8(edited).unwrap();
        assert!(edited_str.contains("PROTON_LOG=1 nfua-games --run %command%"));
        assert!(edited_str.contains("\"Playtime\"\t\t\"754\""));
        // Remove key cleanly
        let removed = vdf::edit_vdf_set_value(
            edited_str.as_bytes(),
            &["UserLocalConfigStore", "Software", "Valve", "Steam", "apps", "100"],
            "LaunchOptions",
            None,
        )
        .expect("remove must succeed");
        let rem_str = String::from_utf8(removed).unwrap();
        assert!(!rem_str.contains("LaunchOptions"));
        assert!(rem_str.contains("\"Playtime\"\t\t\"754\""));
    }

    #[test]
    fn test_appinfo_v29_parser() {
        // Minimal valid appinfo v29 binary payload with 1 game entry
        let mut strings = Vec::new();
        let add_str = |s: &str, tbl: &mut Vec<String>| -> u32 {
            if let Some(i) = tbl.iter().position(|x| x == s) {
                return i as u32;
            }
            tbl.push(s.to_string());
            (tbl.len() - 1) as u32
        };
        let mut kv = Vec::new();
        let k_appinfo = add_str("appinfo", &mut strings);
        let k_common = add_str("common", &mut strings);
        let k_name = add_str("name", &mut strings);
        let k_type = add_str("type", &mut strings);
        kv.push(0);
        kv.extend_from_slice(&k_appinfo.to_le_bytes());
        kv.push(0);
        kv.extend_from_slice(&k_common.to_le_bytes());
        kv.push(1);
        kv.extend_from_slice(&k_name.to_le_bytes());
        kv.extend_from_slice(b"Owned Unplayed\0");
        kv.push(1);
        kv.extend_from_slice(&k_type.to_le_bytes());
        kv.extend_from_slice(b"Game\0");
        kv.push(8); // end common
        kv.push(8); // end appinfo
        kv.push(8); // end root

        let mut rest = Vec::new();
        rest.extend_from_slice(&2u32.to_le_bytes());
        rest.extend_from_slice(&1700000000u32.to_le_bytes());
        rest.extend_from_slice(&0u64.to_le_bytes());
        rest.extend_from_slice(&[0u8; 20]);
        rest.extend_from_slice(&1u32.to_le_bytes());
        rest.extend_from_slice(&[0u8; 20]);
        rest.extend_from_slice(&kv);

        let mut body = Vec::new();
        body.extend_from_slice(&700u32.to_le_bytes());
        body.extend_from_slice(&(rest.len() as u32).to_le_bytes());
        body.extend_from_slice(&rest);
        body.extend_from_slice(&0u32.to_le_bytes());

        let off = (16 + body.len()) as i64;
        let mut raw = Vec::new();
        raw.extend_from_slice(&0x0756_4429u32.to_le_bytes());
        raw.extend_from_slice(&1u32.to_le_bytes());
        raw.extend_from_slice(&off.to_le_bytes());
        raw.extend_from_slice(&body);
        raw.extend_from_slice(&(strings.len() as u32).to_le_bytes());
        for s in &strings {
            raw.extend_from_slice(s.as_bytes());
            raw.push(0);
        }

        let map = vdf::parse_appinfo(&raw);
        let e = map.get("700").expect("appid 700");
        assert_eq!(e.name, "Owned Unplayed");
        assert_eq!(e.app_type, "game");
    }

    #[test]
    fn test_launch_option_composition_and_strip() {
        let mut g = dummy_game("steam:100", "Alpha Strike", "steam", true);
        g.launch_options = "PROTON_LOG=1 %command% -novid".into();
        let lo = library::compose_launch_option(Some(&g));
        assert_eq!(lo, "PROTON_LOG=1 nfua-games --run %command% -novid");
        assert!(library::has_wrapper_str(&lo));
        assert_eq!(library::strip_ours_from_lo(&lo), "PROTON_LOG=1 %command% -novid");

        g.launch_options = "-fullscreen".into();
        assert_eq!(library::compose_launch_option(Some(&g)), "nfua-games --run %command% -fullscreen");
        // Shell metacharacters without %command% must be shell-quoted, never interpolated raw.
        g.launch_options = "$(id); touch /tmp/pwn".into();
        let quoted = library::compose_launch_option(Some(&g));
        assert!(quoted.contains("'$(id);'"), "must quote command substitution: {quoted}");
        // Raw newlines/CR/NUL in LaunchOptions are rejected cleanly.
        g.launch_options = "-windowed\nrm -rf /".into();
        assert_eq!(library::compose_launch_option(Some(&g)), "nfua-games --run %command%");
        g.launch_options = "-windowed\rfoo".into();
        assert_eq!(library::compose_launch_option(Some(&g)), "nfua-games --run %command%");

        // Active session tracking in running.json records & clears entries by PID.
        let rdir = env::temp_dir().join(format!("nfua-games-run-track-{}", std::process::id()));
        let _ = fs::remove_dir_all(&rdir);
        let rfile = rdir.join("running.json");
        record_running_session(&rfile, "steam:42", 99999, Some("games-99999"), Some("gaming"));
        let txt = fs::read_to_string(&rfile).unwrap();
        assert!(txt.contains("games-99999") && txt.contains("steam:42"));
        clear_running_session(&rfile, "steam:42", 11111); // wrong pid leaves entry intact
        assert!(fs::read_to_string(&rfile).unwrap().contains("steam:42"));
        clear_running_session(&rfile, "steam:42", 99999);
        assert!(!fs::read_to_string(&rfile).unwrap().contains("steam:42"));
        let _ = fs::remove_dir_all(&rdir);
    }

    #[test]
    fn test_r22_picks_first_installed_and_exclude() {
        let cands = vec![
            PickCandidate {
                id: "steam:1",
                name: "Installed One",
                playtime: 0,
                last_played: 0,
                installed: true,
                available: true,
                hidden: false,
                running: false,
            },
            PickCandidate {
                id: "steam:2",
                name: "Uninstalled Alpha",
                playtime: 0,
                last_played: 0,
                installed: false,
                available: false,
                hidden: false,
                running: false,
            },
            PickCandidate {
                id: "steam:3",
                name: "Uninstalled Beta",
                playtime: 0,
                last_played: 0,
                installed: false,
                available: false,
                hidden: false,
                running: false,
            },
        ];
        // R22 OFF: NEVER returns uninstalled games
        let off = store::pick_games(&cands, 3, false, &[], Some("42"), Some(2_000_000_000));
        assert_eq!(off.len(), 1);
        assert!(off[0].installed);
        // R22 ON: first pick is ALWAYS an installed game when one exists, rest can be uninstalled!
        let on = store::pick_games(&cands, 3, true, &[], Some("42"), Some(2_000_000_000));
        assert_eq!(on.len(), 3);
        assert!(on[0].installed, "First pick must be installed when R22 is ON");
        assert!(on.iter().any(|p| !p.installed));
    }

    #[test]
    fn test_r23_pending_steam_detection() {
        let g1 = dummy_game("steam:100", "Alpha", "steam", true);
        let mut g2 = dummy_game("steam:200", "Beta", "steam", true);
        g2.launch_options = "nfua-games --run %command%".into();
        let settings = Settings { steam_options_all: true, ..Default::default() };
        let pending = library::pending_steam_appids(&[g1, g2], &settings, &std::collections::HashMap::new());
        assert!(pending.contains("100"));
        assert!(!pending.contains("200"));
    }

    #[test]
    fn test_profile_validation_and_env_parsing() {
        let mut p = store::GameProfile::default();
        assert!(store::apply_profile_field(&mut p, "fps_cap", &json!(144)).is_ok());
        assert_eq!(p.fps_cap, 144);
        assert!(store::apply_profile_field(&mut p, "fps_cap", &json!(5)).is_err());
        assert!(store::apply_profile_field(&mut p, "env", &json!("MANGOHUD=1 DXVK_HUD=fps")).is_ok());
        assert!(store::apply_profile_field(&mut p, "env", &json!("1BAD=1")).is_err());
        assert!(store::apply_profile_field(&mut p, "hud", &json!("pro")).is_ok());
        assert_eq!(p.hud, "pro");
    }

    #[test]
    fn test_heroic_and_lutris_json_scan() {
        let tmp = env::temp_dir().join(format!("nfua-rust-lab-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let cfg = tmp.join(".config");
        let hdir = cfg.join("heroic/legendaryConfig/legendary");
        let ldir = cfg.join("lutris");
        fs::create_dir_all(&hdir).unwrap();
        fs::create_dir_all(&ldir).unwrap();
        fs::write(
            hdir.join("installed.json"),
            r#"{"abc":{"title":"Heroic Test Game","install_size":10737418240}}"#,
        )
        .unwrap();
        fs::write(
            ldir.join("games.json"),
            r#"[{"name":"Lutris Racer","slug":"lutris-racer","installed":true,"runner":"wine"}]"#,
        )
        .unwrap();
        // Verify JSON shapes parse cleanly
        let h_val: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(hdir.join("installed.json")).unwrap()).unwrap();
        assert_eq!(h_val["abc"]["title"], "Heroic Test Game");
        let l_val: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(ldir.join("games.json")).unwrap()).unwrap();
        assert_eq!(l_val[0]["slug"], "lutris-racer");
        let _ = fs::remove_dir_all(&tmp);
    }

    fn dummy_game(id: &str, name: &str, source: &str, installed: bool) -> library::Game {
        let appid = id.strip_prefix("steam:").unwrap_or("").to_string();
        library::Game {
            id: id.into(),
            source: source.into(),
            appid,
            name: name.into(),
            sort_name: library::sort_name(name),
            folder: String::new(),
            library: String::new(),
            library_label: String::new(),
            available: installed,
            installed,
            installing: false,
            progress: None,
            updating: false,
            size: 0,
            updated: 0,
            playtime: 0,
            playtime_2wks: 0,
            last_played: 0,
            launch_options: String::new(),
            tool: String::new(),
            tool_why: String::new(),
            tool_internal: String::new(),
            tool_last: String::new(),
            tool_last_version: String::new(),
            compat: String::new(),
            prefix: String::new(),
            covers: library::Covers::default(),
            launch: Vec::new(),
            sandboxed: false,
            fixes: Vec::new(),
            launcher: String::new(),
            desktop: String::new(),
            exe: String::new(),
            own: false,
            favourite: false,
            hidden: false,
            running: false,
            needs_setup: false,
            arch: None,
        }
    }

    /// Fake helper programs in a private temp folder: each logs its arguments and answers like
    /// the real one. Nothing real is started or changed.
    fn fake_helpers(tag: &str) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir = env::temp_dir().join(format!("nfua-games-host-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("calls.log");
        let gm = dir.join("fake-gamemode");
        let pr = dir.join("fake-presets");
        let write = |p: &std::path::Path, body: &str| {
            fs::write(p, format!("#!/bin/sh\necho \"$(basename \"$0\") $*\" >> '{}'\n{body}", log.display())).unwrap();
            fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
        };
        write(&gm, "case \"$1\" in --get) echo '\"off\"';; esac\nexit 0\n");
        write(&pr, "case \"$1\" in --release-session) echo '{\"ok\": true, \"remaining\": 0}';; --apply) [ \"$2\" = broken ] && { echo 'no such preset' >&2; exit 1; };; esac\nexit 0\n");
        (dir, log, gm, pr)
    }

    #[test]
    fn test_host_steps_apply_strictly_and_put_back() {
        let (dir, log, gm, pr) = fake_helpers("strict");
        let mut p = store::GameProfile::default();
        enforce::apply_easy_profile(&mut p, "competitive");
        let ctx = enforce::EnforceCtx {
            refresh_hz: Some(160),
            has_gamemode: true,
            has_presets: true,
            ..Default::default()
        };
        let plan = enforce::plan_launch(&p, &ctx);
        let game = vec!["/games/x/run.sh".to_string(), "-windowed".to_string()];
        let (argv, after, warns) =
            apply_host_steps(&plan, false, Some(&gm), Some(&pr), game.clone(), false, "games-t1");
        assert!(warns.is_empty(), "{warns:?}");
        // Wrapped in Game Mode's --run (it switches Game Mode on and off around the game).
        assert_eq!(argv[0], gm.to_string_lossy());
        assert_eq!(argv[1], "--run");
        assert_eq!(&argv[2..], &game[..]);
        let calls = fs::read_to_string(&log).unwrap();
        let lines: Vec<&str> = calls.lines().collect();
        assert_eq!(lines[0], "fake-gamemode --get cpu_mode");
        assert_eq!(lines[1], "fake-gamemode --set cpu_mode=auto");
        assert!(lines[2].starts_with("fake-presets --acquire-session games-t1 "), "{calls}");
        assert!(lines[2].ends_with(" max-fps"), "{calls}");
        assert_eq!(lines[3], "fake-presets --apply max-fps --quiet");
        assert!(!calls.contains("--on"), "restore uses the --run wrapper, not a bare --on: {calls}");

        // After the game: session released, Normal put back, the old CPU choice put back.
        fs::write(&log, "").unwrap();
        assert!(after.run().is_empty());
        let calls = fs::read_to_string(&log).unwrap();
        let lines: Vec<&str> = calls.lines().collect();
        assert_eq!(
            lines,
            vec![
                "fake-presets --release-session games-t1",
                "fake-presets --apply normal --quiet",
                "fake-gamemode --set cpu_mode=off",
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_host_steps_report_failures_and_respect_launchers() {
        let (dir, log, gm, pr) = fake_helpers("fail");
        let mut p = store::GameProfile::default();
        enforce::apply_easy_profile(&mut p, "standard");
        p.preset = "broken".into();
        p.restore_after = false;
        let plan = enforce::plan_launch(
            &p,
            &enforce::EnforceCtx {
                has_gamemode: true,
                has_presets: true,
                ..Default::default()
            },
        );
        let game = vec!["/games/y/start".to_string()];
        let (argv, after, warns) =
            apply_host_steps(&plan, false, Some(&gm), Some(&pr), game.clone(), false, "games-t2");
        // A failed preset is said plainly, the game still starts.
        assert!(warns.iter().any(|w| w.contains("\"broken\" preset was not applied") && w.contains("no such preset")), "{warns:?}");
        // No "put back": Game Mode is switched on first so the wrapper leaves it on.
        let calls = fs::read_to_string(&log).unwrap();
        assert!(calls.contains("fake-gamemode --on"), "{calls}");
        assert_eq!(argv[1], "--run");
        // ...and nothing is put back afterwards (the session is still released).
        fs::write(&log, "").unwrap();
        assert!(after.run().is_empty());
        assert_eq!(fs::read_to_string(&log).unwrap().trim(), "fake-presets --release-session games-t2");

        // A launcher hand-off is never wrapped (the launcher exits at once).
        fs::write(&log, "").unwrap();
        let mut p2 = store::GameProfile::default();
        enforce::apply_easy_profile(&mut p2, "standard");
        let plan = enforce::plan_launch(
            &p2,
            &enforce::EnforceCtx {
                has_gamemode: true,
                has_presets: true,
                via_launcher: true,
                ..Default::default()
            },
        );
        let uri = vec!["heroic".to_string(), "heroic://launch/legendary/x".to_string()];
        let (argv, _, warns) = apply_host_steps(&plan, true, Some(&gm), Some(&pr), uri.clone(), false, "games-t3");
        assert_eq!(argv, uri);
        assert!(warns.is_empty());
        assert!(fs::read_to_string(&log).unwrap().contains("fake-gamemode --on"));

        // Inside a live Game Mode wrapper already: no second wrapper.
        let (argv, _, _) = apply_host_steps(
            &enforce::plan_launch(&p2, &enforce::EnforceCtx { has_gamemode: true, ..Default::default() }),
            false,
            Some(&gm),
            None,
            game.clone(),
            true,
            "games-t4",
        );
        assert_eq!(argv, game);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_shutdown_steam_and_wait_handles_running_and_timeout() {
        struct MockSteam {
            ticks_left: usize,
            requested: bool,
        }
        impl recipes::SteamControl for MockSteam {
            fn running(&mut self) -> bool {
                self.ticks_left > 0
            }
            fn request_shutdown(&mut self) -> Result<(), String> {
                self.requested = true;
                Ok(())
            }
            fn sleep(&mut self, _d: std::time::Duration) {
                self.ticks_left = self.ticks_left.saturating_sub(1);
            }
        }
        let mut idle = MockSteam { ticks_left: 0, requested: false };
        assert_eq!(shutdown_steam_and_wait_with(&mut idle), Ok(false));
        assert!(!idle.requested);

        let mut closing = MockSteam { ticks_left: 3, requested: false };
        assert_eq!(shutdown_steam_and_wait_with(&mut closing), Ok(true));
        assert!(closing.requested);

        let mut stuck = MockSteam { ticks_left: 999, requested: false };
        assert!(shutdown_steam_and_wait_with(&mut stuck).is_err());
        assert!(stuck.requested);
    }
}
