//! Drop-in Rust Search Engine & Live Indexer (`nfua-searchd-rs`) matching `nfua-search/searchd.py`.

mod calc;
mod catalog;
mod config;
mod index;
mod mounts;
mod power_cmd;
mod query;
mod server;
mod textutil;
mod tokidx;
mod usage;

use crate::config::{SearchConfig, SearchPaths};
use nfua_common_rs::cli::{self, KeySpec, KeyTable};
use serde_json::{json, Value};
use std::env;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

const HELP: &str = "\
nfua-searchd-rs: drop-in Rust search daemon and live indexer for NFUA OS.

    nfua-searchd-rs [--daemon]     run the unified search + live inotify daemon
    nfua-searchd-rs --once         run one full index pass, write status.json, and exit
    nfua-searchd-rs status         print daemon & indexer status (JSON)
    nfua-searchd-rs search TEXT    run a ranked search query (JSON)
    nfua-searchd-rs pause|resume   hold / continue background indexing
    nfua-searchd-rs rescan [PATH]  re-check indexed locations
    nfua-searchd-rs rebuild        rebuild the index from scratch
    nfua-searchd-rs reload         reload config.json and app catalog
    nfua-searchd-rs home           print top apps, recent files, and recent searches
    nfua-searchd-rs ping           check daemon health & theme fields
    nfua-searchd-rs quit           stop the running daemon
    nfua-searchd-rs --status|--get KEY|--set KEY=VAL|--keys [--json]|--quit";

fn key_table() -> KeyTable {
    let mut t = KeyTable::new();
    t.insert(
        "memory_cap",
        KeySpec::word(
            "auto",
            &["auto", "on", "off"],
            "Memory cap mode (auto / on / off)",
        ),
    );
    t.insert(
        "flyout.layout",
        KeySpec::word(
            "auto",
            &["auto", "full", "compact"],
            "Flyout layout (auto / full / compact)",
        ),
    );
    t
}

fn call_daemon(sock: &Path, req: Value, timeout: Duration) -> Option<Value> {
    let mut stream = UnixStream::connect(sock).ok()?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let mut wire = serde_json::to_string(&req).ok()?;
    wire.push('\n');
    stream.write_all(wire.as_bytes()).ok()?;

    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 65536];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                    return serde_json::from_slice(&buf[..pos]).ok();
                }
            }
            Err(_) => return None,
        }
    }
    None
}

fn run_cli(args: &[String]) -> i32 {
    let spaths = SearchPaths::resolve();
    let (req, timeout) = match args[0].as_str() {
        "status" => (json!({"op": "status", "id": 1}), Duration::from_secs(10)),
        "search" => (
            json!({"op": "search", "id": 1, "q": args[1..].join(" ")}),
            Duration::from_secs(5),
        ),
        "pause" => (
            json!({"op": "pause", "id": 1, "on": true}),
            Duration::from_secs(2),
        ),
        "resume" => (
            json!({"op": "pause", "id": 1, "on": false}),
            Duration::from_secs(2),
        ),
        "rescan" | "reindex" => {
            let p = args.get(1).map(|s| {
                std::fs::canonicalize(s)
                    .unwrap_or_else(|_| Path::new(s).to_path_buf())
                    .to_string_lossy()
                    .into_owned()
            });
            (
                json!({"op": "rescan", "id": 1, "path": p}),
                Duration::from_secs(5),
            )
        }
        "rebuild" | "reload" | "quit" | "home" | "ping" => {
            (json!({"op": args[0], "id": 1}), Duration::from_secs(5))
        }
        _ => {
            println!("{HELP}");
            return 2;
        }
    };

    match call_daemon(&spaths.socket, req, timeout) {
        Some(resp) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&resp).unwrap_or_else(|_| "{}".into())
            );
            0
        }
        None => {
            eprintln!("searchd is not running");
            1
        }
    }
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let rc = match args.first().map(String::as_str) {
        None | Some("--daemon") => server::run_daemon(),
        Some("--once") => server::run_once(),
        Some("-V" | "--version") => {
            println!("nfua-searchd-rs 0.1.0");
            0
        }
        Some("-h" | "--help") => {
            println!("{HELP}");
            0
        }
        Some("--quit") => run_cli(&["quit".to_string()]),
        Some("--status" | "--get" | "--set" | "--keys") => {
            let spaths = SearchPaths::resolve();
            let keys = key_table();
            let cfg_path = spaths.config_file.clone();
            let sock_path = spaths.socket.clone();
            let stopped_fn = || {
                let mut map = serde_json::Map::new();
                if let Some(st) = call_daemon(
                    &sock_path,
                    json!({"op": "status", "id": 1}),
                    Duration::from_secs(3),
                ) {
                    map.insert("daemon".into(), st);
                } else {
                    let cfg = SearchConfig::load(&cfg_path);
                    map.insert("memory_cap_on".into(), json!(cfg.memory_cap_on()));
                    map.insert("memory_cap_mode".into(), json!(cfg.memory_cap));
                    map.insert(
                        "memory_cap".into(),
                        cfg.cap_state.to_json(cfg.effective_watch_budget()),
                    );
                }
                map
            };
            let running_fn = || {
                call_daemon(
                    &sock_path,
                    json!({"op": "status", "id": 1}),
                    Duration::from_secs(1),
                )
                .and_then(|v| v.get("pid").and_then(|p| p.as_u64()))
                .map(|p| p as u32)
            };
            let mut stdout = io::stdout();
            let mut stderr = io::stderr();
            match cli::run_hooks(
                &args,
                "nfua-search",
                &keys,
                None,
                &spaths.config_file,
                true,
                stopped_fn,
                running_fn,
                &mut stdout,
                &mut stderr,
            ) {
                Some(code) => code,
                None => {
                    println!("{HELP}");
                    2
                }
            }
        }
        Some(a) if !a.starts_with('-') => run_cli(&args),
        _ => {
            println!("{HELP}");
            2
        }
    };
    std::process::exit(rc);
}
