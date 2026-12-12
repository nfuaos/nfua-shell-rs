//! `nfua-phonelink-rs`: Drop-in Rust Phone Link Companion (daemon + native X11 HiDPI UI).
//!
//! Matches the Python `nfua-phonelink` reference 1:1:
//! - Resident daemon (`--daemon` / `--resident`, `< 6 MB` RSS, native `zbus` D-Bus
//!   `io.github.nfuaos.PhoneLink1` + Unix IPC + local TCP/UDP LAN sync).
//! - Native X11 MIT-SHM 200% HiDPI window (default, `--standalone`, `--settings`,
//!   `--device ID`, `--page PAGE`, `--shot PATH`) + `--reply` quick-reply dialog.
//! - Full CLI/IPC contract: `--status [--json]`, `--list [--json]`, `--get`, `--set`,
//!   `--keys`, `--quit`, `--send FILE... [--to ID]`, `--ring [ID]`, `--refresh`,
//!   `--connect ADDRESS`, `--start`, `--version`.

mod client;
mod daemon;
mod icons;
mod keytext;
mod model;
mod palette;
mod tls;
mod ui;
mod window;

use std::env;
use std::path::PathBuf;
use std::time::Duration;

use nfua_common_rs::cli;
use nfua_common_rs::i18n;
use nfua_common_rs::ipc;
use serde_json::{json, Value};

use crate::client::DaemonClient;
use crate::model::{IdentityStore, COMMAND, DISPLAY_NAME, VERSION};
use crate::ui::Page;
use crate::window::{MainLaunchOpts, ReplyLaunchOpts};

fn pick_device(client: &DaemonClient, want: Option<&str>) -> Result<String, String> {
    let st = client
        .fetch_status()
        .ok_or_else(|| i18n::tr("Phone Link is not running").to_string())?;
    if let Some(w) = want {
        if let Some(d) = st.devices.iter().find(|d| d.id == w || d.name == w) {
            return Ok(d.id.clone());
        }
        return Err(format!("{}: '{w}'", i18n::tr("no device")));
    }
    let up: Vec<&model::DeviceInfo> = st
        .devices
        .iter()
        .filter(|d| d.paired && d.reachable)
        .collect();
    if up.len() == 1 {
        return Ok(up[0].id.clone());
    }
    if up.is_empty() {
        Err(i18n::tr("no connected phone").into())
    } else {
        Err(i18n::tr("several phones are connected: name one with --to").into())
    }
}

fn cmd_status(as_json: bool) -> i32 {
    let client = DaemonClient::new();
    if let Some(st) = client.fetch_status() {
        if as_json {
            let out = json!({
                "app": COMMAND,
                "name": st.pc_name,
                "display_name": DISPLAY_NAME,
                "version": VERSION,
                "running": true,
                "daemon": true,
                "id": st.device_id,
                "fingerprint": st.fingerprint,
                "devices": st.devices.iter().map(|d| d.to_json()).collect::<Vec<_>>(),
                "settings": st.settings.to_json_value(),
                "ringing": st.ringing,
                "listen_port": st.listen_port,
                "paired_count": st.devices.iter().filter(|d| d.paired).count(),
                "notifications_relayed": st.notifications_relayed,
                "clipboard_synced": st.clipboard_synced,
                "read_only": model::safety_gate().is_some(),
            });
            println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
        } else {
            println!("{} {VERSION} ({})", i18n::tr(DISPLAY_NAME), i18n::tr("Running"));
            println!("{}: {} ({})", i18n::tr("This PC"), st.pc_name, st.device_id);
            for d in st.sorted_devices() {
                let conn = if d.reachable {
                    format!(", {}", i18n::tr("Connected"))
                } else {
                    String::new()
                };
                let p = if d.paired {
                    i18n::tr("Paired")
                } else {
                    i18n::tr("Not paired")
                };
                println!("  {}  {}{conn}", d.name, p);
            }
            if let Some(why) = model::safety_gate() {
                println!("{why}");
            }
        }
        return 0;
    }

    let store = IdentityStore::load(model::config_dir(), false);
    let devs: Vec<Value> = store
        .as_ref()
        .map(|s| {
            let mut v: Vec<&model::DeviceInfo> = s.paired_devices.values().collect();
            v.sort_by(|a, b| a.id.cmp(&b.id));
            v.into_iter().map(|d| d.to_json()).collect()
        })
        .unwrap_or_default();
    let ident = store.as_ref().map(|s| {
        json!({
            "id": s.device_id,
            "name": s.name,
            "fingerprint": s.fingerprint,
        })
    });
    if as_json {
        let out = json!({
            "app": COMMAND,
            "name": DISPLAY_NAME,
            "version": VERSION,
            "running": false,
            "pid": Value::Null,
            "identity": ident,
            "daemon": false,
            "devices": devs,
            "read_only": model::safety_gate().is_some(),
            "folder": model::config_dir(),
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    } else {
        println!("{}", i18n::tr("Phone Link is not running"));
        if let Some(s) = &store {
            println!("{}: {} ({})", i18n::tr("This PC"), s.name, s.device_id);
            for d in s.paired_devices.values() {
                println!("  {}  {}", d.name, i18n::tr("Paired"));
            }
        } else {
            println!("{}: —", i18n::tr("This PC"));
        }
        if let Some(why) = model::safety_gate() {
            println!("{why}");
        }
    }
    0
}

fn cmd_list(as_json: bool) -> i32 {
    let store = IdentityStore::load(model::config_dir(), false);
    let mut list: Vec<model::DeviceInfo> = store
        .map(|s| s.paired_devices.into_values().collect())
        .unwrap_or_default();
    list.sort_by(|a, b| a.id.cmp(&b.id));
    if as_json {
        let out = json!({
            "devices": list.iter().map(|d| d.to_json()).collect::<Vec<_>>()
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    } else if list.is_empty() {
        println!("{}.", i18n::tr("No paired devices"));
    } else {
        for d in list {
            println!("{}  {}  ({})", d.id, d.name, d.device_type);
        }
    }
    0
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    i18n::reload_active_locale();
    ui::_touch_model();
    let raw_args: Vec<String> = env::args().skip(1).collect();
    let as_json = raw_args.iter().any(|a| a == "--json");
    let args: Vec<String> = raw_args.iter().filter(|a| *a != "--json").cloned().collect();

    if args.iter().any(|a| a == "--version") {
        println!("{COMMAND} {VERSION}");
        std::process::exit(0);
    }

    if args.iter().any(|a| a == "--daemon" || a == "--resident") {
        if args.iter().any(|a| a == "--if-paired")
            && model::paired_count_on_disk(&model::config_dir()) == Some(0)
        {
            std::process::exit(0);
        }
        std::process::exit(daemon::run_daemon());
    }

    if args.iter().any(|a| a == "--status") {
        std::process::exit(cmd_status(as_json));
    }

    if args.iter().any(|a| a == "--list") {
        std::process::exit(cmd_list(as_json));
    }

    let sock = model::daemon_socket_path();
    let keys = model::key_table();

    if args.iter().any(|a| a == "--get" || a == "--set" || a == "--keys") {
        if let Some(rc) = cli::try_offline_hooks(&raw_args, &sock, &model::config_path(), &keys) {
            std::process::exit(rc);
        }
    }

    if args.iter().any(|a| a == "--quit") {
        let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(2));
        let _ = ipc::ask(&model::ui_socket_path(), "QUIT", Duration::from_secs(2));
        std::process::exit(0);
    }

    if args.iter().any(|a| a == "--restart") {
        if let Some(why) = model::safety_gate() {
            eprintln!("{COMMAND}: {why}");
            std::process::exit(1);
        }
        let _ = ipc::ask(&sock, "QUIT", Duration::from_secs(2));
        let _ = ipc::ask(&model::ui_socket_path(), "QUIT", Duration::from_secs(2));
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if matches!(
                ipc::ask(&sock, "PING", Duration::from_millis(120)),
                ipc::AskResult::NoServer
            ) {
                break;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        let client = DaemonClient::new();
        match client.start_local_daemon() {
            Ok(()) => {
                println!("{COMMAND}: restarted");
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("{COMMAND}: restart failed: {e}");
                std::process::exit(1);
            }
        }
    }

    if args.iter().any(|a| a == "--start") {
        if model::paired_count_on_disk(&model::config_dir()) == Some(0) {
            println!("{COMMAND}: no paired phone, nothing to start (opening {DISPLAY_NAME} starts it for pairing)");
            std::process::exit(0);
        }
        if let Some(why) = model::safety_gate() {
            eprintln!("{COMMAND}: {why}");
            std::process::exit(1);
        }
        let client = DaemonClient::new();
        if client.fetch_status().is_some() {
            std::process::exit(0);
        }
        match client.start_local_daemon() {
            Ok(()) => std::process::exit(0),
            Err(e) => {
                eprintln!("{COMMAND}: {e}");
                std::process::exit(1);
            }
        }
    }

    // Action CLI commands (--send, --ring, --refresh, --connect)
    if let Some(first) = args.first().map(String::as_str) {
        if matches!(first, "--send" | "--ring" | "--refresh" | "--connect") {
            if let Some(why) = model::safety_gate() {
                eprintln!("{COMMAND}: {why}");
                std::process::exit(1);
            }
            let client = DaemonClient::new();
            let res: Result<(), String> = match first {
                "--send" => {
                    let mut to: Option<String> = None;
                    let mut files: Vec<String> = Vec::new();
                    let mut i = 1;
                    while i < args.len() {
                        if args[i] == "--to" && i + 1 < args.len() {
                            to = Some(args[i + 1].clone());
                            i += 2;
                        } else {
                            files.push(args[i].clone());
                            i += 1;
                        }
                    }
                    if files.is_empty() {
                        Err("no files".into())
                    } else {
                        pick_device(&client, to.as_deref()).and_then(|dev| {
                            let n = client.send_files(&dev, &files)?;
                            println!("Sending {n} file(s).");
                            Ok(())
                        })
                    }
                }
                "--ring" => {
                    let want = args.get(1).map(String::as_str);
                    pick_device(&client, want).and_then(|dev| client.ring(&dev))
                }
                "--refresh" => client.refresh().map(|_| ()),
                "--connect" => {
                    if let Some(addr) = args.get(1) {
                        client.add_address(addr).map(|_| {
                            println!("Told {addr} that this PC is here.");
                        })
                    } else {
                        Err("missing address".into())
                    }
                }
                _ => Ok(()),
            };
            match res {
                Ok(()) => std::process::exit(0),
                Err(e) => {
                    eprintln!("{COMMAND}: {e}");
                    std::process::exit(1);
                }
            }
        }
    }

    // Reply box mode (--reply DEVICE --reply-id ID [--app A] [--title T] [--text X] [--draft D] [--shot P])
    if args.first().map(String::as_str) == Some("--reply") {
        let mut device = String::new();
        let mut reply_id = String::new();
        let mut app = String::new();
        let mut title = String::new();
        let mut text = String::new();
        let mut initial_draft = String::new();
        let mut shot_path = None;
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--reply" if i + 1 < args.len() => {
                    device = args[i + 1].clone();
                    i += 2;
                }
                "--reply-id" if i + 1 < args.len() => {
                    reply_id = args[i + 1].clone();
                    i += 2;
                }
                "--app" if i + 1 < args.len() => {
                    app = args[i + 1].clone();
                    i += 2;
                }
                "--title" if i + 1 < args.len() => {
                    title = args[i + 1].clone();
                    i += 2;
                }
                "--text" if i + 1 < args.len() => {
                    text = args[i + 1].clone();
                    i += 2;
                }
                "--draft" if i + 1 < args.len() => {
                    initial_draft = args[i + 1].clone();
                    i += 2;
                }
                "--shot" if i + 1 < args.len() => {
                    shot_path = Some(PathBuf::from(&args[i + 1]));
                    i += 2;
                }
                _ => i += 1,
            }
        }
        // App / sender / text normally arrive in the environment (see `reply_launch_parts`);
        // the flags stay accepted for manual use.
        for (val, key) in [
            (&mut app, model::REPLY_ENV_APP),
            (&mut title, model::REPLY_ENV_TITLE),
            (&mut text, model::REPLY_ENV_TEXT),
        ] {
            if let Some(v) = model::take_reply_env(key) {
                if val.is_empty() {
                    *val = v;
                }
            }
        }
        if device.is_empty() || reply_id.is_empty() {
            eprintln!("Usage: {COMMAND} --reply DEVICE --reply-id ID [--app A] [--title T] [--text X]");
            std::process::exit(2);
        }
        std::process::exit(window::run_reply_window(ReplyLaunchOpts {
            device,
            reply_id,
            app,
            title,
            text,
            initial_draft,
            shot_path,
        }));
    }

    // Default: Main native X11 Phone Link GUI window!
    let mut standalone = false;
    let mut initial_page = None;
    let mut initial_device = None;
    let mut shot_path = None;
    let mut start_on_open = true;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--standalone" => {
                standalone = true;
                i += 1;
            }
            "--settings" => {
                initial_page = Some(Page::Settings);
                i += 1;
            }
            "--no-autostart" => {
                start_on_open = false;
                i += 1;
            }
            "--page" if i + 1 < args.len() => {
                initial_page = Page::from_str_opt(&args[i + 1]);
                i += 2;
            }
            "--device" if i + 1 < args.len() => {
                initial_device = Some(args[i + 1].clone());
                i += 2;
            }
            "--shot" if i + 1 < args.len() => {
                shot_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            _ => i += 1,
        }
    }

    std::process::exit(window::run_main_window(MainLaunchOpts {
        standalone,
        initial_page,
        initial_device,
        shot_path,
        start_on_open,
    }));
}
