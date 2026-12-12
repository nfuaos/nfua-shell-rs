//! `nfua-capture-ctl`: talk to `nfua-capture-d` (hotkeys, scripts, settings).
//!
//! `nfua-capture-ctl menu | menu open|close|next|prev|activate | replay on|off|toggle |
//!  record on|off|toggle | save [secs] | shot | mic toggle|mute|unmute | status | reload | ping`
//! Aliases: `record-toggle`, `replay-toggle`, `screenshot`, `overlay`.
//!
//! An in-game action (record, replay, save, shot, menu) starts the daemon when it is not running;
//! `status` and the other reading or stopping commands never do.

use std::os::fd::OwnedFd;

use nfua_capture::cli;
use nfua_capture_proto::msg::Msg;
use nfua_capture_proto::sock;

/// One request, one reply (bounded wait).
fn ask(s: &OwnedFd, line: &str) -> Option<String> {
    let tv = libc::timeval { tv_sec: 5, tv_usec: 0 };
    unsafe {
        libc::setsockopt(
            std::os::fd::AsRawFd::as_raw_fd(s),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            &tv as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
    }
    sock::send_msg(s, &Msg::Command(line.into()), &[]).ok()?;
    match sock::recv_msg(s) {
        Ok(Some((Msg::Reply(r), _))) => Some(r),
        _ => None,
    }
}

/// Start the daemon and wait for it to listen, then (briefly) for the games already running to
/// connect to it, so the command finds them.
fn start_daemon(name: &[u8]) -> Option<OwnedFd> {
    let path = cli::daemon_path(std::env::current_exe().ok().as_deref());
    let mut child = match cli::spawn_daemon(&path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nfua-capture-ctl: cannot start {} ({e})", path.display());
            return None;
        }
    };
    let up = cli::poll_until(cli::START_WAIT, || {
        if let Ok(s) = sock::connect(name, false) {
            return Some(Some(s));
        }
        // Exited already (another one won the race, or it failed): stop waiting for it.
        match child.try_wait() {
            Ok(Some(_)) => Some(None),
            _ => None,
        }
    })
    .flatten()
    .or_else(|| sock::connect(name, false).ok());
    let Some(probe) = up else {
        eprintln!("nfua-capture-ctl: nfua-capture-d did not start");
        return None;
    };
    drop(probe);
    cli::poll_until(cli::LAYERS_WAIT, || {
        let s = sock::connect(name, false).ok()?;
        ask(&s, "status").filter(|r| cli::layers_ready(r))
    });
    sock::connect(name, false).ok()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args[0] == "--help" || args[0] == "-h" {
        eprintln!("usage: nfua-capture-ctl menu|replay|record|save [secs]|shot|mic|status|reload|ping [arg]");
        std::process::exit(2);
    }
    let line = cli::command_line(&args);
    let name = sock::abstract_name(unsafe { libc::geteuid() });
    let s = match sock::connect(&name, false) {
        Ok(s) => s,
        Err(e) if cli::autostarts(&line) && cli::daemon_absent(&e) => match start_daemon(&name) {
            Some(s) => s,
            None => std::process::exit(3),
        },
        Err(_) => {
            eprintln!("nfua-capture-ctl: nfua-capture-d is not running");
            std::process::exit(3);
        }
    };
    match ask(&s, &line) {
        Some(r) => {
            let ok = r.starts_with("OK");
            println!("{}", r.trim_start_matches("OK ").trim_start_matches("ERR "));
            std::process::exit(if ok { 0 } else { 1 });
        }
        None => {
            eprintln!("nfua-capture-ctl: no reply");
            std::process::exit(1);
        }
    }
}
