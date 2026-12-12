//! NFUA Startup (`nfua-startup-rs`) — 1:1 native Rust drop-in replacement for `nfua-startup`.

mod catalog;
mod cli;
mod engine;
mod i18n;
mod inifile;
mod keytext;
mod profiles;
mod sysunits;
mod ui;

use std::env;
use std::process::ExitCode;

pub fn __nfua_applet_main() -> std::process::ExitCode {
    std::process::Termination::report(__nfua_orig_main())
}

fn __nfua_orig_main() -> ExitCode  {
    i18n::reload();
    let args: Vec<String> = env::args().skip(1).collect();
    match cli::dispatch(&args) {
        cli::CliAction::Exit(code) => ExitCode::from(code.clamp(0, 255) as u8),
        cli::CliAction::LaunchGui => match ui::run_gui() {
            Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
            Err(err) => {
                eprintln!("nfua-startup: {err}");
                ExitCode::from(1)
            }
        },
    }
}
