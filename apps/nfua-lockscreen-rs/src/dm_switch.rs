//! "Other user" (switch to the login screen) gate.
//!
//! Switching needs a display manager that serves `org.freedesktop.DisplayManager` on the system
//! bus (`dm-tool switch-to-greeter` talks to it). Without one the tile is hidden, the CLI refuses
//! before it locks anything, and a click can never leave a hung helper behind: every step is
//! bounded and every failure keeps the session locked.
//!
//! The lock screen never waits for this: it maps with the tile hidden and [`spawn_probe`]
//! reveals it from a background thread once the bus has answered. The probe and the switch
//! resolve the helper the same way ([`resolve_tool`]), so "available" always means "the very
//! executable that would run".

use std::env;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::settings;

/// Well-known bus name a switch-capable display manager owns.
pub(crate) const DM_BUS_NAME: &str = "org.freedesktop.DisplayManager";
/// Longest the lock screen waits for the bus to answer `NameHasOwner`.
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
/// Longest `dm-tool switch-to-greeter` may run before it is killed.
pub(crate) const SWITCH_TIMEOUT: Duration = Duration::from_secs(5);

/// Test-only override (`NFUA_LOCK_TEST_DM_AVAILABLE=0|1`), honoured only outside a packaged
/// install, so a real lock screen always asks the bus.
fn test_override() -> Option<bool> {
    if settings::is_packaged_path(None) {
        return None;
    }
    match env::var("NFUA_LOCK_TEST_DM_AVAILABLE").ok()?.trim() {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

/// Resolve `tool` to the executable that would actually run: an absolute path must be an
/// executable regular file; a bare name is looked up in `PATH`. `None` = nothing to run.
pub(crate) fn resolve_tool(tool: &str) -> Option<PathBuf> {
    let is_exec = |p: &Path| {
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if tool.is_empty() {
        return None;
    }
    if tool.contains('/') {
        let p = PathBuf::from(tool);
        return (p.is_absolute() && is_exec(&p)).then_some(p);
    }
    let path = env::var_os("PATH").unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into());
    env::split_paths(&path)
        .filter(|d| d.is_absolute())
        .map(|d| d.join(tool))
        .find(|p| is_exec(p))
}

/// `NameHasOwner(name)` on the system bus; the call is bounded by `timeout`.
fn name_has_owner(name: &str, timeout: Duration) -> Option<bool> {
    let conn = zbus::blocking::connection::Builder::system()
        .ok()?
        .method_timeout(timeout)
        .build()
        .ok()?;
    let reply = conn
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "NameHasOwner",
            &(name,),
        )
        .ok()?;
    reply.body().deserialize::<bool>().ok()
}

/// [`name_has_owner`] for a caller that must not wait past `timeout` (the CLI).
fn name_has_owner_bounded(name: &str, timeout: Duration) -> Option<bool> {
    let (tx, rx) = mpsc::channel();
    let name = name.to_string();
    thread::Builder::new()
        .name("dm-probe".into())
        .spawn(move || {
            let _ = tx.send(name_has_owner(&name, timeout));
        })
        .ok()?;
    rx.recv_timeout(timeout).ok().flatten()
}

/// Decide from the probe results: the helper must exist and the bus must confirm an owner.
/// Anything unknown (no bus, timeout, error) hides the switch (fail closed).
pub(crate) fn decide(tool_present: bool, owner: Option<bool>) -> bool {
    tool_present && owner == Some(true)
}

/// True when "Other user" can work: `dm_tool` resolves to an executable and a display manager
/// owns [`DM_BUS_NAME`]. Blocks up to [`PROBE_TIMEOUT`] (CLI use).
pub(crate) fn switch_to_greeter_available(dm_tool: &str) -> bool {
    if let Some(v) = test_override() {
        return v;
    }
    let tool_present = resolve_tool(dm_tool).is_some();
    if !tool_present {
        return false;
    }
    decide(tool_present, name_has_owner_bounded(DM_BUS_NAME, PROBE_TIMEOUT))
}

/// Run `probe` on a background thread and hand its answer to `done`. Returns at once: the
/// lock screen maps with the tile hidden and never waits for the bus.
pub(crate) fn spawn_probe_with<P, D>(probe: P, done: D) -> bool
where
    P: FnOnce() -> bool + Send + 'static,
    D: FnOnce(bool) + Send + 'static,
{
    thread::Builder::new()
        .name("dm-probe".into())
        .spawn(move || done(probe()))
        .is_ok()
}

/// The lock UI's asynchronous availability check for `dm_tool`.
pub(crate) fn spawn_probe<D>(dm_tool: String, done: D) -> bool
where
    D: FnOnce(bool) + Send + 'static,
{
    spawn_probe_with(
        move || {
            if let Some(v) = test_override() {
                return v;
            }
            let tool_present = resolve_tool(&dm_tool).is_some();
            // Already off the paint path: call the bus directly (bounded by the method
            // timeout), no extra helper thread left behind.
            tool_present && decide(tool_present, name_has_owner(DM_BUS_NAME, PROBE_TIMEOUT))
        },
        done,
    )
}

/// Outcome of one bounded `switch-to-greeter` run.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SwitchResult {
    Switched,
    Failed(String),
}

/// Wait for `child` until `limit` (woken by its pidfd the moment it exits), killing and
/// reaping it on timeout.
fn wait_bounded(child: &mut Child, limit: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + limit;
    let pidfd = {
        let rc = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id() as libc::pid_t, 0 as libc::c_uint) };
        (rc >= 0).then(|| unsafe { OwnedFd::from_raw_fd(rc as i32) })
    };
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return Some(st),
            Ok(None) if Instant::now() < deadline => {
                let rem = deadline.saturating_duration_since(Instant::now());
                match &pidfd {
                    Some(fd) => {
                        let mut p = libc::pollfd {
                            fd: fd.as_raw_fd(),
                            events: libc::POLLIN,
                            revents: 0,
                        };
                        let ms = rem.as_millis().clamp(1, i32::MAX as u128) as i32;
                        unsafe { libc::poll(&mut p, 1, ms) };
                    }
                    None => thread::sleep(rem.min(Duration::from_millis(50))),
                }
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Run `<dm_tool> switch-to-greeter` with a hard time limit. Never touches the lock state.
pub(crate) fn run_switch_to_greeter(dm_tool: &str, limit: Duration) -> SwitchResult {
    let Some(tool) = resolve_tool(dm_tool) else {
        return SwitchResult::Failed(format!("{dm_tool} is not installed"));
    };
    let mut child = match Command::new(&tool)
        .arg("switch-to-greeter")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return SwitchResult::Failed(format!("cannot run {dm_tool}: {e}")),
    };
    match wait_bounded(&mut child, limit) {
        Some(st) if st.success() => SwitchResult::Switched,
        Some(st) => SwitchResult::Failed(format!("switch-to-greeter exited with {:?}", st.code())),
        None => SwitchResult::Failed(format!("switch-to-greeter gave no answer in {limit:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decide_fails_closed() {
        assert!(decide(true, Some(true)));
        assert!(!decide(true, Some(false)));
        assert!(!decide(true, None));
        assert!(!decide(false, Some(true)));
    }

    #[test]
    fn missing_tool_and_failing_tool_are_bounded_failures() {
        let missing = run_switch_to_greeter("/nonexistent/nfua-test/dm-tool", SWITCH_TIMEOUT);
        assert!(matches!(missing, SwitchResult::Failed(_)));

        let failing = run_switch_to_greeter("/bin/false", SWITCH_TIMEOUT);
        assert!(matches!(failing, SwitchResult::Failed(_)));
        assert_eq!(run_switch_to_greeter("/bin/true", SWITCH_TIMEOUT), SwitchResult::Switched);
    }

    #[test]
    fn hung_tool_is_killed_at_the_limit() {
        let dir = env::temp_dir().join(format!("nfua-lock-dmtool-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tool = dir.join("dm-tool");
        std::fs::write(&tool, "#!/bin/sh\nexec sleep 30\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let t0 = Instant::now();
        let res = run_switch_to_greeter(tool.to_str().unwrap(), Duration::from_millis(300));
        assert!(matches!(res, SwitchResult::Failed(_)));
        assert!(t0.elapsed() < Duration::from_secs(3), "hung dm-tool must be killed promptly");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The lock screen must map in 0 ms: the probe returns at once even when the bus takes
    /// its full timeout, and the answer arrives later through the callback.
    #[test]
    fn probe_never_delays_the_caller() {
        let (tx, rx) = mpsc::channel();
        let t0 = Instant::now();
        assert!(spawn_probe_with(
            || {
                thread::sleep(Duration::from_millis(800));
                true
            },
            move |v| {
                let _ = tx.send(v);
            },
        ));
        assert!(t0.elapsed() < Duration::from_millis(50), "probe blocked the caller: {:?}", t0.elapsed());
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(true));
        assert!(t0.elapsed() >= Duration::from_millis(800));
        // The real probe also returns at once.
        let (tx2, rx2) = mpsc::channel();
        let t1 = Instant::now();
        assert!(spawn_probe("/nonexistent/nfua-test/dm-tool".into(), move |v| {
            let _ = tx2.send(v);
        }));
        assert!(t1.elapsed() < Duration::from_millis(50));
        assert_eq!(rx2.recv_timeout(Duration::from_secs(5)), Ok(false));
    }

    #[test]
    fn tool_resolution_is_shared_and_strict() {
        assert_eq!(resolve_tool("/bin/true"), Some(PathBuf::from("/bin/true")));
        assert_eq!(resolve_tool("/nonexistent/dm-tool"), None);
        assert_eq!(resolve_tool("relative/dm-tool"), None);
        assert_eq!(resolve_tool(""), None);
        // A bare name resolves through PATH to the same executable the switch would run.
        let sh = resolve_tool("sh").expect("sh on PATH");
        assert!(sh.is_absolute());
        // A non-executable file is not "present".
        let dir = env::temp_dir().join(format!("nfua-lock-resolve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("dm-tool");
        std::fs::write(&f, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(resolve_tool(f.to_str().unwrap()), None);
        assert!(matches!(run_switch_to_greeter(f.to_str().unwrap(), SWITCH_TIMEOUT), SwitchResult::Failed(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unowned_bus_name_is_not_available() {
        // A name nobody can own: the probe answers false (or nothing without a bus), never true.
        let ans = name_has_owner_bounded("org.nfuaos.Test.NobodyOwnsThis", PROBE_TIMEOUT);
        assert_ne!(ans, Some(true));
    }
}
