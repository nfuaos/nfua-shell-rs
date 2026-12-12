//! Single-instance bookkeeping for the Start menu daemon: who owns the IPC socket, whether
//! that owner is still usable, and retiring one left behind by an earlier X server.
//!
//! The classic failure: a session ends abnormally (display manager restart, Xorg death) while
//! a Start menu daemon is running. If that daemon survives, it keeps the instance lock and the
//! `nfua-startmenu_<display>.0.sock` path, so Win and the Start button in the next session talk
//! to a process that can never draw anything. A fresh client must notice and take over.

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nfua_common_rs::ipc::{self, AskResult};
use nfua_common_rs::paths;

/// Lock held, nothing listening on the socket: give a starting instance this long to bind.
const SILENT_OWNER_MIN_AGE_SECS: f64 = 3.0;
/// Lock held, socket accepts but never answers: give a slow first catalog load this long.
const WEDGED_OWNER_MIN_AGE_SECS: f64 = 10.0;

/// `(st_dev, st_ino)` of the socket inode this process bound, so shutdown only unlinks
/// the path while it still names our socket (never a successor's).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SocketIdentity {
    dev: u64,
    ino: u64,
}

impl SocketIdentity {
    pub(crate) fn of(path: &Path) -> Option<Self> {
        let m = fs::symlink_metadata(path).ok()?;
        Some(Self {
            dev: m.dev(),
            ino: m.ino(),
        })
    }

    /// True while `path` still names the socket inode recorded in `self`.
    pub(crate) fn still_owns(&self, path: &Path) -> bool {
        Self::of(path) == Some(*self)
    }
}

/// What a client learned by talking to the current socket owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Probe {
    /// Not asked yet (pre-flight check, no IPC round trip).
    Skipped,
    /// Answered the expected reply.
    Answered,
    /// Answered, but with an error or an unexpected reply.
    BadReply,
    /// Accepted the connection, then stayed silent until the timeout.
    Silent,
    /// Nothing listening on the socket path.
    NoListener,
}

impl Probe {
    pub(crate) fn from_ask(r: &AskResult, expected: &str) -> Self {
        match r {
            AskResult::Reply(s) if s.trim() == expected => Self::Answered,
            AskResult::Reply(_) => Self::BadReply,
            AskResult::NoReply => Self::Silent,
            AskResult::NoServer => Self::NoListener,
        }
    }
}

/// Facts about the process holding the instance lock. Start times are kernel boot-relative
/// clock ticks (`/proc/<pid>/stat` field 22): monotonic, so wall-clock jumps (NTP, an RTC in
/// local time) can't make a healthy owner look older than its X server.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct OwnerFacts {
    /// When the owner process started; `None` once it is gone.
    pub started_ticks: Option<u64>,
    /// When the X server our `$DISPLAY` points at started, if it is local and visible.
    pub x_server_started_ticks: Option<u64>,
    /// How long the owner has been running.
    pub age_secs: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Leave it alone: it is (or may still become) a working Start menu.
    Keep,
    /// Retire it: it can't serve this X server.
    Stale(&'static str),
}

/// Decide whether the lock owner is unusable. Pure, so the policy is unit-tested directly.
pub(crate) fn judge_owner(facts: OwnerFacts, probe: Probe) -> Verdict {
    let Some(started) = facts.started_ticks else {
        // Owner already gone (or unreadable): nothing to retire.
        return Verdict::Keep;
    };
    // A working daemon connects to its X server at startup, so it can't predate it.
    if facts.x_server_started_ticks.is_some_and(|x| started < x) {
        return Verdict::Stale("started before the current X server");
    }
    let age = facts.age_secs;
    match probe {
        Probe::Skipped | Probe::Answered => Verdict::Keep,
        Probe::NoListener if age >= SILENT_OWNER_MIN_AGE_SECS => {
            Verdict::Stale("holds the lock but is not listening")
        }
        Probe::Silent | Probe::BadReply if age >= WEDGED_OWNER_MIN_AGE_SECS => {
            Verdict::Stale("not answering")
        }
        _ => Verdict::Keep,
    }
}

/// `/tmp/.X<n>-lock` for a local `$DISPLAY` (`:0`, `:0.0`, `unix:0`); `None` for TCP.
/// The X server writes its PID there.
pub(crate) fn x_server_lock_path(display: &str) -> Option<PathBuf> {
    let (host, rest) = display.rsplit_once(':')?;
    if !(host.is_empty() || host == "unix") {
        return None;
    }
    let num = rest.split('.').next()?;
    if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(PathBuf::from(format!("/tmp/.X{num}-lock")))
}

/// PID from the text of an X server lock file (`"      1216\n"`).
pub(crate) fn parse_x_lock_pid(raw: &str) -> Option<u32> {
    raw.trim().parse().ok().filter(|&p| p > 0)
}

fn x_server_started_ticks(display: &str) -> Option<u64> {
    let raw = fs::read_to_string(x_server_lock_path(display)?).ok()?;
    process_start_ticks(parse_x_lock_pid(&raw)?)
}

fn clock_ticks_per_sec() -> f64 {
    // SAFETY: sysconf has no preconditions.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if hz > 0 {
        hz as f64
    } else {
        100.0
    }
}

/// Seconds since boot (first field of `/proc/uptime`), same basis as the start ticks.
fn uptime_secs() -> Option<f64> {
    fs::read_to_string("/proc/uptime")
        .ok()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// `starttime` (field 22) from the text of `/proc/<pid>/stat`; the command name may hold
/// spaces and parentheses, so fields are counted after the last `)`.
pub(crate) fn parse_stat_start_ticks(stat: &str) -> Option<u64> {
    let after = &stat[stat.rfind(')')? + 1..];
    // after ")" the fields start at #3 (state); starttime is #22 -> index 19.
    after.split_whitespace().nth(19)?.parse().ok()
}

fn process_stat(pid: u32) -> Option<String> {
    fs::read_to_string(format!("/proc/{pid}/stat")).ok()
}

/// Boot-relative start of `pid` in clock ticks, or `None` if it no longer exists.
pub(crate) fn process_start_ticks(pid: u32) -> Option<u64> {
    let stat = process_stat(pid)?;
    if is_zombie_stat(&stat) {
        return None;
    }
    parse_stat_start_ticks(&stat)
}

fn is_zombie_stat(stat: &str) -> bool {
    stat.rfind(')')
        .and_then(|i| stat[i + 1..].split_whitespace().next())
        .is_some_and(|s| s == "Z" || s == "X")
}

fn process_alive(pid: u32) -> bool {
    process_stat(pid).is_some_and(|s| !is_zombie_stat(&s))
}

/// True for a Start menu process of ours: same user, and its name or `argv[0]` is the
/// Start menu (standalone binary or the `nfua-shell-bin` applet).
pub(crate) fn is_start_menu_process(pid: u32) -> bool {
    if pid == 0 || pid == std::process::id() {
        return false;
    }
    let Ok(meta) = fs::metadata(format!("/proc/{pid}")) else {
        return false;
    };
    if meta.uid() != paths::effective_uid() {
        return false;
    }
    let comm = fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
    if comm.trim_end().starts_with("nfua-startmenu") {
        return true;
    }
    let cmdline = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let argv0 = cmdline.split(|&b| b == 0).next().unwrap_or_default();
    let base = argv0.rsplit(|&b| b == b'/').next().unwrap_or_default();
    base.starts_with(b"nfua-startmenu")
}

fn wait_gone(pid: u32, within: Duration) -> bool {
    let end = Instant::now() + within;
    loop {
        if !process_alive(pid) {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Stop the stale owner `pid` by PID: a polite `q` over IPC, then SIGTERM, then SIGKILL.
/// Returns true once it is gone.
fn retire(sock: &Path, pid: u32, why: &str) -> bool {
    eprintln!(
        "nfua-startmenu: retiring stale instance {pid} ({why}) on {}",
        sock.display()
    );
    let _ = ipc::ask(sock, "q", Duration::from_millis(300));
    if wait_gone(pid, Duration::from_millis(500)) {
        return true;
    }
    for sig in [libc::SIGTERM, libc::SIGKILL] {
        // Re-check identity right before each signal so a recycled PID is never hit.
        if !process_alive(pid) {
            return true;
        }
        if !is_start_menu_process(pid) {
            return !process_alive(pid);
        }
        // SAFETY: plain kill(2) on a verified PID of our own user.
        unsafe {
            libc::kill(pid as libc::pid_t, sig);
        }
        if wait_gone(pid, Duration::from_millis(1500)) {
            return true;
        }
    }
    false
}

/// Remove a socket file nobody listens on any more (the dead owner never unlinked it).
fn unlink_dead_socket(sock: &Path) {
    let Ok(meta) = fs::symlink_metadata(sock) else {
        return;
    };
    use std::os::unix::fs::FileTypeExt;
    if !meta.file_type().is_socket() || meta.uid() != paths::effective_uid() {
        return;
    }
    if std::os::unix::net::UnixStream::connect(sock)
        .err()
        .is_some_and(|e| e.kind() == io::ErrorKind::ConnectionRefused)
    {
        let _ = fs::remove_file(sock);
    }
}

/// Check the lock owner against `probe` and the current X server; retire it when it is
/// stale. Returns true when an owner was retired (the caller can now take over).
pub(crate) fn retire_stale_owner(sock: &Path, lock_path: &Path, probe: Probe) -> bool {
    let Some(pid) = ipc::lock_pid_at(lock_path) else {
        return false;
    };
    if pid == 0 || !is_start_menu_process(pid) {
        return false;
    }
    let display = std::env::var("DISPLAY").unwrap_or_default();
    let started_ticks = process_start_ticks(pid);
    let age_secs = match (started_ticks, uptime_secs()) {
        (Some(t), Some(up)) => (up - t as f64 / clock_ticks_per_sec()).max(0.0),
        _ => 0.0,
    };
    let facts = OwnerFacts {
        started_ticks,
        x_server_started_ticks: x_server_started_ticks(&display),
        age_secs,
    };
    match judge_owner(facts, probe) {
        Verdict::Keep => false,
        Verdict::Stale(why) => {
            let gone = retire(sock, pid, why);
            if gone {
                unlink_dead_socket(sock);
            }
            gone
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(started: Option<u64>, x: Option<u64>, age_secs: f64) -> OwnerFacts {
        OwnerFacts {
            started_ticks: started,
            x_server_started_ticks: x,
            age_secs,
        }
    }

    #[test]
    fn owner_from_an_earlier_x_server_is_stale_even_when_it_answers() {
        // Old daemon started at tick 10_000 (first login), X server restarted at 500_000.
        let f = facts(Some(10_000), Some(500_000), 4_900.0);
        for p in [
            Probe::Skipped,
            Probe::Answered,
            Probe::BadReply,
            Probe::Silent,
            Probe::NoListener,
        ] {
            assert!(matches!(judge_owner(f, p), Verdict::Stale(_)), "{p:?}");
        }
    }

    #[test]
    fn owner_started_after_its_x_server_is_kept_when_healthy() {
        let f = facts(Some(100_300), Some(100_000), 60.0);
        assert_eq!(judge_owner(f, Probe::Answered), Verdict::Keep);
        assert_eq!(judge_owner(f, Probe::Skipped), Verdict::Keep);
        // Same tick (10 ms granularity) is not "before".
        let f = facts(Some(100_000), Some(100_000), 60.0);
        assert_eq!(judge_owner(f, Probe::Answered), Verdict::Keep);
    }

    #[test]
    fn unresponsive_owner_is_stale_only_after_its_grace_period() {
        let (t, x) = (Some(2_000), Some(1_000));
        // Lock held, nothing listening: a starter may be between lock and bind.
        assert_eq!(
            judge_owner(facts(t, x, 1.0), Probe::NoListener),
            Verdict::Keep
        );
        assert!(matches!(
            judge_owner(facts(t, x, 4.0), Probe::NoListener),
            Verdict::Stale(_)
        ));
        // Accepts but never answers: a slow first catalog load gets longer.
        assert_eq!(judge_owner(facts(t, x, 5.0), Probe::Silent), Verdict::Keep);
        assert!(matches!(
            judge_owner(facts(t, x, 11.0), Probe::Silent),
            Verdict::Stale(_)
        ));
        assert!(matches!(
            judge_owner(facts(t, x, 11.0), Probe::BadReply),
            Verdict::Stale(_)
        ));
        // Unknown X server (TCP display / no lock file): only liveness decides.
        assert_eq!(
            judge_owner(facts(t, None, 9_999.0), Probe::Answered),
            Verdict::Keep
        );
        assert!(matches!(
            judge_owner(facts(t, None, 9_999.0), Probe::Silent),
            Verdict::Stale(_)
        ));
    }

    #[test]
    fn vanished_owner_is_never_signalled() {
        assert_eq!(
            judge_owner(facts(None, Some(5_000), 600.0), Probe::Silent),
            Verdict::Keep
        );
    }

    #[test]
    fn probe_maps_ask_results() {
        assert_eq!(
            Probe::from_ask(&AskResult::Reply("OK".into()), "OK"),
            Probe::Answered
        );
        assert_eq!(
            Probe::from_ask(&AskResult::Reply("ERR x".into()), "OK"),
            Probe::BadReply
        );
        assert_eq!(Probe::from_ask(&AskResult::NoReply, "OK"), Probe::Silent);
        assert_eq!(
            Probe::from_ask(&AskResult::NoServer, "OK"),
            Probe::NoListener
        );
    }

    #[test]
    fn x_lock_path_for_local_displays_only() {
        assert_eq!(
            x_server_lock_path(":0"),
            Some(PathBuf::from("/tmp/.X0-lock"))
        );
        assert_eq!(
            x_server_lock_path(":134.0"),
            Some(PathBuf::from("/tmp/.X134-lock"))
        );
        assert_eq!(
            x_server_lock_path("unix:1"),
            Some(PathBuf::from("/tmp/.X1-lock"))
        );
        assert_eq!(x_server_lock_path("localhost:10.0"), None);
        assert_eq!(x_server_lock_path(""), None);
        assert_eq!(x_server_lock_path(":x"), None);
        assert_eq!(parse_x_lock_pid("      1216\n"), Some(1216));
        assert_eq!(parse_x_lock_pid("0\n"), None);
        assert_eq!(parse_x_lock_pid("junk"), None);
    }

    #[test]
    fn proc_stat_parsing_handles_odd_command_names() {
        let stat = "4242 (nfua (start) menu) S 1 4242 4242 0 -1 4194560 100 0 0 0 5 3 0 0 20 0 3 0 987654 1000 10";
        assert_eq!(parse_stat_start_ticks(stat), Some(987654));
        assert!(!is_zombie_stat(stat));
        assert!(is_zombie_stat(
            "7 (x) Z 1 7 7 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 5 0 0"
        ));
    }

    #[test]
    fn own_process_start_ticks_are_sane() {
        let me = std::process::id();
        let mine = process_start_ticks(me).expect("own start ticks");
        let parent = process_start_ticks(std::os::unix::process::parent_id()).unwrap_or(0);
        assert!(mine >= parent, "a child can't start before its parent");
        let up = uptime_secs().expect("uptime");
        assert!(mine as f64 / clock_ticks_per_sec() <= up + 1.0);
        // This test binary is not a Start menu, and never counts itself.
        assert!(!is_start_menu_process(me));
    }

    #[test]
    fn socket_identity_tracks_the_inode_not_the_path() {
        let dir = std::env::temp_dir().join(format!("nfua-sm-sockid-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("s.sock");
        let l1 = std::os::unix::net::UnixListener::bind(&p).unwrap();
        let id = SocketIdentity::of(&p).unwrap();
        assert!(id.still_owns(&p));
        // A successor replaced the path: we no longer own it.
        fs::remove_file(&p).unwrap();
        let _l2 = std::os::unix::net::UnixListener::bind(&p).unwrap();
        assert!(!id.still_owns(&p));
        drop(l1);
        fs::remove_file(&p).unwrap();
        assert!(!id.still_owns(&p));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dead_socket_file_is_unlinked_live_one_is_kept() {
        let dir = std::env::temp_dir().join(format!("nfua-sm-deadsock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let live = dir.join("live.sock");
        let _l = std::os::unix::net::UnixListener::bind(&live).unwrap();
        unlink_dead_socket(&live);
        assert!(live.exists());
        let dead = dir.join("dead.sock");
        drop(std::os::unix::net::UnixListener::bind(&dead).unwrap());
        assert!(dead.exists());
        unlink_dead_socket(&dead);
        assert!(!dead.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
