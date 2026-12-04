//! NFUA OS System Restore (`nfua-restore-rs`) — 1:1 native Rust rewrite of `nfua-restore`.

mod cli;
mod config;
mod data;
mod dbus_client;
mod icons;
mod names;
mod typing;
mod ui;
mod widgets;

use std::env;
use std::process;

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

fn __nfua_orig_main() {
    let argv: Vec<String> = env::args().skip(1).collect();
    let parsed = match cli::parse(&argv) {
        Ok(p) => p,
        Err(rc) => {
            eprintln!("{}", cli::USAGE);
            process::exit(rc);
        }
    };
    if let Some(rc) = cli::run_cli(&parsed) {
        process::exit(rc);
    }
    let rc = ui::run_gui(&parsed);
    process::exit(rc);
}
