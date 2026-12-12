//! `nfua-edge-grab-rs`: NFUA OS Edge Resize Zone & Window Snapping Daemon.
//!
//! Drop-in 1:1 native Rust rewrite of `nfua-edge-grab` (`edge-grab.c`):
//! - Invisible HiDPI outer resize grab zone + inner title-bar top resize band
//! - Desktop-themed HiDPI resize Xcursors via `nfua_common_rs::xcursor::CursorManager`
//! - Vertical maximize on top/bottom edge drag with SHM-backed `#9ec9f0` preview outline
//!   and double-click top/bottom edge toggle
//! - Snap Assist reporting to `nfua-alttab` Unix socket with multi-monitor RandR 1.5 workareas
//! - Compositor-switch visible-size preservation (v8) & `_GTK_FRAME_EXTENTS` stripping (v9)
//! - Perf P0-2 fullscreen / monitor-covering gate (0 wakeups during gaming) & `resizable()` LRU cache
//! - Event-driven zero-idle-wakeup X11 caches & `xwait.h` display startup resilience

mod daemon;
mod geometry;
mod preview;
mod scale;
mod settings;
mod snap;
mod xwait;

use std::env;
use std::process;

fn print_help() {
    println!(
        "nfua-edge-grab-rs {} — Window edge resize and snapping daemon\n\
         \n\
         USAGE:\n\
           nfua-edge-grab-rs [OPTIONS]\n\
         \n\
         OPTIONS:\n\
           (default) / --standalone / --daemon  Run the X11 edge-grab daemon in foreground\n\
           --status                             Print JSON status for the current DISPLAY\n\
           --keys                               Print supported settings keys as JSON\n\
           --get <KEY>                          Read setting value as JSON\n\
           --set <KEY> <BOOL>                   Update setting atomically in settings.json\n\
           -V, --version                        Print version\n\
           -h, --help                           Print this help\n",
        env!("CARGO_PKG_VERSION")
    );
}

pub fn __nfua_applet_main() -> std::process::ExitCode {
    __nfua_orig_main();
    std::process::ExitCode::SUCCESS
}

fn __nfua_orig_main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args[0] == "--standalone" || args[0] == "--daemon" {
        let code = daemon::run_daemon();
        process::exit(code);
    }

    match args[0].as_str() {
        "-h" | "--help" => {
            print_help();
            process::exit(0);
        }
        "-V" | "--version" => {
            println!("nfua-edge-grab-rs {}", env!("CARGO_PKG_VERSION"));
            process::exit(0);
        }
        "--status" => {
            let st = settings::build_status_json();
            println!("{st}");
            process::exit(0);
        }
        "--keys" => {
            let keys = serde_json::json!(settings::ALL_KEYS);
            println!("{keys}");
            process::exit(0);
        }
        "--get" => {
            let Some(key) = args.get(1) else {
                eprintln!("edge-grab: --get requires a key");
                process::exit(2);
            };
            match settings::get_key(key) {
                Some(v) => {
                    println!("{v}");
                    process::exit(0);
                }
                None => {
                    eprintln!("edge-grab: unknown key: {key}");
                    process::exit(2);
                }
            }
        }
        "--set" => {
            let (Some(key), Some(val)) = (args.get(1), args.get(2)) else {
                eprintln!("edge-grab: --set requires <key> <value>");
                process::exit(2);
            };
            match settings::set_key(key, val) {
                Ok(v) => {
                    println!("{v}");
                    process::exit(0);
                }
                Err(e) => {
                    eprintln!("edge-grab: {e}");
                    process::exit(2);
                }
            }
        }
        other => {
            eprintln!("edge-grab: unknown option: {other}");
            print_help();
            process::exit(2);
        }
    }
}
