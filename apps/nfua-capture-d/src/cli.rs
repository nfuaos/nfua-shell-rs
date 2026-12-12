//! `nfua-capture-ctl`'s command handling (pure parts, unit-tested): verb aliases, which commands
//! start the daemon on demand, and when a freshly started daemon has met the running games.

use std::io;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// How long an on-demand start may take before the command is given up.
pub const START_WAIT: Duration = Duration::from_millis(1500);
/// How long a freshly started daemon is given to meet the games already running.
pub const LAYERS_WAIT: Duration = Duration::from_millis(1500);
pub const POLL: Duration = Duration::from_millis(25);

/// The command line sent to the daemon, with the hotkey-friendly aliases resolved:
/// `record-toggle`, `replay-toggle`, `screenshot`, `overlay`.
pub fn command_line(args: &[String]) -> String {
    let mut v: Vec<&str> = args.iter().map(String::as_str).collect();
    match v.first().copied() {
        Some("record-toggle") => v.splice(0..1, ["record", "toggle"]).for_each(drop),
        Some("replay-toggle") => v.splice(0..1, ["replay", "toggle"]).for_each(drop),
        Some("screenshot") => v[0] = "shot",
        Some("overlay") => v[0] = "menu",
        _ => {}
    }
    v.join(" ")
}

/// Commands that act in the game start the daemon when it is not running; reading or stopping
/// commands (`status`, `stop`, `quit`, `reload`, `ping`...) never do, nor does turning off
/// something that cannot be on without a daemon.
pub fn autostarts(line: &str) -> bool {
    let mut it = line.split_whitespace();
    let verb = it.next().unwrap_or("");
    let arg = it.next().unwrap_or("");
    match verb {
        "record" | "replay" => arg != "off",
        "save" | "shot" => true,
        "menu" => matches!(arg, "" | "open" | "toggle"),
        _ => false,
    }
}

/// The connect error means "no daemon listening" (not "busy", not "denied").
pub fn daemon_absent(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ECONNREFUSED) | Some(libc::ENOENT))
}

/// From a `status` reply: has the daemon met every game it called at start (`announced`)?
pub fn layers_ready(status: &str) -> bool {
    let announced = status
        .split("\"announced\":")
        .nth(1)
        .and_then(|r| r.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or(0);
    status.matches("\"pid\":").count() >= announced
}

/// `nfua-capture-d` next to this binary, or from `PATH`.
pub fn daemon_path(own_exe: Option<&Path>) -> PathBuf {
    if let Some(dir) = own_exe.and_then(Path::parent) {
        let p = dir.join("nfua-capture-d");
        if p.is_file() {
            return p;
        }
    }
    PathBuf::from("nfua-capture-d")
}

/// Start the daemon detached: own session, no terminal, stdio closed, the caller's environment
/// (DISPLAY, the session bus, the instance tag) kept.
pub fn spawn_daemon(path: &Path) -> io::Result<Child> {
    let mut c = Command::new(path);
    c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    unsafe {
        c.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    c.spawn()
}

/// Poll `f` every [`POLL`] until it yields or `limit` passes.
pub fn poll_until<T>(limit: Duration, mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let t0 = Instant::now();
    loop {
        if let Some(v) = f() {
            return Some(v);
        }
        if t0.elapsed() >= limit {
            return None;
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(a: &[&str]) -> String {
        command_line(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn aliases_resolve_to_daemon_commands() {
        assert_eq!(line(&["record-toggle"]), "record toggle");
        assert_eq!(line(&["replay-toggle"]), "replay toggle");
        assert_eq!(line(&["screenshot"]), "shot");
        assert_eq!(line(&["overlay"]), "menu");
        assert_eq!(line(&["overlay", "open"]), "menu open");
        assert_eq!(line(&["save", "30"]), "save 30");
        assert_eq!(line(&["status"]), "status");
    }

    #[test]
    fn only_in_game_actions_start_the_daemon() {
        for l in ["record toggle", "record", "record on", "replay", "replay toggle", "replay on", "save", "save 30", "shot", "menu", "menu open", "menu toggle"] {
            assert!(autostarts(l), "{l}");
        }
        for v in [&["record-toggle"][..], &["replay-toggle"], &["screenshot"], &["overlay"]] {
            assert!(autostarts(&line(v)), "{v:?}");
        }
        for l in ["status", "stop", "quit", "reload", "ping", "", "mic toggle", "record off", "replay off", "menu close", "menu next", "menu prev", "menu activate", "bogus"] {
            assert!(!autostarts(l), "{l:?} must never start the daemon");
        }
    }

    #[test]
    fn absent_daemon_errors() {
        assert!(daemon_absent(&io::Error::from_raw_os_error(libc::ECONNREFUSED)));
        assert!(daemon_absent(&io::Error::from_raw_os_error(libc::ENOENT)));
        assert!(!daemon_absent(&io::Error::from_raw_os_error(libc::EAGAIN)), "busy: running");
        assert!(!daemon_absent(&io::Error::from_raw_os_error(libc::EACCES)));
    }

    #[test]
    fn layers_ready_counts_games_against_the_announce() {
        assert!(layers_ready(r#"{"replay":false,"announced":0,"games":[]}"#));
        assert!(!layers_ready(r#"{"replay":false,"announced":1,"games":[]}"#));
        assert!(layers_ready(r#"{"announced":1,"games":[{"pid":42,"game":"Dota 2"}]}"#));
        assert!(!layers_ready(r#"{"announced":2,"games":[{"pid":42,"game":"x"}]}"#));
        assert!(layers_ready(r#"{"games":[]}"#), "an older daemon: nothing to wait for");
    }

    #[test]
    fn daemon_is_found_next_to_ctl_first() {
        let d = std::env::temp_dir().join(format!("nfua-capctl-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let ctl = d.join("nfua-capture-ctl");
        assert_eq!(daemon_path(Some(&ctl)), PathBuf::from("nfua-capture-d"), "none beside: PATH");
        std::fs::write(d.join("nfua-capture-d"), b"").unwrap();
        assert_eq!(daemon_path(Some(&ctl)), d.join("nfua-capture-d"));
        assert_eq!(daemon_path(None), PathBuf::from("nfua-capture-d"));
        let _ = std::fs::remove_dir_all(&d);
    }
}
