//! `nfua-splash [--once] [--no-clear] [--scale N] [--quiet] [fbN | /dev/fbN]`
//!
//! Paints the NFUA OS boot emblem on a framebuffer device once and exits; the pixels stay.
//! Default device: `/dev/fb0`. Exit status 0 = painted, 1 = could not paint, 2 = bad arguments.

use nfua_splash::{device_path, paint_device, Options};
use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "usage: nfua-splash [--once] [--no-clear] [--scale N] [--quiet] [fbN | /dev/fbN]";

fn main() -> ExitCode {
    let mut opts = Options::default();
    let mut quiet = false;
    let mut dev: Option<PathBuf> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            // one-shot is the only mode; the flag is accepted so callers can say so explicitly
            "--once" => {}
            "--no-clear" => opts.clear = false,
            "--quiet" | "-q" => quiet = true,
            "--scale" => match args.next().and_then(|s| s.parse::<u32>().ok()).filter(|s| (1..=8).contains(s)) {
                Some(s) => opts.scale = Some(s),
                None => {
                    eprintln!("nfua-splash: --scale takes 1 to 8\n{USAGE}");
                    return ExitCode::from(2);
                }
            },
            "-h" | "--help" => {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            other if dev.is_none() && !other.starts_with('-') => match device_path(other) {
                Some(p) => dev = Some(p),
                None => {
                    eprintln!("nfua-splash: not a framebuffer device: {other}\n{USAGE}");
                    return ExitCode::from(2);
                }
            },
            other => {
                eprintln!("nfua-splash: unknown argument {other}\n{USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    let dev = dev.unwrap_or_else(|| PathBuf::from("/dev/fb0"));
    match paint_device(&dev, &opts) {
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => {
            if !quiet {
                eprintln!("nfua-splash: {}: {e}", dev.display());
            }
            ExitCode::from(1)
        }
    }
}
