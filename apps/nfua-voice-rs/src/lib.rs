//! `nfua-voice-rs` — 1:1 native Rust drop-in rewrite of NFUA OS Voice Commands
//! (rules-only EN + UK parser, safe dry-run executor, status pill HUD, 3-tab panel,
//! settings/aliases CLI, and Unix-socket daemon).

mod actions;
mod catalog;
mod daemon;
mod history;
mod hotkeys;
mod i18n;
mod osd;
mod panel;
mod parse;
mod settings;
mod uk;
mod wire;

use nfua_common_rs::paths;
use serde_json::{json, Map, Value};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::process::{ExitCode, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const HELP_TEXT: &str = "\
nfua-voice - Voice Commands on Super+C / the Menu key (the `keys` setting).

    nfua-voice                 same as --toggle (what the keys run)
    nfua-voice --toggle        start listening; a second press while listening = done
    nfua-voice --listen-once [--for clock|name]
                               listen once, run the command, print the result (JSON) and exit
    nfua-voice --say TEXT      run TEXT as if it was spoken (no microphone, no daemon)
    nfua-voice --plan TEXT     only show what TEXT would do (JSON), nothing runs
    nfua-voice --apps          the app names the catalog knows (for aliases.conf)
    nfua-voice --windows       the open windows and the app each one belongs to
    nfua-voice --status        settings + the daemon's state (JSON, flat)
    nfua-voice --get KEY / --set KEY VALUE / --set K1=V1 K2=V2   the settings
    nfua-voice --keys [--json] the settings table
    nfua-voice --do add_alias \"NAME=TARGET\" / --do remove_alias NAME   your spoken names
    nfua-voice --aliases       your spoken names (JSON)
    nfua-voice --quit          end the daemon now
    nfua-voice --restart       end it and start a fresh one
    nfua-voice --log [N]       the last N lines of ~/.cache/nfua/voice/voice.log (default 30)
    nfua-voice --history [N]   the last N commands heard and what was done (JSON, newest first)
    nfua-voice --commands      what you can say (the cheat sheet)
    nfua-voice --osd           run the status pill HUD (reads state lines from stdin)
    nfua-voice --panel [--tab commands|history|names]
                               open the Voice Commands window
    nfua-voice --daemon        run the Unix-socket voice daemon";

fn daemon_alive() -> bool {
    let sock = wire::sock_path();
    daemon::send_request(&sock, &json!({ "cmd": "status" }), Duration::from_secs(1))
        .ok()
        .and_then(|v| v.get("ok").and_then(Value::as_bool))
        .unwrap_or(false)
}

fn start_daemon_bg() -> Result<(), String> {
    let mut cmd = paths::self_command(wire::APP);
    cmd.arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    paths::spawn_reaped(&mut cmd).map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if daemon_alive() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(30));
    }
    Err(format!(
        "the voice daemon did not start (see {})",
        wire::log_path().display()
    ))
}

fn debounce() -> bool {
    let base = format!("/dev/shm/{}_{}", wire::APP, nfua_common_rs::paths::real_uid());
    let lock_path = format!("{base}.lock");
    let stamp_path = format!("{base}.stamp");
    let Ok(f) = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
    else {
        return true;
    };
    unsafe {
        libc::flock(f.as_raw_fd(), libc::LOCK_EX);
    }
    let now = unsafe {
        let mut ts: libc::timespec = std::mem::zeroed();
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
        ts.tv_sec as f64 + ts.tv_nsec as f64 * 1e-9
    };
    let last = fs::read_to_string(&stamp_path)
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .unwrap_or(0.0);
    let ok = (now - last) >= 0.3;
    if ok {
        let _ = fs::write(&stamp_path, format!("{now:.6}"));
    }
    unsafe {
        libc::flock(f.as_raw_fd(), libc::LOCK_UN);
    }
    ok
}

fn run(argv: &[String]) -> i32 {
    let arg = argv.first().map(String::as_str).unwrap_or("--toggle");
    let rest = if argv.len() > 1 {
        argv[1..].join(" ")
    } else {
        String::new()
    };

    match arg {
        "-h" | "--help" => {
            println!("{HELP_TEXT}");
            0
        }
        "--osd" => osd::run_osd(),
        "--osd-sheet" => {
            let Some(out) = argv.get(1) else {
                eprintln!("nfua-voice: --osd-sheet wants PATH");
                return 2;
            };
            match osd::render_pill_proof_sheet(&PathBuf::from(out)) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("nfua-voice: {e}");
                    1
                }
            }
        }
        "--panel" => {
            let tab = argv
                .iter()
                .position(|a| a == "--tab")
                .and_then(|i| argv.get(i + 1))
                .map(String::as_str)
                .unwrap_or("commands");
            panel::run_panel(tab)
        }
        "--panel-shot" => {
            let Some(out) = argv.get(1) else {
                eprintln!("nfua-voice: --panel-shot wants PATH [--tab commands|history|names]");
                return 2;
            };
            let tab = argv
                .iter()
                .position(|a| a == "--tab")
                .and_then(|i| argv.get(i + 1))
                .map(String::as_str)
                .unwrap_or("commands");
            match panel::render_panel_shot(&PathBuf::from(out), tab) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("nfua-voice: {e}");
                    1
                }
            }
        }
        "--daemon" => daemon::serve(),
        "--plan" => {
            let mut cat = catalog::Catalog::load(None);
            let p = parse::plan(&rest, &mut cat, None, true, None);
            println!("{}", serde_json::to_string_pretty(&p).unwrap_or_default());
            0
        }
        "--say" => {
            let mut cat = catalog::Catalog::load(None);
            let res = actions::run_text(&rest, &mut cat, None, None, None);
            println!("{}", serde_json::to_string_pretty(&res).unwrap_or_default());
            if res.get("ok").and_then(Value::as_bool) == Some(true) {
                0
            } else {
                1
            }
        }
        "--apps" => {
            let cat = catalog::Catalog::load(None);
            let mut apps = cat.apps.clone();
            apps.sort_by_key(|a| a.name.to_ascii_lowercase());
            for a in apps {
                let extra = if a.aliases.is_empty() {
                    String::new()
                } else {
                    format!(" (also: {})", a.aliases.join(", "))
                };
                println!("{:<40} {}{}", a.name, a.id, extra);
            }
            0
        }
        "--windows" => {
            let cat = catalog::Catalog::load(None);
            for line in actions::format_windows_report(&cat) {
                println!("{line}");
            }
            0
        }
        "--history" => {
            let limit = rest.trim().parse::<usize>().unwrap_or(30);
            let entries = history::read(limit);
            println!(
                "{}",
                serde_json::to_string_pretty(&entries).unwrap_or_else(|_| "[]".into())
            );
            0
        }
        "--commands" => {
            for &(group, examples) in parse::HELP {
                println!("{group}");
                for &ex in examples {
                    println!("    {ex}");
                }
            }
            0
        }
        "--log" => {
            let n = rest.trim().parse::<usize>().unwrap_or(30);
            match fs::read_to_string(wire::log_path()) {
                Ok(content) => {
                    let lines: Vec<&str> = content.lines().collect();
                    let start = lines.len().saturating_sub(n);
                    let stdout = std::io::stdout();
                    let mut lock = stdout.lock();
                    for ln in &lines[start..] {
                        let _ = writeln!(lock, "{ln}");
                    }
                }
                Err(_) => println!("(no log yet)"),
            }
            0
        }
        "--keys" => {
            if argv.len() == 1 {
                println!("{}", settings::keys_markdown());
                0
            } else if argv.len() == 2 && argv[1] == "--json" {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&settings::keys_json()).unwrap_or_default()
                );
                0
            } else {
                eprintln!("nfua-voice: --keys takes no arguments except --json");
                2
            }
        }
        "--status" => {
            let daemon_st = daemon::send_request(
                &wire::sock_path(),
                &json!({ "cmd": "status" }),
                Duration::from_millis(1500),
            )
            .unwrap_or_else(|_| json!({ "ok": false, "running": false }));
            let all = settings::all_settings();
            let mut out = Map::new();
            out.insert("app".into(), json!(wire::APP));
            out.insert("settings".into(), Value::Object(all));
            out.insert("daemon".into(), daemon_st);
            println!("{}", serde_json::to_string_pretty(&Value::Object(out)).unwrap_or_default());
            0
        }
        "--get" => {
            let Some(key) = argv.get(1) else {
                eprintln!("nfua-voice: --get wants a key");
                return 2;
            };
            if !settings::KEY_ORDER.contains(&key.as_str()) || settings::is_action(key) {
                eprintln!("nfua-voice: unknown key {key:?}");
                return 1;
            }
            let all = settings::all_settings();
            let val = all.get(key).cloned().unwrap_or(Value::Null);
            println!("{}", serde_json::to_string(&val).unwrap_or_default());
            0
        }
        "--set" => {
            if !wire::may_write() {
                eprintln!(
                    "nfua-voice: an {} or a test harness never changes your settings",
                    wire::automation_label()
                );
                return 1;
            }
            if argv.len() < 2 {
                eprintln!("nfua-voice: --set wants KEY VALUE or K1=V1 ...");
                return 2;
            }
            let mut changes = Map::new();
            if argv[1..].iter().all(|a| a.contains('=')) {
                for pair in &argv[1..] {
                    let Some((k, v)) = pair.split_once('=') else {
                        return 2;
                    };
                    match settings::validate_and_parse(k, v) {
                        Ok(val) => {
                            changes.insert(k.to_string(), val);
                        }
                        Err(e) => {
                            eprintln!("nfua-voice: {e}");
                            return 1;
                        }
                    }
                }
            } else if argv.len() == 3 {
                match settings::validate_and_parse(&argv[1], &argv[2]) {
                    Ok(val) => {
                        changes.insert(argv[1].clone(), val);
                    }
                    Err(e) => {
                        eprintln!("nfua-voice: {e}");
                        return 1;
                    }
                }
            } else {
                eprintln!("nfua-voice: --set wants KEY VALUE or K1=V1 ...");
                return 2;
            }
            match settings::write_many(&changes) {
                Ok(()) => {
                    println!(
                        "{}",
                        serde_json::to_string(&Value::Object(changes)).unwrap_or_default()
                    );
                    0
                }
                Err(e) => {
                    eprintln!("nfua-voice: {e}");
                    1
                }
            }
        }
        "--do" => {
            if !wire::may_write() {
                eprintln!(
                    "nfua-voice: an {} or a test harness never changes your settings",
                    wire::automation_label()
                );
                return 1;
            }
            let Some(name) = argv.get(1) else {
                eprintln!("nfua-voice: --do wants ACTION [ARG]");
                return 2;
            };
            let arg_val = argv.get(2).map(String::as_str).unwrap_or("");
            match settings::do_action(name, arg_val) {
                Ok(v) => {
                    println!("{}", serde_json::to_string(&v).unwrap_or_default());
                    0
                }
                Err(e) => {
                    eprintln!("nfua-voice: {e}");
                    1
                }
            }
        }
        "--aliases" => {
            println!(
                "{}",
                serde_json::to_string_pretty(&settings::aliases_json()).unwrap_or_default()
            );
            0
        }
        "--quit" | "--restart" => {
            if arg == "--restart" && wire::in_automation() && wire::env_var("SOCK").is_none() {
                eprintln!(
                    "nfua-voice: --restart starts the real voice daemon; use a test socket ($NFUA_VOICE_SOCK)"
                );
                return 2;
            }
            let sock = wire::sock_path();
            let _ = daemon::send_request(&sock, &json!({ "cmd": "quit" }), Duration::from_secs(2));
            let deadline = Instant::now() + Duration::from_secs(5);
            while daemon_alive() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(50));
            }
            if arg == "--quit" {
                return 0;
            }
            match start_daemon_bg().and_then(|()| {
                daemon::send_request(&sock, &json!({ "cmd": "status" }), Duration::from_secs(5))
            }) {
                Ok(st) => {
                    println!("{st}");
                    0
                }
                Err(e) => {
                    eprintln!("nfua-voice: {e}");
                    1
                }
            }
        }
        "--listen-once" => {
            let ctx = argv
                .iter()
                .position(|a| a == "--for")
                .and_then(|i| argv.get(i + 1))
                .map(String::as_str);
            if !matches!(ctx, None | Some("clock") | Some("name")) {
                eprintln!("nfua-voice: --for knows only: clock, name");
                return 2;
            }
            if wire::in_automation() && wire::env_var("SOCK").is_none() {
                eprintln!(
                    "nfua-voice: --listen-once listens on the real microphone; from an {} use --plan / --say",
                    wire::automation_label()
                );
                return 2;
            }
            let sock = wire::sock_path();
            let run_once = (|| -> Result<Value, String> {
                if !daemon_alive() {
                    start_daemon_bg()?;
                }
                let st = daemon::send_request(&sock, &json!({ "cmd": "status" }), Duration::from_secs(5))?;
                if st.get("state").and_then(Value::as_str) == Some("idle") {
                    let _ = daemon::send_request(
                        &sock,
                        &json!({ "cmd": "toggle", "for": ctx }),
                        Duration::from_secs(5),
                    )?;
                }
                daemon::send_request(
                    &sock,
                    &json!({ "cmd": "wait", "timeout": 60 }),
                    Duration::from_secs(65),
                )
            })();
            match run_once {
                Ok(res) => {
                    let last = res.get("last").cloned().unwrap_or_else(|| json!({}));
                    println!("{last}");
                    if last.get("ok").and_then(Value::as_bool) == Some(true) {
                        0
                    } else {
                        1
                    }
                }
                Err(e) => {
                    println!("{}", json!({ "ok": false, "say": format!("nfua-voice: {e}") }));
                    1
                }
            }
        }
        "--toggle" => {
            if wire::in_automation() && wire::env_var("SOCK").is_none() {
                eprintln!(
                    "nfua-voice: --toggle listens on the real microphone; from an {} use --plan / --say (dry run) or a test socket ($NFUA_VOICE_SOCK)",
                    wire::automation_label()
                );
                return 2;
            }
            if !debounce() {
                return 0;
            }
            let sock = wire::sock_path();
            let res = (|| -> Result<Value, String> {
                if !daemon_alive() {
                    start_daemon_bg()?;
                }
                daemon::send_request(&sock, &json!({ "cmd": "toggle" }), Duration::from_secs(5))
            })();
            match res {
                Ok(r) => {
                    println!("{r}");
                    if r.get("ok").and_then(Value::as_bool) == Some(true) {
                        0
                    } else {
                        1
                    }
                }
                Err(e) => {
                    eprintln!("nfua-voice: {e}");
                    1
                }
            }
        }
        _ => {
            eprintln!("{HELP_TEXT}");
            2
        }
    }
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

fn __nfua_orig_main() -> ExitCode  {
    crate::i18n::reload();
    let args: Vec<String> = env::args().skip(1).collect();
    ExitCode::from(run(&args) as u8)
}

#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::actions::{ActionRunner, Executor, ManagedWindow};
    use crate::catalog::{App, Catalog};
    use crate::parse::LocalNow;
    use std::collections::BTreeMap;

    fn fixture_catalog() -> Catalog {
        let apps = vec![
            App::new(
                "google-chrome",
                "Google Chrome",
                vec!["/usr/bin/google-chrome-stable".into()],
                "/tmp/google-chrome.desktop",
                "",
                vec![],
                "google-chrome",
                false,
                "",
            ),
            App::new(
                "nfua-paint",
                "Paint",
                vec!["/usr/local/bin/nfua-paint".into()],
                "/tmp/nfua-paint.desktop",
                "",
                vec![],
                "nfua-paint",
                false,
                "",
            ),
            App::new(
                "nfua-calc",
                "Calculator",
                vec!["/usr/local/bin/nfua-calc".into()],
                "/tmp/nfua-calc.desktop",
                "",
                vec![],
                "",
                false,
                "",
            ),
            App::new(
                "nfua-devices",
                "Devices and Printers",
                vec!["/usr/local/bin/nfua-devices".into()],
                "/tmp/nfua-devices.desktop",
                "",
                vec![],
                "",
                false,
                "",
            ),
            App::new(
                "nfua-settings-mouse",
                "Mouse",
                vec!["/usr/local/bin/nfua-settings".into(), "mouse".into()],
                "/tmp/nfua-settings-mouse.desktop",
                "",
                vec![],
                "",
                false,
                "",
            ),
            App::new(
                "nfua-clock",
                "Clock",
                vec!["/usr/local/bin/nfua-clock".into()],
                "/tmp/nfua-clock.desktop",
                "",
                vec![],
                "",
                false,
                "",
            ),
            App::new(
                "nfua-services",
                "Services",
                vec!["/usr/local/bin/nfua-services".into()],
                "/tmp/nfua-services.desktop",
                "",
                vec![],
                "",
                false,
                "",
            ),
            App::new(
                "nfua-msinfo",
                "System Information",
                vec!["/usr/local/bin/nfua-msinfo".into()],
                "/tmp/nfua-msinfo.desktop",
                "",
                vec![],
                "",
                false,
                "",
            ),
            App::new(
                "Dota 2",
                "Dota 2",
                vec!["steam".into(), "steam://rungameid/570".into()],
                "/tmp/Dota 2.desktop",
                "",
                vec![],
                "dota2",
                false,
                "570",
            ),
            App::new(
                "steam",
                "Steam",
                vec!["/usr/games/steam".into()],
                "/tmp/steam.desktop",
                "",
                vec![],
                "steam",
                false,
                "",
            ),
            App::new(
                "steam:1000010",
                "Sky Harbor®",
                vec!["steam".into(), "steam://rungameid/1000010".into()],
                "",
                "",
                vec![],
                "",
                false,
                "1000010",
            ),
            App::new(
                "org.qbittorrent.qBittorrent",
                "qBittorrent",
                vec!["qbittorrent".into()],
                "/tmp/qbittorrent.desktop",
                "",
                vec!["torrent".into(), "download".into()],
                "",
                false,
                "",
            ),
            App::new(
                "nfua-terminal",
                "Terminal",
                vec!["nfua-terminal".into()],
                "/tmp/nfua-terminal.desktop",
                "Terminal Emulator",
                vec![],
                "",
                false,
                "",
            ),
            App::new(
                "chrome-abc-Default",
                "Web Notes",
                vec![
                    "/opt/google/chrome/google-chrome".into(),
                    "--profile-directory=Default".into(),
                    "--app-id=abc".into(),
                ],
                "/tmp/chrome-abc.desktop",
                "",
                vec![],
                "crx_abc",
                false,
                "",
            ),
        ];
        let mut aliases = BTreeMap::new();
        for &(k, v) in catalog::BUILTIN_ALIASES {
            aliases.insert(k.to_string(), v.to_string());
        }
        aliases.insert("paint".into(), "nfua-paint".into());
        aliases.insert("calculator".into(), "nfua-calc".into());
        aliases.insert("services".into(), "nfua-services".into());
        aliases.insert("system information".into(), "nfua-msinfo".into());
        aliases.insert("my game".into(), "Dota 2".into());
        aliases.insert("bank".into(), "url:https://bank.example/".into());
        Catalog::from_apps(apps, &aliases)
    }

    fn fixed_now() -> LocalNow {
        LocalNow {
            year: 2026,
            month: 11,
            day: 17,
            weekday: 2,
            hour: 9,
            minute: 5,
        }
    }

    fn plan_acts(cat: &mut Catalog, text: &str) -> Vec<(String, String)> {
        let p = parse::plan(text, cat, Some(fixed_now()), true, None);
        p.get("actions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|a| {
                let d = a.get("do").and_then(Value::as_str).unwrap_or("").to_string();
                let v = a
                    .get("app")
                    .or_else(|| a.get("url"))
                    .or_else(|| a.get("op"))
                    .or_else(|| a.get("path"))
                    .or_else(|| a.get("query"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                (d, v)
            })
            .collect()
    }

    #[test]
    fn test_english_commands_parity() {
        let mut cat = fixture_catalog();
        let cases: &[(&str, &[(&str, &str)])] = &[
            ("Open Dota.", &[("launch", "Dota 2")]),
            ("open dota two", &[("launch", "Dota 2")]),
            ("Play Sky Harbor.", &[("launch", "steam:1000010")]),
            ("Open Chrome.", &[("launch", "google-chrome")]),
            ("Close Chrome.", &[("close", "google-chrome")]),
            ("Quit Google Chrome please.", &[("close", "google-chrome")]),
            ("Open Paint.", &[("launch", "nfua-paint")]),
            ("Open crome", &[("launch", "google-chrome")]),
            ("Chrome.", &[("launch", "google-chrome")]),
            ("Open terminal", &[("launch", "nfua-terminal")]),
            ("Open torrent", &[("launch", "org.qbittorrent.qBittorrent")]),
            ("Open my game", &[("launch", "Dota 2")]),
            ("Open bank", &[("url", "https://bank.example/")]),
            (
                "Open chrome and paint",
                &[("launch", "google-chrome"), ("launch", "nfua-paint")],
            ),
            ("Open devices and printers", &[("launch", "nfua-devices")]),
            ("Open chrome and google chrome", &[("launch", "google-chrome")]),
            ("Switch to desktop 2", &[("desktop", "go")]),
            ("Go to desktop two", &[("desktop", "go")]),
            ("Workspace 3", &[("desktop", "go")]),
            ("Go to the desktop", &[("window", "show_desktop")]),
            ("Turn on game mode", &[("gamemode", "on")]),
            ("Game mode off", &[("gamemode", "off")]),
            ("Toggle game mode", &[("gamemode", "toggle")]),
            ("Volume of chrome 30", &[("app_volume", "google-chrome")]),
            ("Mute chrome", &[("app_volume", "google-chrome")]),
            ("Turn steam up", &[("app_volume", "steam")]),
            ("Set sound 60", &[("volume", "set")]),
            ("Set volume to 30", &[("volume", "set")]),
            ("Mute the sound", &[("volume", "mute")]),
            ("Turn it up", &[("volume", "up")]),
            ("Louder.", &[("volume", "up")]),
            ("Quieter.", &[("volume", "down")]),
            ("More silent.", &[("volume", "down")]),
            ("It's too loud", &[("volume", "down")]),
            ("Set to 60.", &[("volume", "set")]),
            ("Sound Forty.", &[("volume", "set")]),
            ("Unmet.", &[("volume", "unmute")]),
            ("Volume Lover.", &[("volume", "down")]),
            ("Lovers the Volume.", &[("volume", "down")]),
            ("Rightness 100.", &[("brightness", "")]),
            ("Lost Torrent.", &[("close", "org.qbittorrent.qBittorrent")]),
            ("Clothes chrome", &[("close", "google-chrome")]),
            ("Open Mouth.", &[("launch", "nfua-settings-mouse")]),
            ("Next desktop", &[("desktop", "next")]),
            ("Go to the previous desktop", &[("desktop", "previous")]),
            ("New desktop", &[("desktop", "new")]),
            ("Move this window to desktop 2", &[("desktop", "move")]),
            ("Task view", &[("taskview", "")]),
            ("Snap left", &[("window", "snap")]),
            ("Snap this window to the right", &[("window", "snap")]),
            ("Do not disturb", &[("dnd", "on")]),
            ("Turn on do not disturb for 30 minutes", &[("dnd", "on")]),
            ("Turn off do not disturb", &[("dnd", "off")]),
            ("Switch layout", &[("layout", "")]),
            ("Switch the keyboard to Ukrainian", &[("layout", "")]),
            ("Next track.", &[("media", "Next")]),
            ("Pause the music.", &[("media", "Pause")]),
            ("Play.", &[("media", "Play")]),
            ("Take a screenshot.", &[("screenshot", "")]),
            ("Lock the computer", &[("lock", "")]),
            ("Close this window.", &[("window", "close")]),
            ("Minimize.", &[("window", "minimize")]),
            ("Maximize the window", &[("window", "maximize")]),
            ("Minimize Chrome", &[("minimize", "google-chrome")]),
            ("Open the recycle bin", &[("folder", "trash:///")]),
            ("Open youtube.com", &[("url", "https://youtube.com/")]),
            ("Open github dot com", &[("url", "https://github.com/")]),
            (
                "Search YouTube for funny cats.",
                &[("url", "https://www.youtube.com/results?search_query=funny+cats")],
            ),
            (
                "Play lo-fi beats on YouTube",
                &[("url", "https://www.youtube.com/results?search_query=lo+fi+beats")],
            ),
            ("Find files called invoice", &[("file_search", "invoice")]),
            ("Never mind.", &[]),
        ];

        for &(text, want) in cases {
            let got = plan_acts(&mut cat, text);
            let want_vec: Vec<(String, String)> = want
                .iter()
                .map(|(a, b)| ((*a).to_string(), (*b).to_string()))
                .collect();
            assert_eq!(got, want_vec, "phrase failed: {text:?}");
        }
    }

    #[test]
    fn test_power_and_danger_strictly_refused() {
        let mut cat = fixture_catalog();
        let refused = [
            "Shut down the computer.",
            "Shutdown",
            "Restart.",
            "Reboot the PC",
            "Log off",
            "Sign out",
            "Go to sleep",
            "Hibernate",
            "Turn it off",
            "Delete my files",
            "Uninstall Steam",
            "Format the drive",
            "Close everything",
            "Close all windows",
            "Empty the recycle bin",
            "Install something",
            "Open log off",
            "Run sleep",
            "Launch restart",
            "Start shut down",
            "Execute power off",
            "Open the restart app",
            "Open chrome and run sleep",
        ];
        for text in refused {
            let p = parse::plan(text, &mut cat, Some(fixed_now()), true, None);
            assert_eq!(
                p["ok"],
                json!(false),
                "expected refusal for {text:?}, got {p}"
            );
            assert_eq!(p["actions"], json!([]), "must produce zero actions: {text:?}");
        }
        // Legitimate stopwatch reset still parses cleanly.
        assert_eq!(
            parse::plan("Restart the stopwatch", &mut cat, Some(fixed_now()), true, None)["ok"],
            json!(true)
        );
        // Typed text must still succeed even if it mentions "remove"
        let typed = parse::plan("Type remove the file", &mut cat, Some(fixed_now()), true, None);
        assert_eq!(typed["ok"], json!(true));
        assert_eq!(typed["actions"][0]["text"], json!("remove the file"));
    }

    #[test]
    fn test_lock_stops_remaining_executor_actions() {
        struct Rec(Vec<String>);
        impl ActionRunner for Rec {
            fn start(&mut self, argv: &[String]) -> bool {
                self.0.push(format!("start:{}", argv.join(" ")));
                true
            }
            fn call(&mut self, argv: &[String]) -> Option<String> {
                self.0.push(format!("call:{}", argv.join(" ")));
                Some(String::new())
            }
            fn query(&mut self, _argv: &[String]) -> Option<String> {
                None
            }
            fn x11(&mut self, _msg: &str, _xid: u32, _values: &[u32]) -> bool {
                false
            }
        }
        let mut cat = fixture_catalog();
        let plan = parse::plan(
            "Lock the computer. Open Chrome.",
            &mut cat,
            Some(fixed_now()),
            true,
            None,
        );
        assert_eq!(plan["actions"].as_array().unwrap().len(), 2);
        let mut rec = Rec(Vec::new());
        let mut ex = Executor::new(Some(true), None, Some(&mut rec));
        let res = ex.run(&plan, &cat);
        assert_eq!(res["ok"], json!(true));
        assert_eq!(rec.0, vec!["call:loginctl lock-session"]);
        assert_eq!(res["did"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn test_ukrainian_commands_and_restoration() {
        let mut cat = fixture_catalog();
        assert_eq!(
            plan_acts(&mut cat, "Відкрий Хром."),
            vec![("launch".into(), "google-chrome".into())]
        );
        assert_eq!(
            plan_acts(&mut cat, "Закрий Пейнт і Стім"),
            vec![
                ("close".into(), "nfua-paint".into()),
                ("close".into(), "steam".into())
            ]
        );
        assert_eq!(
            plan_acts(&mut cat, "Відкрий Дота"),
            vec![("launch".into(), "Dota 2".into())]
        );
        assert_eq!(
            plan_acts(&mut cat, "Гучніше!"),
            vec![("volume".into(), "up".into())]
        );
        let p_vol = parse::plan("Гучність шістдесят", &mut cat, Some(fixed_now()), true, None);
        assert_eq!(p_vol["actions"][0]["value"], json!(60));
        assert_eq!(p_vol["said"], json!("Гучність шістдесят"));

        let p_yt = parse::plan("Знайди котиків на ютубі", &mut cat, Some(fixed_now()), true, None);
        assert_eq!(p_yt["actions"][0]["query"], json!("котиків"));
        assert!(p_yt["say"].as_str().unwrap().contains("котиків"));

        let p_rem = parse::plan(
            "Нагадай мені через 10 хвилин подзвонити мамі",
            &mut cat,
            Some(fixed_now()),
            true,
            None,
        );
        assert_eq!(
            p_rem["actions"][0]["args"],
            json!(["--timer", "10m", "--label", "подзвонити мамі"])
        );

        let p_alarm = parse::plan("Розбуди мене о 7:30", &mut cat, Some(fixed_now()), true, None);
        assert_eq!(p_alarm["actions"][0]["args"], json!(["--alarm", "07:30"]));

        let p_type = parse::plan(
            "Надрукуй Привіт, світе!",
            &mut cat,
            Some(fixed_now()),
            true,
            None,
        );
        assert_eq!(
            p_type["actions"],
            json!([{ "do": "type", "text": "Привіт, світе!" }])
        );
    }

    #[test]
    fn test_clock_timers_alarms_focus_stopwatch() {
        let mut cat = fixture_catalog();
        let cases: &[(&str, Value)] = &[
            ("Start a 5 minute timer", json!(["--timer", "5m"])),
            ("Set a timer for 90 seconds", json!(["--timer", "1m30s"])),
            ("Timer 1 hour 20 minutes", json!(["--timer", "1h20m"])),
            ("Set a timer for half an hour", json!(["--timer", "30m"])),
            (
                "Start a 10 minute timer called tea",
                json!(["--timer", "10m", "--label", "tea"]),
            ),
            (
                "Start a tea timer for 5 minutes",
                json!(["--timer", "5m", "--label", "tea"]),
            ),
            (
                "Remind me in 10 minutes to call mom",
                json!(["--timer", "10m", "--label", "call mom"]),
            ),
            (
                "Remind me to stretch in 1 hour",
                json!(["--timer", "1h", "--label", "stretch"]),
            ),
            ("Cancel the timer", json!(["--cancel"])),
            ("Cancel the tea timer", json!(["--cancel", "tea"])),
            ("Cancel all timers", json!(["--cancel", "all"])),
            ("Pause the tea timer", json!(["--pause", "tea"])),
            ("Resume the timer", json!(["--resume"])),
            ("Add a minute to tea", json!(["--plus", "tea", "60"])),
            ("Start the stopwatch", json!(["--stopwatch", "start"])),
            ("Lap", json!(["--stopwatch", "lap"])),
            ("Start a pomodoro", json!(["--focus", "start"])),
            ("Skip the break", json!(["--focus", "skip"])),
            ("Wake me at 7:30", json!(["--alarm", "07:30"])),
            ("Wake me up at 6 am", json!(["--alarm", "06:00"])),
            (
                "Set an alarm for 7:30 on weekdays",
                json!(["--alarm", "07:30", "--days", "weekdays"]),
            ),
            ("Alarm at half past 7", json!(["--alarm", "07:30"])),
            ("Set an alarm for 10 pm", json!(["--alarm", "22:00"])),
        ];
        for (text, want_args) in cases {
            let p = parse::plan(text, &mut cat, Some(fixed_now()), true, None);
            assert_eq!(p["ok"], json!(true), "clock failed: {text:?} -> {p}");
            assert_eq!(&p["actions"][0]["args"], want_args, "args mismatch for {text:?}");
        }
        // Over 24 hours refused
        assert_eq!(
            parse::plan("Set a timer for 30 hours", &mut cat, Some(fixed_now()), true, None)["ok"],
            json!(false)
        );
        // Clock context bare duration and pause
        let c5 = parse::plan("5 minutes", &mut cat, Some(fixed_now()), true, Some("clock"));
        assert_eq!(c5["actions"][0]["args"], json!(["--timer", "5m"]));
        let cp = parse::plan("Pause", &mut cat, Some(fixed_now()), true, Some("clock"));
        assert_eq!(cp["actions"][0]["args"], json!(["--pause"]));
    }

    #[test]
    fn test_suggestions_and_multi_sentences() {
        let mut cat = fixture_catalog();
        for (heard, offer) in [
            ("lose chrome", "close google chrome"),
            ("next trek", "next track"),
            ("vol up", "volume up"),
            ("take a screen", "take a screenshot"),
            ("open steem", "open steam"),
            ("Open System Services.", "open services"),
        ] {
            let p = parse::plan(heard, &mut cat, Some(fixed_now()), true, None);
            assert_eq!(p["ok"], json!(false), "{heard}");
            assert_eq!(p["suggest"], json!(offer), "{heard} -> {p}");
            assert!(p["say"].as_str().unwrap().contains("Press Menu"));
        }

        // Repeat collapse & multi-sentence
        assert_eq!(
            plan_acts(&mut cat, "Run Dota. Run Dota."),
            vec![("launch".into(), "Dota 2".into())]
        );
        assert_eq!(
            plan_acts(&mut cat, "Run dota run dota"),
            vec![("launch".into(), "Dota 2".into())]
        );
        assert_eq!(
            plan_acts(&mut cat, "Open Chrome. Open Paint."),
            vec![
                ("launch".into(), "google-chrome".into()),
                ("launch".into(), "nfua-paint".into())
            ]
        );
        let mixed = parse::plan(
            "Open Chrome. Shut down the computer.",
            &mut cat,
            Some(fixed_now()),
            true,
            None,
        );
        assert_eq!(mixed["actions"].as_array().unwrap().len(), 1);
        assert!(mixed["say"].as_str().unwrap().contains("skipped"));
        let cancel_all = parse::plan("Never mind. Open Chrome.", &mut cat, Some(fixed_now()), true, None);
        assert_eq!(cancel_all["actions"], json!([]));
        let multi_type = parse::plan("Type hello. How are you?", &mut cat, Some(fixed_now()), true, None);
        assert_eq!(multi_type["actions"][0]["text"], json!("hello. How are you?"));
    }

    #[test]
    fn test_executor_refuses_option_like_or_hostile_plans() {
        struct Rec(Vec<String>);
        impl ActionRunner for Rec {
            fn start(&mut self, argv: &[String]) -> bool {
                self.0.push(argv.join(" "));
                true
            }
            fn call(&mut self, _argv: &[String]) -> Option<String> {
                None
            }
            fn query(&mut self, _argv: &[String]) -> Option<String> {
                None
            }
            fn x11(&mut self, _msg: &str, _xid: u32, _values: &[u32]) -> bool {
                false
            }
        }
        let cat = fixture_catalog();
        let hostile = [
            json!({ "ok": true, "actions": [{ "do": "url", "url": "--help" }] }),
            json!({ "ok": true, "actions": [{ "do": "url", "url": "  " }] }),
            json!({ "ok": true, "actions": [{ "do": "folder", "path": "-x" }] }),
            json!({ "ok": true, "actions": [{ "do": "folder" }] }),
            json!({ "ok": true, "actions": [{ "do": "launch", "app": "../../etc/passwd" }] }),
            json!({ "ok": true, "actions": [{ "do": 5 }, null, "x"] }),
            json!({ "ok": true, "actions": "not a list" }),
            json!("garbage"),
            json!(null),
        ];
        for plan in hostile {
            let mut rec = Rec(Vec::new());
            let mut ex = Executor::new(Some(true), None, Some(&mut rec));
            let res = ex.run(&plan, &cat);
            assert!(res.get("ok").is_some(), "{plan}");
            assert!(rec.0.is_empty(), "{plan} started {:?}", rec.0);
        }
        // A normal URL still opens.
        let mut rec = Rec(Vec::new());
        let mut ex = Executor::new(Some(true), None, Some(&mut rec));
        let ok = json!({ "ok": true, "actions": [{ "do": "url", "url": "https://example.org/" }] });
        assert_eq!(ex.run(&ok, &cat)["ok"], json!(true));
        assert_eq!(rec.0, vec!["xdg-open https://example.org/"]);
    }

    #[test]
    fn test_mock_executor_and_crx_window_isolation() {
        struct MockRunner {
            log: Vec<String>,
            wins: Vec<ManagedWindow>,
        }
        impl ActionRunner for MockRunner {
            fn start(&mut self, argv: &[String]) -> bool {
                self.log.push(format!("start:{}", argv.join(" ")));
                true
            }
            fn call(&mut self, argv: &[String]) -> Option<String> {
                self.log.push(format!("call:{}", argv.join(" ")));
                if argv.len() >= 2 && argv[0] == "pactl" && argv[1] == "get-sink-volume" {
                    return Some("Volume: front-left: 28180 /  43% / -22.00 dB".into());
                }
                Some(String::new())
            }
            fn query(&mut self, argv: &[String]) -> Option<String> {
                self.log.push(format!("query:{}", argv.join(" ")));
                if argv.contains(&"sink-inputs".to_string()) {
                    return Some(
                        json!([{
                            "index": 42,
                            "properties": {
                                "application.name": "Google Chrome",
                                "application.process.binary": "chrome"
                            },
                            "volume": { "front-left": { "value_percent": "80%" } }
                        }])
                        .to_string(),
                    );
                }
                Some(String::new())
            }
            fn x11(&mut self, msg: &str, xid: u32, _values: &[u32]) -> bool {
                self.log.push(format!("x11:{msg}:0x{xid:x}"));
                true
            }
            fn windows(&self) -> Option<Vec<ManagedWindow>> {
                Some(self.wins.clone())
            }
            fn active_window(&self) -> Option<Option<ManagedWindow>> {
                Some(self.wins.first().cloned())
            }
        }

        let mut cat = fixture_catalog();
        let wins = vec![
            ManagedWindow {
                xid: 0x1001,
                instance: "google-chrome".into(),
                wclass: "Google-chrome".into(),
                title: "Browser".into(),
                pid: 100,
            },
            ManagedWindow {
                xid: 0x1002,
                instance: "crx_abc".into(),
                wclass: "Google-chrome".into(),
                title: "Web Notes".into(),
                pid: 101,
            },
        ];

        // "close chrome" must close 0x1001 ONLY, never the crx_abc web app!
        let mut runner = MockRunner {
            log: Vec::new(),
            wins: wins.clone(),
        };
        let p_close = parse::plan("Close Chrome", &mut cat, Some(fixed_now()), true, None);
        let mut ex = Executor::new(Some(true), None, Some(&mut runner));
        let res = ex.run(&p_close, &cat);
        assert_eq!(res["ok"], json!(true));
        assert_eq!(runner.log, vec!["x11:_NET_CLOSE_WINDOW:0x1001"]);

        // "Louder" reads 43% and sets 53%
        let mut runner2 = MockRunner {
            log: Vec::new(),
            wins,
        };
        let p_vol = parse::plan("Louder", &mut cat, Some(fixed_now()), true, None);
        let mut ex2 = Executor::new(Some(true), None, Some(&mut runner2));
        let res2 = ex2.run(&p_vol, &cat);
        assert_eq!(res2["say"], json!("Volume 53% (was 43%)"));
        assert!(runner2
            .log
            .iter()
            .any(|s| s == "call:pactl set-sink-volume @DEFAULT_SINK@ 53%"));
    }

    #[test]
    fn test_every_help_example_is_understood() {
        let mut cat = fixture_catalog();
        for &(group, examples) in parse::HELP {
            for &ex in examples {
                for alt in ex.split(" / ") {
                    if !alt.contains('<') && !alt.contains("settings") {
                        let p = parse::plan(alt, &mut cat, Some(fixed_now()), true, None);
                        assert_eq!(
                            p["ok"],
                            json!(true),
                            "cheat sheet ({group}): {alt:?} not understood -> {p}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn test_time_date_and_duration_formatting() {
        let mut cat = fixture_catalog();
        let pt = parse::plan("What time is it?", &mut cat, Some(fixed_now()), true, None);
        assert_eq!(pt["say"], json!("It's 09:05"));
        assert_eq!(pt["actions"], json!([]));

        let pd = parse::plan("What's the date?", &mut cat, Some(fixed_now()), true, None);
        assert_eq!(pd["say"], json!("Today is Tuesday, 17 November 2026"));

        assert_eq!(parse::clock_length(90), "1m30s");
        assert_eq!(parse::clock_length(4800), "1h20m");
        assert_eq!(parse::human_length(3661), "1 hour 1 minute 1 second");
    }

    #[test]
    fn test_osd_pill_states_and_truncation() {
        assert_eq!(osd::PillState::from_word("listening"), Some(osd::PillState::Listening));
        assert_eq!(osd::PillState::from_word("working"), Some(osd::PillState::Working));
        assert_eq!(osd::PillState::from_word("ok").unwrap().hide_ms(), 3000);
        assert_eq!(osd::PillState::from_word("fail").unwrap().hide_ms(), 4000);
        assert_eq!(osd::PillState::from_word("ask").unwrap().hide_ms(), 8000);
        assert_eq!(osd::PillState::from_word("hide"), None);
    }

    #[test]
    fn test_cli_readonly_flags_succeed() {
        assert_eq!(run(&["--help".into()]), 0);
        assert_eq!(run(&["--keys".into()]), 0);
        assert_eq!(run(&["--keys".into(), "--json".into()]), 0);
        assert_eq!(run(&["--keys".into(), "stray".into()]), 2);
        assert_eq!(run(&["--commands".into()]), 0);
    }

    #[test]
    fn test_unknown_and_filler_phrases_do_not_guess() {
        let mut cat = fixture_catalog();
        assert_eq!(parse::plan("", &mut cat, Some(fixed_now()), true, None)["ok"], json!(false));
        assert_eq!(parse::plan("Thank you.", &mut cat, Some(fixed_now()), true, None)["ok"], json!(false));
        let unk = parse::plan("Open frobnicator 9000", &mut cat, Some(fixed_now()), true, None);
        assert_eq!(unk["ok"], json!(false));
        assert!(unk.get("suggest").is_none());
        let no_offer = parse::plan("lose chrome", &mut cat, Some(fixed_now()), false, None);
        assert!(no_offer.get("suggest").is_none());
    }
}
