//! Can "Switch user" work here? Same rules as the lock screen's "Other user" tile.
//!
//! `nfua-lockscreen --switch-user` locks the session and then runs `dm-tool switch-to-greeter`,
//! which only works with a display manager that owns `org.freedesktop.DisplayManager` on the
//! system bus. It refuses on a live USB session. Without all of that the tile stays disabled.
//!
//! The answer never blocks the page: [`spawn`] runs the probe on its own thread and the page
//! maps with the tile disabled until the probe says yes (fail closed).

use std::env;
use std::fs;
use std::path::Path;
use std::thread;
use std::time::Duration;

use crate::actions;

/// Well-known bus name a switch-capable display manager owns.
pub const DM_BUS_NAME: &str = "org.freedesktop.DisplayManager";
/// The helper the lock screen runs to reach the greeter (packaged path).
pub const DM_TOOL_BIN: &str = "/usr/bin/dm-tool";
/// Longest the probe waits for the bus.
pub const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);

/// What the probe found out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Facts {
    /// The switch command (normally `nfua-lockscreen`) resolves to an executable.
    pub helper: bool,
    /// The switch command is the lock screen, so the display manager rules apply.
    pub via_lockscreen: bool,
    /// `dm-tool` resolves to an executable.
    pub dm_tool: bool,
    /// Booted as a live USB session (`boot=casper`): the lock screen refuses to switch there.
    pub live_session: bool,
    /// `NameHasOwner(org.freedesktop.DisplayManager)`; `None` = no answer.
    pub dm_owner: Option<bool>,
}

/// Decide from the facts. Anything unknown keeps the tile disabled.
pub fn decide(f: Facts) -> bool {
    if !f.helper {
        return false;
    }
    if !f.via_lockscreen {
        return true;
    }
    f.dm_tool && !f.live_session && f.dm_owner == Some(true)
}

fn in_test_mode() -> bool {
    env::var("NFUA_CAD_TEST").as_deref() == Ok("1")
}

/// `NFUA_CAD_TEST_SWITCH=0|1`, honoured only in stand-in test mode.
fn test_override() -> Option<bool> {
    if !in_test_mode() {
        return None;
    }
    match env::var("NFUA_CAD_TEST_SWITCH").ok()?.trim() {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

fn dm_tool_path() -> String {
    if in_test_mode() {
        if let Ok(p) = env::var("NFUA_CAD_TEST_DM_TOOL") {
            if !p.is_empty() {
                return p;
            }
        }
    }
    DM_TOOL_BIN.to_string()
}

fn is_live_cmdline(cmdline: &str) -> bool {
    cmdline.split_whitespace().any(|t| t == "boot=casper")
}

/// `NameHasOwner(name)` on the system bus, bounded by `timeout`.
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

/// Gather the facts for the switch command `argv`, cheapest checks first: the bus is only
/// asked when everything local already allows a switch.
pub fn gather(argv: &[String]) -> Facts {
    let mut f = Facts::default();
    let Some(prog) = argv.first() else {
        return f;
    };
    f.helper = actions::resolve(prog).is_some();
    f.via_lockscreen = Path::new(prog).file_name().is_some_and(|n| n == "nfua-lockscreen");
    if !f.helper || !f.via_lockscreen {
        return f;
    }
    f.dm_tool = actions::resolve(&dm_tool_path()).is_some();
    f.live_session = fs::read_to_string("/proc/cmdline").is_ok_and(|c| is_live_cmdline(&c));
    if f.dm_tool && !f.live_session {
        f.dm_owner = name_has_owner(DM_BUS_NAME, PROBE_TIMEOUT);
    }
    f
}

/// The full probe for the switch command `argv` (blocks up to [`PROBE_TIMEOUT`]).
pub fn probe(argv: &[String]) -> bool {
    if let Some(v) = test_override() {
        return v;
    }
    decide(gather(argv))
}

/// Run [`probe`] on a background thread (the switch command is looked up there too, so the
/// caller does no file or bus work) and hand the answer to `done`. Returns at once.
pub fn spawn<A, D>(argv: A, done: D) -> bool
where
    A: FnOnce() -> Vec<String> + Send + 'static,
    D: FnOnce(bool) + Send + 'static,
{
    thread::Builder::new()
        .name("cad-switch-probe".into())
        .spawn(move || done(probe(&argv())))
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Instant;

    #[test]
    fn decide_fails_closed() {
        let ok = Facts {
            helper: true,
            via_lockscreen: true,
            dm_tool: true,
            live_session: false,
            dm_owner: Some(true),
        };
        assert!(decide(ok));
        assert!(!decide(Facts { helper: false, ..ok }), "no helper");
        assert!(!decide(Facts { dm_tool: false, ..ok }), "native display manager without dm-tool");
        assert!(!decide(Facts { dm_owner: Some(false), ..ok }), "nobody owns the bus name");
        assert!(!decide(Facts { dm_owner: None, ..ok }), "bus did not answer");
        assert!(!decide(Facts { live_session: true, ..ok }), "live USB session");
        // A switch command of the user's own (not the lock screen) only has to exist.
        assert!(decide(Facts { via_lockscreen: false, dm_tool: false, dm_owner: None, ..ok }));
        assert!(!decide(Facts::default()));
    }

    #[test]
    fn live_cmdline_is_detected() {
        assert!(is_live_cmdline("BOOT_IMAGE=/casper/vmlinuz boot=casper quiet"));
        assert!(!is_live_cmdline("BOOT_IMAGE=/vmlinuz root=UUID=x ro quiet"));
        assert!(!is_live_cmdline("boot=casperx"));
    }

    #[test]
    fn missing_helper_never_asks_the_bus() {
        let f = gather(&["/nonexistent/nfua-test/nfua-lockscreen".to_string(), "--switch-user".into()]);
        assert!(!f.helper);
        assert_eq!(f.dm_owner, None);
        assert!(!decide(f));
        assert!(!decide(gather(&[])));
    }

    #[test]
    fn spawn_returns_at_once() {
        let (tx, rx) = mpsc::channel();
        let t0 = Instant::now();
        let argv = || {
            // A slow lookup must not hold up the caller either.
            std::thread::sleep(Duration::from_millis(200));
            vec!["/nonexistent/nfua-test/nfua-lockscreen".to_string()]
        };
        assert!(spawn(argv, move |v| {
            let _ = tx.send(v);
        }));
        assert!(t0.elapsed() < Duration::from_millis(100), "spawn must not wait for the probe");
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(false));
    }
}
