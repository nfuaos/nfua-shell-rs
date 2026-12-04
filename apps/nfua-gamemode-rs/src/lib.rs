//! `nfua-gamemode-rs`: 1:1 drop-in native Rust Game Mode controller & resident daemon.
//!
//! Full contract parity with Python `nfua-gamemode`:
//! - CLI: `--on`, `--off`, `--toggle`, `--status [--json]`, `--list`, `--list-games`,
//!   `--results`, `--launch-option`, `--run CMD...`, `--get KEY`, `--set KEY=VAL | KEY VAL`,
//!   `--keys [--json]`, `--quit`, `--daemon`, `--auto`, `--watch TOKEN`, `--watch-loop TOKEN`,
//!   `--off-token TOKEN`, `--dry-run`, `--help`, `--version`.
//! - Paths: `~/.config/nfua/gamemode/settings.json`, `$XDG_RUNTIME_DIR/nfua/gamemode/state.json`,
//!   `~/.local/state/nfua/gamemode/modes.log`, `~/.local/share/nfua/gamemode/logs/`.
//! - Safety: `CLAUDE*`/`ANTIGRAVITY_*`/`AGY_*` automation gate, `NFUA_GAMEMODE_TEST_ROOT`
//!   descendant fencing, AUD-84 crash-safe pre-freeze persistence, guaranteed rollback on
//!   `--off` / game exit / lock / sign-out / shutdown / crash / SIGTERM.

mod core;
mod dbus_mini;
mod feedback;
mod guard;
mod gui;
mod jobs;
mod mangolog;
mod sys;
mod tiers;
mod topo;
mod x11_probe;

use nfua_common_rs::ipc::{self, AskResult};
use serde_json::{json, Map, Value};
use std::env;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, ExitCode};
use std::time::Duration;

const HELP_TEXT: &str = "\
Game Mode + frame-time bench: frees the CPU for the game, and measures whether it helped.

    nfua-gamemode                 open the Game Mode desktop window
    nfua-gamemode --toggle        Game Mode on / off (the hotkey, Win+G)
    nfua-gamemode --on | --off
    nfua-gamemode --status [--json]  JSON: on, frozen apps, split, cpu_mode, settings, game running
    nfua-gamemode --collect       JSON: full status, plan, detected games, benchmarks & telemetry
    nfua-gamemode --list          JSON: the plan (apps that would be frozen, game pids, CPU halves)
    nfua-gamemode --list-games    JSON: detected running games and their process trees
    nfua-gamemode --results       JSON: the measured runs and the Game Mode / Normal comparison
    nfua-gamemode --run CMD...    run a game with Game Mode on (Steam: nfua-gamemode --run %command%)
    nfua-gamemode --daemon        ultra-lean resident IPC & auto-detect daemon
    nfua-gamemode --auto          (internal) turns Game Mode on by itself when a game starts
    nfua-gamemode --launch-option the Steam launch option (Game Mode + MangoHud recordings)
    nfua-gamemode --get KEY | --set KEY=VALUE | --set KEY VALUE | --keys [--json]
                                  settings for other programs (cpu_mode auto|manual|off)
    nfua-gamemode --quit          stop a running resident daemon / auto watcher
    nfua-gamemode --watch TOKEN   (internal) the watcher while Game Mode is on
    nfua-gamemode --dry-run       plan only without mutating system state
";

fn say(v: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(v).unwrap_or_else(|_| "{}".into())
    );
}

/// True when `--run` is invoked inside another live `--run` wrapper.
pub fn nested(game_env: Option<&str>, wrapper_env: Option<&str>) -> bool {
    if game_env != Some("1") {
        return false;
    }
    let Some(w) = wrapper_env.and_then(|s| s.parse::<u32>().ok()) else {
        return false;
    };
    w > 0 && w != std::process::id() && sys::alive(w)
}

fn run_game(argv: &[String]) -> i32 {
    if argv.is_empty() {
        eprintln!(
            "{}: --run needs the game's command (Steam: {} --run %command%)",
            core::APP,
            core::APP
        );
        return 2;
    }
    let g_env = env::var("NFUA_GAMEMODE_GAME").ok();
    let w_env = env::var("NFUA_GAMEMODE_WRAPPER").ok();
    if nested(g_env.as_deref(), w_env.as_deref()) {
        let err = sys::execvp_replace(argv);
        eprintln!("{}: cannot start {}: {err}", core::APP, argv[0]);
        return 127;
    }

    let me = std::process::id();
    if core::run_begin(me) {
        guard::start_watcher();
    }

    let mut child = match Command::new(&argv[0])
        .args(&argv[1..])
        .env("NFUA_GAMEMODE_GAME", "1")
        .env("NFUA_GAMEMODE_WRAPPER", me.to_string())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}: cannot start {}: {e}", core::APP, argv[0]);
            core::run_end(me);
            return 127;
        }
    };

    sys::set_forward_child_pid(child.id());
    sys::install_signal_handlers(&[sys::SIGTERM, sys::SIGINT, sys::SIGHUP, sys::SIGQUIT]);

    let status = loop {
        match child.wait() {
            Ok(s) => break s,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                sys::clear_forward_child_pid();
                core::run_end(me);
                return 1;
            }
        }
    };
    sys::clear_forward_child_pid();
    core::run_end(me);

    if let Some(code) = status.code() {
        code
    } else if let Some(sig) = status.signal() {
        128 + sig
    } else {
        1
    }
}

fn handle_quit() -> i32 {
    let sock = ipc::socket_path(core::APP, false);
    match ipc::ask(&sock, "QUIT", Duration::from_millis(800)) {
        AskResult::Reply(_) => {}
        AskResult::NoServer | AskResult::NoReply => {}
    }
    guard::auto_stop();
    0
}

fn main_inner(raw_args: &[String]) -> i32 {
    let mut force_dry = false;
    let mut args: Vec<String> = Vec::with_capacity(raw_args.len());
    let mut i = 0;
    while i < raw_args.len() {
        if raw_args[i] == "--run" {
            // Everything after --run belongs to the wrapped game verbatim
            args.extend_from_slice(&raw_args[i..]);
            break;
        }
        if raw_args[i] == "--dry-run" {
            force_dry = true;
            i += 1;
            continue;
        }
        args.push(raw_args[i].clone());
        i += 1;
    }

    if args.is_empty() {
        return gui::run_gui();
    }

    let a = args[0].as_str();
    match a {
        "--gui" => gui::run_gui(),
        "--collect" => {
            say(&gui::collect_snapshot());
            0
        }
        "-h" | "--help" => {
            print!("{HELP_TEXT}");
            0
        }
        "-V" | "--version" => {
            println!("nfua-gamemode-rs 0.1.0");
            0
        }
        "--toggle" => {
            let r = core::toggle(force_dry);
            if r.get("on").and_then(Value::as_bool).unwrap_or(false) {
                guard::start_watcher();
            }
            feedback::show(&r, None);
            say(&r);
            if r.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                0
            } else {
                1
            }
        }
        "--on" => {
            let r = core::on(None, None, force_dry);
            if r.get("on").and_then(Value::as_bool).unwrap_or(false) {
                guard::start_watcher();
            }
            feedback::show(&r, None);
            say(&r);
            if r.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                0
            } else {
                1
            }
        }
        "--off" => {
            let r = core::off("user", force_dry);
            feedback::show(&r, None);
            say(&r);
            if r.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                0
            } else {
                1
            }
        }
        "--status" => {
            say(&core::status());
            0
        }
        "--list" => {
            say(&core::plan(None));
            0
        }
        "--list-games" => {
            say(&core::list_games());
            0
        }
        "--results" => {
            say(&core::results());
            0
        }
        "--keys" => {
            if args.len() == 2 && args[1] == "--json" {
                let d = json!({
                    "cpu_mode": {
                        "kind": "word",
                        "default": "auto",
                        "help": core::CPU_MODE_HELP,
                        "takes": topo::MODES.join(", "),
                        "choices": topo::MODES,
                    }
                });
                say(&d);
                return 0;
            }
            if args.len() == 1 {
                println!(
                    "cpu_mode  ({})  {}",
                    topo::MODES.join(" | "),
                    core::CPU_MODE_HELP
                );
                return 0;
            }
            eprintln!("{}: usage: {} --keys [--json]", core::APP, core::APP);
            2
        }
        "--get" if args.len() == 2 => match core::get_setting(&args[1]) {
            Ok(v) => {
                say(&v);
                0
            }
            Err(_) => {
                eprintln!("{}: unknown setting {} (see --keys)", core::APP, args[1]);
                1
            }
        },
        "--get" => {
            eprintln!("{}: usage: {} --get KEY", core::APP, core::APP);
            2
        }
        "--set" if args.len() >= 2 => {
            let items: Vec<String> =
                if args.len() == 3 && !args[1].contains('=') && !args[2].contains('=') {
                    vec![format!("{}={}", args[1], args[2])]
                } else {
                    args[1..].to_vec()
                };
            let mut pairs: Vec<(String, String)> = Vec::new();
            for item in &items {
                let Some((k, v)) = item.split_once('=') else {
                    eprintln!("{}: --set KEY=VALUE", core::APP);
                    return 2;
                };
                if k != "cpu_mode" || !topo::MODES.contains(&v) {
                    eprintln!("{}: {k}={v} not allowed (see --keys)", core::APP);
                    return 1;
                }
                pairs.push((k.to_string(), v.to_string()));
            }
            let mut out = Map::new();
            out.insert("ok".into(), json!(true));
            for (k, v) in pairs {
                match core::set_setting(&k, &v) {
                    Ok(note) => {
                        out.insert("note".into(), json!(note));
                        out.insert(k, json!(v));
                    }
                    Err(e) => {
                        eprintln!("{}: {e}", core::APP);
                        return 1;
                    }
                }
            }
            say(&Value::Object(out));
            0
        }
        "--set" => {
            eprintln!("{}: --set KEY=VALUE", core::APP);
            2
        }
        "--launch-option" => {
            let folder = core::logs_dir().to_string_lossy().to_string();
            let wrapper = format!("{} --run", core::launcher_path());
            println!("{}", mangolog::launch_option(&folder, 60, &wrapper));
            0
        }
        "--run" => run_game(&args[1..]),
        "--daemon" => guard::daemon_main(),
        "--auto" => guard::auto_main(),
        "--quit" => handle_quit(),
        "--watch" if args.len() > 1 => guard::supervise(&args[1]),
        "--watch-loop" if args.len() > 1 => guard::watch_loop(&args[1]),
        "--off-token" if args.len() > 1 => {
            let _ = core::off_if_token(&args[1], "the watcher stopped");
            0
        }
        _ => {
            eprintln!("{}: unknown option {a} (see --help)", core::APP);
            2
        }
    }
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

fn __nfua_orig_main() -> ExitCode  {
    let args: Vec<String> = env::args().skip(1).collect();
    let code = main_inner(&args);
    ExitCode::from((code & 0xff) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::os::unix::net::UnixListener;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());
    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct Sandbox {
        dir: PathBuf,
        saved_env: Vec<(String, Option<String>)>,
    }

    impl Sandbox {
        fn new(name: &str) -> Self {
            let dir = env::temp_dir().join(format!(
                "nfua-rust-lab-gm-{}-{}-{}",
                name,
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            let home = dir.join("home");
            let rt = dir.join("rt");
            let logs = dir.join("logs");
            fs::create_dir_all(&home).unwrap();
            fs::create_dir_all(&rt).unwrap();
            fs::create_dir_all(&logs).unwrap();

            let keys = [
                "HOME",
                "XDG_CONFIG_HOME",
                "XDG_DATA_HOME",
                "XDG_STATE_HOME",
                "XDG_CACHE_HOME",
                "XDG_RUNTIME_DIR",
                "W",
                "NFUA_GAMEMODE_LOGS",
                "NFUA_GAMEMODE_TEST_ROOT",
                "NFUA_GAMEMODE_NO_SYSTEMD",
                "NFUA_GAMEMODE_SYS",
                "NFUA_GAMEMODE_FAKE_CGROUPS",
                "NFUA_GAMEMODE_SERVER",
                "NFUA_GAMEMODE_TIMERS_OK",
                "NFUA_GAMEMODE_SEARCH_SOCKET",
                "NFUA_GAMEMODE_QBT_URL",
                "NFUA_GAMEMODE_SYSCHECK",
                "NFUA_AUTOMATION",
                "CLAUDECODE",
                "ANTIGRAVITY_AGENT",
                "AGY_ACCOUNT",
                "NFUA_HARNESS",
                "NFUA_TEST_NO_ROOT",
            ];
            let saved_env = keys
                .iter()
                .map(|k| (k.to_string(), env::var(k).ok()))
                .collect();

            for k in &keys {
                env::remove_var(k);
            }
            env::set_var("HOME", &home);
            env::set_var("XDG_CONFIG_HOME", home.join(".config"));
            env::set_var("XDG_DATA_HOME", home.join(".local/share"));
            env::set_var("XDG_STATE_HOME", home.join(".local/state"));
            env::set_var("XDG_CACHE_HOME", home.join(".cache"));
            env::set_var("XDG_RUNTIME_DIR", &rt);
            env::set_var("W", &dir);
            env::set_var("NFUA_GAMEMODE_LOGS", &logs);
            env::set_var("NFUA_GAMEMODE_NO_SYSTEMD", "1");
            env::set_var("NFUA_GAMEMODE_TEST_ROOT", std::process::id().to_string());
            Self { dir, saved_env }
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            for (k, v) in &self.saved_env {
                match v {
                    Some(val) => env::set_var(k, val),
                    None => env::remove_var(k),
                }
            }
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn make_fake_sys(
        root: &Path,
        name: &str,
        n: usize,
        l3_groups: &[BTreeSet<usize>],
        siblings: Option<&[BTreeSet<usize>]>,
        sizes: Option<&BTreeMap<usize, &str>>,
        hybrid: Option<(&BTreeSet<usize>, &BTreeSet<usize>)>,
        online: Option<&str>,
        capacity: Option<&dyn Fn(usize) -> u64>,
        freq: Option<&dyn Fn(usize) -> u64>,
        x3d: Option<&str>,
    ) -> PathBuf {
        let base = root.join(name);
        let cpu = base.join("devices/system/cpu");
        fs::create_dir_all(&cpu).unwrap();
        let on_txt = online
            .map(String::from)
            .unwrap_or_else(|| format!("0-{}\n", n - 1));
        fs::write(cpu.join("online"), on_txt).unwrap();
        let rng = |s: &BTreeSet<usize>| topo::span(s).replace('–', "-").replace(' ', "");
        for c in 0..n {
            let top = cpu.join(format!("cpu{c}/topology"));
            fs::create_dir_all(&top).unwrap();
            let sib = siblings
                .and_then(|list| list.iter().find(|x| x.contains(&c)).cloned())
                .unwrap_or_else(|| BTreeSet::from([c]));
            fs::write(top.join("core_cpus_list"), format!("{}\n", rng(&sib))).unwrap();
            for (gi, g) in l3_groups.iter().enumerate() {
                if g.contains(&c) {
                    let d = cpu.join(format!("cpu{c}/cache/index3"));
                    fs::create_dir_all(&d).unwrap();
                    let sz = sizes.and_then(|m| m.get(&gi).copied()).unwrap_or("32768K");
                    fs::write(d.join("level"), "3\n").unwrap();
                    fs::write(d.join("shared_cpu_list"), format!("{}\n", rng(g))).unwrap();
                    fs::write(d.join("size"), format!("{sz}\n")).unwrap();
                }
            }
            if let Some(cap) = capacity {
                fs::write(cpu.join(format!("cpu{c}/cpu_capacity")), format!("{}\n", cap(c)))
                    .unwrap();
            }
            if let Some(fr) = freq {
                let d = cpu.join(format!("cpu{c}/cpufreq"));
                fs::create_dir_all(&d).unwrap();
                fs::write(d.join("cpuinfo_max_freq"), format!("{}\n", fr(c))).unwrap();
            }
        }
        if let Some((p, e)) = hybrid {
            let pc = base.join("devices/cpu_core");
            let ec = base.join("devices/cpu_atom");
            fs::create_dir_all(&pc).unwrap();
            fs::create_dir_all(&ec).unwrap();
            if !p.is_empty() {
                fs::write(pc.join("cpus"), format!("{}\n", rng(p))).unwrap();
            }
            if !e.is_empty() {
                fs::write(ec.join("cpus"), format!("{}\n", rng(e))).unwrap();
            }
        }
        if let Some(mode) = x3d {
            let d = base.join("bus/platform/drivers/amd_x3d_vcache/AMDI0101:00");
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("amd_x3d_mode"), format!("{mode}\n")).unwrap();
        }
        base
    }

    fn pairs(ncores: usize, off: usize) -> Vec<BTreeSet<usize>> {
        (0..ncores).map(|i| BTreeSet::from([i, i + off])).collect()
    }

    #[test]
    fn test_topo_all_cpu_architectures_and_manual_off() {
        let _g = ENV_LOCK.lock().unwrap();
        let sb = Sandbox::new("topo");

        assert_eq!(
            topo::parse_list("0-3,8,10-11"),
            BTreeSet::from([0, 1, 2, 3, 8, 10, 11])
        );
        assert_eq!(topo::span(&BTreeSet::from([0, 1, 2, 3, 8])), "0–3, 8");
        assert_eq!(topo::span(&BTreeSet::new()), "–");

        // 5950X SMT off (2x8 CCDs)
        let p5950 = make_fake_sys(
            &sb.dir,
            "5950x",
            16,
            &[(0..8).collect(), (8..16).collect()],
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        env::set_var("NFUA_GAMEMODE_SYS", &p5950);
        let r = topo::choose(&json!({}), None, None);
        assert_eq!(r.kind, "ccds");
        assert!(r.split);
        assert_eq!(r.game, (0..8).collect());
        assert_eq!(r.rest, (8..16).collect());
        assert_eq!(r.low, BTreeSet::from([14, 15]));

        // 7950X3D SMT on
        let g0: BTreeSet<usize> = (0..8).chain(16..24).collect();
        let g1: BTreeSet<usize> = (8..16).chain(24..32).collect();
        let sz = BTreeMap::from([(0usize, "98304K"), (1usize, "32768K")]);
        let p7950 = make_fake_sys(
            &sb.dir,
            "7950x3d",
            32,
            &[g0.clone(), g1],
            Some(&pairs(16, 16)),
            Some(&sz),
            None,
            None,
            None,
            None,
            Some("frequency"),
        );
        env::set_var("NFUA_GAMEMODE_SYS", &p7950);
        let r = topo::choose(&json!({}), None, None);
        assert_eq!(r.kind, "x3d");
        assert_eq!(r.game, g0);
        assert!(r.reason.contains("96 MB") && r.reason.contains("frequency"));

        // Ryzen 5 3600 (2x3 CCX -> falls through to single: 4 game, 2 bg)
        let r3600 = make_fake_sys(
            &sb.dir,
            "r5-3600",
            12,
            &[
                (0..3).chain(6..9).collect(),
                (3..6).chain(9..12).collect(),
            ],
            Some(&pairs(6, 6)),
            Some(&BTreeMap::from([(0, "16384K"), (1, "16384K")])),
            None,
            None,
            None,
            None,
            None,
        );
        env::set_var("NFUA_GAMEMODE_SYS", &r3600);
        let r = topo::choose(&json!({}), None, None);
        assert_eq!(r.kind, "single");
        assert_eq!(r.rest, BTreeSet::from([4, 5, 10, 11]));

        // Intel 8P(HT)+16E hybrid
        let psib: Vec<BTreeSet<usize>> = (0..8).map(|i| BTreeSet::from([2 * i, 2 * i + 1])).collect();
        let pset: BTreeSet<usize> = (0..16).collect();
        let eset: BTreeSet<usize> = (16..32).collect();
        let pintel = make_fake_sys(
            &sb.dir,
            "intel-8p16e",
            32,
            &[(0..32).collect()],
            Some(&psib),
            None,
            Some((&pset, &eset)),
            None,
            None,
            None,
            None,
        );
        env::set_var("NFUA_GAMEMODE_SYS", &pintel);
        let r = topo::choose(&json!({}), None, None);
        assert_eq!(r.kind, "hybrid");
        assert_eq!(r.game, pset);
        assert_eq!(r.rest, eset);
        assert_eq!(r.low, BTreeSet::from([30, 31]));

        // 4C/8T small -> no split in auto
        let p4c = make_fake_sys(
            &sb.dir,
            "4c8t",
            8,
            &[(0..8).collect()],
            Some(&pairs(4, 4)),
            None,
            None,
            None,
            None,
            None,
            None,
        );
        env::set_var("NFUA_GAMEMODE_SYS", &p4c);
        let r = topo::choose(&json!({}), None, None);
        assert_eq!(r.kind, "small");
        assert!(!r.split);

        // Manual widening to whole cores + all-ticked warning + off mode
        let lay = topo::Layout::read(None);
        let mk = lay.machine_key();
        let m = topo::choose(
            &json!({"cpu_mode": "manual", "manual_game": { &mk: [0, 1] }}),
            None,
            Some(lay.clone()),
        );
        assert_eq!(m.kind, "manual");
        assert!(m.split);
        assert_eq!(m.game, BTreeSet::from([0, 1, 4, 5]));
        let all_t = topo::choose(
            &json!({"cpu_mode": "manual", "manual_game": { &mk: [0, 1, 2, 3, 4, 5, 6, 7] }}),
            None,
            Some(lay.clone()),
        );
        assert!(!all_t.split);
        assert!(all_t.reason.contains("every core is ticked"));
        let off = topo::choose(&json!({"cpu_mode": "off"}), None, Some(lay));
        assert!(!off.split);
        assert_eq!(off.kind, "off");
    }

    #[test]
    fn test_automation_gate_and_corrupt_config_tolerance() {
        let _g = ENV_LOCK.lock().unwrap();
        let sb = Sandbox::new("gate");

        // Remove test_root -> automation markers MUST block action (dry_run)
        env::remove_var("NFUA_GAMEMODE_TEST_ROOT");
        for marker in ["CLAUDECODE", "ANTIGRAVITY_AGENT", "AGY_ACCOUNT"] {
            env::set_var(marker, "1");
            assert!(!core::may_act(), "{marker} must block may_act()");
            let r = core::on(None, None, false);
            assert_eq!(r["dry_run"], true);
            assert_eq!(r["ok"], false);
            assert!(r["plan"].is_object());
            env::remove_var(marker);
        }

        // Harness without test root also blocks
        env::set_var("NFUA_HARNESS", "1");
        assert!(!core::may_act());
        env::remove_var("NFUA_HARNESS");

        // Restore test root for settings tests
        env::set_var("NFUA_GAMEMODE_TEST_ROOT", std::process::id().to_string());
        assert!(core::may_act());

        // Corrupt settings.json falls back cleanly to DEFAULTS
        fs::write(core::settings_path(), "{corrupt json").unwrap();
        let s = core::read_settings();
        assert_eq!(s["cpu_mode"], "auto");
        assert_eq!(s["osd"], true);
        assert_eq!(s["focus_assist"], true);

        // Legacy {"split": false, "ticked": ["foo"], "unticked": ["bar"]} migrates cleanly
        fs::write(
            core::settings_path(),
            r#"{"split": false, "ticked": ["foo"], "unticked": ["bar"]}"#,
        )
        .unwrap();
        let leg = core::read_settings();
        assert_eq!(leg["cpu_mode"], "off");
        assert_eq!(leg["tiers"]["foo"], "freeze");
        assert_eq!(leg["tiers"]["bar"], "leave");

        // --set / --get / --status contract parity
        assert_eq!(
            core::set_setting("cpu_mode", "manual").unwrap(),
            "applies when Game Mode turns on"
        );
        assert_eq!(core::get_setting("cpu_mode").unwrap(), json!("manual"));
        let st = core::status();
        assert_eq!(st["cpu_mode"], "manual");
        assert_eq!(st["settings"]["cpu_mode"], "manual");
        assert_eq!(st["split"], false);
        assert!(core::set_setting("split", "false").is_err());
        assert!(core::set_setting("cpu_mode", "invalid").is_err());
        let _ = sb;
    }

    #[test]
    fn test_game_detection_helpers_and_lingering_expiry() {
        let _g = ENV_LOCK.lock().unwrap();
        let _sb = Sandbox::new("detect");

        assert!(core::is_game_env(b"FOO=1\0SteamGameId=730\0BAR=2"));
        assert!(!core::is_game_env(b"SteamGameId=0\0"));
        assert!(core::is_game_env(b"WINEPREFIX=/home/user/.wine\0"));
        assert!(core::is_game_env(b"NFUA_GAMEMODE_GAME=1\0"));
        assert!(core::is_game_env(b"HEROIC_APP_NAME=Cyberpunk\0"));
        assert!(core::is_game_env(b"LUTRIS_GAME_UUID=abc-123\0"));
        assert!(core::is_game_env(b"UMU_ID=umu-1234\0"));

        assert!(core::is_game_helper("wineserver", &[]));
        assert!(core::is_game_helper("crashpad_handle", &[])); // 15-byte truncation
        assert!(core::is_game_helper(
            "wine64",
            &[r"C:\sys\services.exe".into()]
        ));
        assert!(!core::is_game_helper("cs2", &["cs2".into()]));

        // Orphaned wineserver alone does not keep game_pids non-empty
        let mut procs = BTreeMap::new();
        procs.insert(
            9001,
            core::Proc {
                pid: 9001,
                ppid: 1,
                comm: "wineserver".into(),
                argv: vec!["wineserver".into()],
                exe: "/usr/bin/wineserver".into(),
                state: 'S',
                game: true,
                jiffies: 10,
                start_ticks: "100".into(),
            },
        );
        assert!(core::game_pids(Some(&procs)).is_empty());

        // Real game with open window -> stays active while window open -> expires after IDLE_AFTER_WINDOW_S
        core::clear_game_watch();
        let launcher = core::Proc {
            pid: 9901,
            ppid: 1,
            comm: "Launcher.exe".into(),
            argv: vec!["Launcher.exe".into()],
            exe: String::new(),
            state: 'S',
            game: true,
            jiffies: 100,
            start_ticks: "55".into(),
        };
        let pmap = BTreeMap::from([(9901, launcher.clone())]);
        let wmap = BTreeMap::from([(9901, vec![("Launcher".into(), "Game".into())])]);
        let empty_w = BTreeMap::new();
        let (act1, has_w1, _) = core::active_game_pids(&pmap, Some(&wmap), 1000.0);
        assert!(act1.contains(&9901) && has_w1);
        let (act_idle, has_w_idle, _) = core::active_game_pids(&pmap, Some(&wmap), 1020.0);
        assert!(act_idle.contains(&9901) && has_w_idle);
        let (act_grace, _, _) = core::active_game_pids(&pmap, Some(&empty_w), 1025.0);
        assert!(act_grace.contains(&9901));
        let (act_exp, has_w_exp, _) =
            core::active_game_pids(&pmap, Some(&empty_w), 1020.0 + core::IDLE_AFTER_WINDOW_S + 1.0);
        assert!(act_exp.is_empty() && !has_w_exp);

        // Windowless tree expires at NO_WINDOW_GRACE_S even if CPU busy
        core::clear_game_watch();
        let p2 = core::Proc {
            pid: 9902,
            ppid: 1,
            comm: "EADesktop.exe".into(),
            argv: vec!["EADesktop.exe".into()],
            exe: String::new(),
            state: 'S',
            game: true,
            jiffies: 100,
            start_ticks: "66".into(),
        };
        let _ = core::active_game_pids(&BTreeMap::from([(9902, p2.clone())]), Some(&empty_w), 2000.0);
        let mut p2b = p2;
        p2b.jiffies = 6100;
        let (act3, _, _) = core::active_game_pids(
            &BTreeMap::from([(9902, p2b)]),
            Some(&empty_w),
            2000.0 + core::NO_WINDOW_GRACE_S + 1.0,
        );
        assert!(act3.is_empty());
        core::clear_game_watch();
    }

    #[test]
    fn test_toggle_on_off_and_rollback_on_sandbox_child() {
        let _g = ENV_LOCK.lock().unwrap();
        let _sb = Sandbox::new("rollback");

        // Spawn a harmless stand-in child under our own PID (NFUA_GAMEMODE_TEST_ROOT)
        let mut child = Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("spawn sleep");
        let cpid = child.id();
        let before_mask = sys::get_affinity(cpid).unwrap();

        // Turn Game Mode on -> splits sandbox child onto rest_cpus (if host has split)
        let r_on = core::on(None, None, false);
        assert_eq!(r_on["ok"], true);
        assert_eq!(r_on["on"], true);
        let st_on = core::read_state();
        assert_eq!(st_on["on"], true);

        // Simulate freezing child via freeze() and verify SIGSTOP -> T state -> thaw() restores it
        let mut st_f = core::read_state();
        assert_eq!(core::freeze(&[cpid], &mut st_f), 1);
        core::write_state(&st_f);
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(core::proc_state_and_start(cpid).0, Some('T'));

        // Corrupt state.json + turn off via core::off -> child mask restored & state off
        let r_off = core::off("user", false);
        assert_eq!(r_off["ok"], true);
        assert_eq!(r_off["on"], false);
        std::thread::sleep(Duration::from_millis(80));
        assert_ne!(core::proc_state_and_start(cpid).0, Some('T'));
        assert_eq!(sys::get_affinity(cpid).unwrap(), before_mask);
        assert_eq!(core::read_state()["on"], false);

        // Recycled-PID guard: wrong recorded start_ticks must NOT SIGCONT
        sys::send_signal(cpid, sys::SIGSTOP).unwrap();
        std::thread::sleep(Duration::from_millis(80));
        let mut bad = json!({"frozen": [cpid], "frozen_times": { cpid.to_string(): "999999999" }});
        assert_eq!(core::thaw(&mut bad), 0);
        assert_eq!(core::proc_state_and_start(cpid).0, Some('T'));
        sys::send_signal(cpid, sys::SIGCONT).unwrap();

        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn test_mangolog_welch_holm_and_guided() {
        let _g = ENV_LOCK.lock().unwrap();
        let sb = Sandbox::new("mangolog");
        let d = sb.dir.join("m");
        fs::create_dir_all(&d).unwrap();

        let write_csv = |name: &str, frames: &[f64]| {
            let mut body = String::from(
                "os,cpu,gpu,ram,kernel,driver,cpuscheduler\nLinux,CPU,GPU,64GB,7.0,595,\n\
                 fps,frametime,cpu_load,gpu_load,cpu_temp,gpu_temp,elapsed\n",
            );
            let mut e = 0u64;
            for &ft in frames {
                e += (ft * 1e6) as u64;
                body.push_str(&format!("{:.1},{:.4},10,90,50,60,{e}\n", 1000.0 / ft, ft));
            }
            fs::write(d.join(name), body).unwrap();
        };

        let mut normal = vec![4.0; 990];
        normal.extend(vec![20.0; 10]);
        let mut game = vec![3.8; 998];
        game.extend(vec![20.0; 2]);
        write_csv("cs2_2026-11-17_20-00-00.csv", &normal);
        write_csv("cs2_2026-11-17_21-00-00.csv", &game);
        fs::write(d.join("cs2_2026-11-17_21-00-00_summary.csv"), "junk\n").unwrap();

        let st = mangolog::stats(&mangolog::read_frames(&d.join("cs2_2026-11-17_20-00-00.csv")))
            .unwrap();
        assert_eq!(st["frames"], 1000);
        assert_eq!(st["low1_fps"], 50.0);
        assert_eq!(st["stutters"], 10);
        assert_eq!(st["worst_ms"], 20.0);
        assert!(mangolog::stats(&[4.0; 5]).is_none());

        // Student's t critical values
        assert!((mangolog::t_crit(0.05, 1.0) - 12.7062).abs() < 0.002);
        assert!((mangolog::t_crit(0.05, 4.0) - 2.7764).abs() < 0.002);
        assert!((mangolog::t_crit(0.05, 8.0) - 2.3060).abs() < 0.002);

        let mk = |g: &str, m: &str, v: f64| {
            json!({"game": g, "mode": m, "avg_fps": v, "low1_fps": null, "low01_fps": null,
                   "worst_ms": null, "stutters": null, "t": 20.0, "source": "log"})
        };
        let rs: Vec<Value> = [300.0, 302.0, 298.0, 301.0, 299.0]
            .into_iter()
            .map(|v| mk("a", "normal", v))
            .chain(
                [320.0, 318.0, 322.0, 321.0, 319.0]
                    .into_iter()
                    .map(|v| mk("a", "game", v)),
            )
            .collect();
        let cmp = mangolog::compare(&rs, Some("a"), "normal", "game");
        assert_eq!(cmp["verdict"]["avg_fps"], "better");
        assert_eq!(cmp["verdict"]["low1_fps"], "more runs");

        // Guided alternation
        let mut done = Vec::new();
        let mut seq = Vec::new();
        for _ in 0..7 {
            let nm = mangolog::next_mode(&done, "a", 3, 10.0);
            seq.push(nm);
            if let Some(m) = nm {
                done.push(mk("a", m, 300.0));
            }
        }
        assert_eq!(
            seq,
            vec![
                Some("normal"),
                Some("game"),
                Some("normal"),
                Some("game"),
                Some("normal"),
                Some("game"),
                None
            ]
        );
    }

    #[test]
    fn test_jobs_search_socket_and_qbt_mock() {
        let _g = ENV_LOCK.lock().unwrap();
        let sb = Sandbox::new("jobs");

        // Without env overrides, test_env() fences all background jobs
        assert!(jobs::list_timers().is_empty());
        assert!(jobs::qbt_url(&json!({"jobs": {"qbt_url": "http://127.0.0.1:8080"}})).is_empty());

        // Mock Search socket
        let sock_path = sb.dir.join("search.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let s_thread = std::thread::spawn(move || {
            for _ in 0..3 {
                if let Ok((mut c, _)) = listener.accept() {
                    let mut br = BufReader::new(c.try_clone().unwrap());
                    let mut line = String::new();
                    if br.read_line(&mut line).unwrap_or(0) > 0 {
                        let req: Value = serde_json::from_str(&line).unwrap_or(json!({}));
                        let resp = if req["op"] == "status" {
                            json!({"ok": true, "indexer": {"manual_pause": false}})
                        } else {
                            json!({"ok": true, "sent": true})
                        };
                        let _ = writeln!(c, "{resp}");
                    }
                }
            }
        });
        env::set_var("NFUA_GAMEMODE_SEARCH_SOCKET", &sock_path);
        assert!(jobs::pause_search());
        jobs::resume_search();
        let _ = s_thread.join();

        // Mock qBittorrent localhost HTTP server
        let http = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = http.local_addr().unwrap().port();
        let q_thread = std::thread::spawn(move || {
            for _ in 0..3 {
                if let Ok((mut s, _)) = http.accept() {
                    let mut buf = [0u8; 2048];
                    let n = s.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.starts_with("GET /api/v2/torrents/info") {
                        let body = r#"[{"hash":"aaa"},{"hash":"bbb"}]"#;
                        let _ = write!(
                            s,
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                    } else {
                        let _ = write!(
                            s,
                            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                    }
                }
            }
        });
        env::set_var("NFUA_GAMEMODE_QBT_URL", format!("http://127.0.0.1:{port}"));
        let stopped = jobs::pause_qbt(&json!({}));
        assert_eq!(stopped, vec!["aaa", "bbb"]);
        jobs::resume_qbt(&json!({}), &stopped);
        let _ = q_thread.join();
    }

    #[test]
    fn test_daemon_ipc_ping_status_set_get_toggle_quit() {
        let _g = ENV_LOCK.lock().unwrap();
        let sb = Sandbox::new("ipc");
        let sock = sb.dir.join("gm.sock");
        env::set_var("NFUA_GAMEMODE_SERVER", &sock);

        // Run daemon_main directly in a thread using our isolated NFUA_GAMEMODE_SERVER socket
        let sock_c = sock.clone();
        let handle = std::thread::spawn(guard::daemon_main);

        // Wait for socket to appear
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !sock_c.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }

        assert_eq!(
            ipc::ask(&sock_c, "PING", Duration::from_secs(2)),
            AskResult::Reply("PONG".into())
        );

        let AskResult::Reply(st_raw) = ipc::ask(&sock_c, "STATUS", Duration::from_secs(2)) else {
            panic!("expected STATUS reply");
        };
        let st_v: Value = serde_json::from_str(&st_raw).unwrap();
        assert_eq!(st_v["running"], true);
        assert_eq!(st_v["cpu_mode"], "auto");

        let AskResult::Reply(set_r) =
            ipc::ask(&sock_c, "SET cpu_mode \"manual\"", Duration::from_secs(2))
        else {
            panic!("expected SET reply");
        };
        assert_eq!(set_r, "OK \"manual\"");

        let AskResult::Reply(get_r) = ipc::ask(&sock_c, "GET cpu_mode", Duration::from_secs(2))
        else {
            panic!("expected GET reply");
        };
        assert_eq!(get_r, "OK \"manual\"");

        let AskResult::Reply(on_r) = ipc::ask(&sock_c, "ON", Duration::from_secs(2)) else {
            panic!("expected ON reply");
        };
        let on_v: Value = serde_json::from_str(&on_r).unwrap();
        assert_eq!(on_v["ok"], true);
        assert_eq!(on_v["on"], true);

        let AskResult::Reply(quit_r) = ipc::ask(&sock_c, "QUIT", Duration::from_secs(2)) else {
            panic!("expected QUIT reply");
        };
        assert_eq!(quit_r, "OK");

        let rc = handle.join().unwrap();
        assert_eq!(rc, 0);
        // Daemon shutdown MUST have rolled back Game Mode cleanly!
        assert_eq!(core::read_state()["on"], false);
    }

    #[test]
    fn test_tiers_desktop_and_units() {
        let _g = ENV_LOCK.lock().unwrap();
        let sb = Sandbox::new("tiers");
        let apps_dir = sb.dir.join("home/.local/share/applications");
        fs::create_dir_all(&apps_dir).unwrap();
        fs::write(
            apps_dir.join("test-music.desktop"),
            "[Desktop Entry]\nType=Application\nName=Music Player\nIcon=music-icon\n\
             Exec=musicapp\nStartupWMClass=musicapp\nCategories=AudioVideo;Audio;Player;\n",
        )
        .unwrap();
        let idx = tiers::DesktopIndex::build();
        assert_eq!(
            tiers::default_tier_with(&idx, &["musicapp".into()]),
            tiers::LEAVE
        );
        assert_eq!(idx.category(&["musicapp".into()]), "sound / music");
        assert_eq!(
            tiers::default_tier_with(&idx, &["discord".into()]),
            tiers::LEAVE
        );
        assert_eq!(
            tiers::default_tier_with(&idx, &["obs".into()]),
            tiers::LEAVE
        );
        assert_eq!(
            tiers::default_tier_with(&idx, &["plainapp".into()]),
            tiers::LOWER
        );
        assert_eq!(
            core::flatpak_id("app-flatpak-com.obsproject.Studio-2231.scope"),
            "com.obsproject.Studio"
        );

        // Fake cgroup map isolation
        let cg = sb.dir.join("cgroups.json");
        let u = format!(
            "/user.slice/user-{0}.slice/user@{0}.service/app.slice/",
            sys::real_uid()
        );
        fs::write(
            &cg,
            json!({
                "101": format!("{u}app-alone-11.scope"),
                "102": format!("{u}app-shared-12.scope"),
                "103": format!("{u}app-shared-12.scope"),
            })
            .to_string(),
        )
        .unwrap();
        env::set_var("NFUA_GAMEMODE_FAKE_CGROUPS", &cg);
        assert_eq!(
            tiers::own_unit(&BTreeSet::from([101]), &[102, 103]),
            "app-alone-11.scope"
        );
        assert_eq!(tiers::own_unit(&BTreeSet::from([102]), &[101, 103]), "");
    }

    #[test]
    fn test_journal_mode_at_and_mid_run_mixed_rejection() {
        let _g = ENV_LOCK.lock().unwrap();
        let _sb = Sandbox::new("journal");
        fs::write(
            core::modes_path(),
            "100.000 on {}\n200.000 off {}\n300.000 on {}\n",
        )
        .unwrap();
        assert_eq!(core::mode_at(50.0), "normal");
        assert_eq!(core::mode_at(150.0), "game");
        assert_eq!(core::mode_at(250.0), "normal");
        assert_eq!(core::mode_at(350.0), "game");
        assert_eq!(core::mode_between(110.0, 190.0), "game");
        assert_eq!(core::mode_between(210.0, 290.0), "normal");
        assert_eq!(core::mode_between(150.0, 250.0), "mixed");
    }

    #[test]
    fn test_allowlist_and_blocklist_game_detection() {
        let _g = ENV_LOCK.lock().unwrap();
        let _sb = Sandbox::new("lists");
        core::write_settings(&json!({
            "game_allowlist": ["sleep"],
            "game_blocklist": ["blocked_proc"],
        }));
        let mut child = Command::new("sleep").arg("60").spawn().unwrap();
        let cpid = child.id();
        let procs = core::processes(false);
        assert!(
            procs.get(&cpid).map(|p| p.game).unwrap_or(false),
            "allowlisted process must be detected as a game"
        );
        assert!(core::game_pids(Some(&procs)).contains(&cpid));

        // Now blocklist sleep even if it carries SteamGameId
        let mut child2 = Command::new("sleep")
            .arg("60")
            .env("SteamGameId", "730")
            .spawn()
            .unwrap();
        let cpid2 = child2.id();
        core::write_settings(&json!({
            "game_allowlist": [],
            "game_blocklist": ["sleep"],
        }));
        let procs2 = core::processes(false);
        assert!(
            !procs2.get(&cpid2).map(|p| p.game).unwrap_or(true),
            "blocklisted process must NOT be detected as a game"
        );

        let _ = child.kill();
        let _ = child.wait();
        let _ = child2.kill();
        let _ = child2.wait();
    }

    fn write_bench_csv(dir: &Path, name: &str, frametime: f64) {
        let mut body = String::from("os,cpu,gpu\nLinux,CPU,GPU\nfps,frametime,cpu_load\n");
        for i in 0..200 {
            let ft = frametime + (i % 7) as f64 * 0.1;
            body.push_str(&format!("{:.1},{ft:.3},40\n", 1000.0 / ft));
        }
        fs::write(dir.join(name), body).unwrap();
    }

    #[test]
    fn test_gui_benchmarks_page_lists_runs_and_keeps_selection() {
        let _g = ENV_LOCK.lock().unwrap();
        let sb = Sandbox::new("gui-bench");
        let logs = sb.dir.join("logs");
        write_bench_csv(&logs, "cs2_2026-12-01_20-10-00.csv", 7.0);
        write_bench_csv(&logs, "cs2_2026-12-02_20-10-00.csv", 6.0);
        fs::write(
            logs.join("labels.json"),
            r#"{"cs2_2026-12-01_20-10-00.csv":"normal","cs2_2026-12-02_20-10-00.csv":"game"}"#,
        )
        .unwrap();

        let mut st = gui::GuiState::load();
        // Regression: rows were read from a "file" key that runs() never sets, so the
        // page always said "no recordings" while --results listed them.
        assert_eq!(st.bench_runs.len(), 2, "both recordings must be listed");
        assert!(st.bench_runs.iter().all(|r| r.frames.len() == 200));
        assert!(st.bench_runs.iter().all(|r| r.avg_fps > 100.0));
        assert_eq!(st.bench_runs[0].id, "cs2_2026-12-02_20-10-00.csv");

        // Select the older run, then a newer recording lands at the top of the list.
        st.handle_action(gui::HitAction::SelectRun(1));
        assert_eq!(st.bench_runs[st.selected_run].id, "cs2_2026-12-01_20-10-00.csv");
        write_bench_csv(&logs, "cs2_2026-12-03_20-10-00.csv", 6.5);
        st.refresh();
        assert_eq!(st.bench_runs.len(), 3);
        assert_eq!(
            st.bench_runs[st.selected_run].id,
            "cs2_2026-12-01_20-10-00.csv",
            "selection must follow the run, not the row index"
        );
        assert_eq!(st.frame_cache.len(), 3);

        // Typed runs (no log file) are listed too, without a chart.
        fs::write(
            logs.join("manual.json"),
            r#"[{"id":"typed-1","t":1.0,"mode":"game","avg_fps":144.0,"low1_fps":90.0,"game":"cs2"}]"#,
        )
        .unwrap();
        st.refresh();
        let typed = st.bench_runs.iter().find(|r| r.id == "typed-1").expect("typed run listed");
        assert!(typed.frames.is_empty());
        assert_eq!(typed.avg_fps, 144.0);

        // Idle refresh: an unchanged recordings folder is not re-parsed (marker survives)...
        st.bench_runs[0].avg_fps = -1.0;
        st.refresh();
        assert_eq!(st.bench_runs[0].avg_fps, -1.0, "unchanged logs must not be re-parsed");
        // ...but any change in the folder (here a relabel) is picked up on the next refresh.
        fs::write(
            logs.join("labels.json"),
            r#"{"cs2_2026-12-01_20-10-00.csv":"game","cs2_2026-12-02_20-10-00.csv":"normal","x":"y"}"#,
        )
        .unwrap();
        st.refresh();
        assert!(st.bench_runs[0].avg_fps > 0.0);
        let older = st.bench_runs.iter().find(|r| r.id == "cs2_2026-12-01_20-10-00.csv").unwrap();
        assert_eq!(older.mode, "game", "relabel must show after the refresh");
    }

    #[test]
    fn test_gui_survives_malformed_settings_logs_and_manifests() {
        // Chaos: wrong-typed settings, junk / truncated / non-UTF-8 recordings and broken
        // Steam manifests must never panic loading, refreshing, clicking or rendering.
        let _g = ENV_LOCK.lock().unwrap();
        let sb = Sandbox::new("gui-chaos");
        use nfua_common_rs::modern_ui::ModernTokens;
        use nfua_common_rs::shm_surface::ShmSurface;
        use nfua_common_rs::text::TextEngine;
        use std::os::unix::ffi::OsStrExt;
        let logs = sb.dir.join("logs");
        fs::create_dir_all(core::settings_path().parent().unwrap()).unwrap();
        fs::write(
            core::settings_path(),
            r#"{"cpu_mode":5,"manual_game":"junk","game_allowlist":{"x":1},"game_blocklist":[null,7,"../../etc"],"process_nice":"x","mangohud_preset":[],"osd":"yes"}"#,
        )
        .unwrap();
        fs::write(logs.join("empty.csv"), "").unwrap();
        fs::write(logs.join("trunc_2026-12-01_20-10-00.csv"), "os,cpu\nfps,frametime\n12.").unwrap();
        fs::write(logs.join(std::ffi::OsStr::from_bytes(b"bad\xff\xfename.csv")), b"\xff\x00").unwrap();
        fs::write(logs.join("labels.json"), "[1,2").unwrap();
        fs::write(logs.join("manual.json"), r#"{"not":"a list"}"#).unwrap();
        let apps = sb.dir.join("home/.local/share/Steam/steamapps");
        fs::create_dir_all(&apps).unwrap();
        fs::write(apps.join("appmanifest_1.acf"), "\"AppState\"\n{\n\"appid\" \"1").unwrap();
        fs::write(apps.join("appmanifest_2.acf"), b"\xff\xfe\x00").unwrap();
        fs::write(apps.join("libraryfolders.vdf"), "\"path\" \"/nonexistent/../../\0\"\n").unwrap();

        let mut st = gui::GuiState::load();
        st.refresh();
        let mut surf = ShmSurface::new_offscreen(1520, 1040);
        let mut eng = TextEngine::new(None).expect("text engine");
        for dark in [true, false] {
            let tok = ModernTokens::from_mode_accent(dark, "#3898ff");
            for page in gui::Page::ALL {
                st.page = page;
                gui::render_gui(&mut surf, &mut eng, &mut st, &tok, 2.0);
                // Out-of-range indices from a stale hit map are ignored, not indexed.
                for act in [
                    gui::HitAction::SelectRun(999),
                    gui::HitAction::ToggleGame(999),
                    gui::HitAction::ToggleCore(999),
                    gui::HitAction::CycleSetting("process_nice"),
                    gui::HitAction::CycleSetting("mangohud_preset"),
                    gui::HitAction::CpuPreset("physical"),
                ] {
                    st.handle_action(act);
                }
                gui::render_gui(&mut surf, &mut eng, &mut st, &tok, 2.0);
            }
        }
        // Telemetry probes (they run processes) are skipped off the Overview and
        // re-read as soon as the Overview is opened again.
        st.handle_action(gui::HitAction::Nav(gui::Page::Settings));
        st.telemetry.gpu_power = "marker".into();
        st.refresh();
        assert_eq!(st.telemetry.gpu_power, "marker", "no GPU probe off the Overview");
        st.handle_action(gui::HitAction::Nav(gui::Page::Overview));
        assert_ne!(st.telemetry.gpu_power, "marker", "Overview re-probes at once");

        // A tiny surface (smaller than the minimum window) must not panic either.
        let mut tiny = ShmSurface::new_offscreen(40, 30);
        let tok = ModernTokens::from_mode_accent(true, "#3898ff");
        for page in gui::Page::ALL {
            st.page = page;
            gui::render_gui(&mut tiny, &mut eng, &mut st, &tok, 2.0);
        }
    }

    #[test]
    fn test_gui_render_pages_and_cpu_presets_in_sandbox() {
        // Runs inside the sandbox: GuiState::load() + presets write settings.json, which
        // must never be the real one when the suite runs outside an agent session.
        let _g = ENV_LOCK.lock().unwrap();
        let _sb = Sandbox::new("gui-render");
        use nfua_common_rs::modern_ui::ModernTokens;
        use nfua_common_rs::shm_surface::ShmSurface;
        use nfua_common_rs::text::TextEngine;
        let mut surf = ShmSurface::new_offscreen(1520, 1040);
        let mut eng = TextEngine::new(None).expect("text engine");
        let tok = ModernTokens::from_mode_accent(false, "#3898ff");
        let mut st = gui::GuiState::load();
        assert!(st.may_act, "sandbox (test root) allows settings writes");
        st.bench_runs.push(gui::BenchRunView {
            id: "sample.csv".into(),
            file: PathBuf::from("/nonexistent/sample.csv"),
            game: "sample_game with a very long name that must be elided in the narrow window".into(),
            mode: "game".into(),
            avg_fps: 240.0,
            low1_fps: 185.0,
            low01_fps: 142.0,
            worst_ms: 9.2,
            stutters: 1,
            frames: vec![4.1, 4.2, 4.0, 6.5, 4.1, 4.3, 4.2, 4.0],
        });
        for page in gui::Page::ALL {
            st.page = page;
            gui::render_gui(&mut surf, &mut eng, &mut st, &tok, 2.0);
            assert!(!st.hits.is_empty(), "page {page:?} must register hit regions");
            let right = surf.width() as i32;
            for (r, act) in &st.hits {
                assert!(r.x + r.w <= right, "{act:?} hit rect leaves the window");
            }
        }
        // CPU tiles stay inside the content column at the minimum window width.
        st.ncpu = 16;
        st.page = gui::Page::CpuAffinity;
        gui::render_gui(&mut surf, &mut eng, &mut st, &tok, 2.0);
        let content_right = surf.width() as i32 - 48;
        for (r, act) in &st.hits {
            if let gui::HitAction::ToggleCore(_) = act {
                assert!(r.x + r.w <= content_right, "{act:?} tile overflows the column");
            }
        }

        // A preset that would tick every CPU is refused (no background core left).
        let before = core::read_settings();
        st.ncpu = 1;
        st.apply_cpu_preset("half");
        assert_eq!(core::read_settings(), before, "invalid mask must not be saved");
        assert!(st.toast.contains("at least 1 core"));
    }

    #[test]
    fn test_gui_manual_cpu_map_is_what_the_core_uses() {
        let _g = ENV_LOCK.lock().unwrap();
        let sb = Sandbox::new("gui-manual");
        // 8 cores without SMT, then 4 cores x 2 threads (siblings c, c+4).
        let flat = make_fake_sys(
            &sb.dir, "flat8", 8, &[(0..8).collect()], None, None, None, None, None, None, None,
        );
        env::set_var("NFUA_GAMEMODE_SYS", &flat);
        let mut st = gui::GuiState::load();
        assert_eq!(st.ncpu, 8, "tile count follows the core's CPU layout");

        st.apply_cpu_preset("half");
        let want: BTreeSet<usize> = (0..4).collect();
        assert_eq!(st.game_cores, want);
        // Regression: the map was saved under "8" while the core reads "<model>|0-7",
        // so Game Mode ignored it ("no game cores chosen") and ran without a split.
        let ch = core::cpu_choice(None);
        assert_eq!(ch.kind, "manual");
        assert!(ch.split, "{}", ch.reason);
        assert_eq!(ch.game, want);
        st.refresh();
        assert_eq!(st.game_cores, want, "the view must not snap back after a refresh");

        // Tile clicks go through the same path.
        st.handle_action(gui::HitAction::ToggleCore(5));
        assert_eq!(core::cpu_choice(None).game, BTreeSet::from([0, 1, 2, 3, 5]));

        st.apply_cpu_preset("all");
        assert_eq!(core::cpu_choice(None).kind, "off");
        assert_eq!(st.game_cores.len(), 8);

        // SMT: picking one thread per core widens to every CPU -> refused, nothing saved.
        let smt = make_fake_sys(
            &sb.dir,
            "smt4x2",
            8,
            &[(0..8).collect()],
            Some(&pairs(4, 4)),
            None, None, None, None, None, None,
        );
        env::set_var("NFUA_GAMEMODE_SYS", &smt);
        st.refresh();
        // First Half = first 2 of 4 cores with both threads.
        st.handle_action(gui::HitAction::CpuPreset("half"));
        let ch = core::cpu_choice(None);
        assert!(ch.split, "{}", ch.reason);
        assert_eq!(ch.game, BTreeSet::from([0, 1, 4, 5]));
        assert_eq!(st.game_cores, ch.game);
        // From All, unticking one thread tile unticks its whole core (it used to be
        // refused forever, because the sibling kept the core "ticked").
        st.handle_action(gui::HitAction::CpuPreset("all"));
        st.handle_action(gui::HitAction::ToggleCore(3));
        let ch = core::cpu_choice(None);
        assert!(ch.split, "{}", ch.reason);
        assert_eq!(ch.rest, BTreeSet::from([3, 7]));
        assert_eq!(st.game_cores, ch.game);
        // Re-ticking the last background core would leave none: refused with a hint.
        let split_before = core::read_settings();
        st.handle_action(gui::HitAction::ToggleCore(7));
        assert_eq!(core::read_settings(), split_before);
        assert!(st.toast.contains("All Cores"), "{}", st.toast);
        // One thread per core widens to every CPU -> refused, nothing saved.
        let before = core::read_settings();
        st.handle_action(gui::HitAction::CpuPreset("physical"));
        assert_eq!(core::read_settings(), before, "a pick with no background CPU is not saved");
        assert!(st.toast.contains("no CPU for background"), "{}", st.toast);
    }
}
