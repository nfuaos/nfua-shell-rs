//! Who runs this desktop session: ending it the right way and telling our own window manager apart.
//!
//! `nfua-sessiond` comes first. The old session manager is only asked while it really runs, so nothing
//! here ever wakes a service of another desktop.

use crate::ipc::{self, AskResult};
use crate::paths;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};

const SESSIOND: &str = "nfua-sessiond";
const WM: &str = "nfua-wm";
const OLD_SESSION: &str = "xfce4-session";
const OLD_LEAVE: &str = "xfce4-session-logout";

/// Ctrl+Alt+Del belongs to the security screen unless root created this file.
pub const ALLOW_REBIND_CAD: &str = "/etc/nfua/allow-rebind-cad";

/// Whether root has released Ctrl+Alt+Del for other uses ([`ALLOW_REBIND_CAD`]).
pub fn cad_rebind_allowed() -> bool {
    root_owned_file(Path::new(ALLOW_REBIND_CAD))
}

/// A regular file of root's. Links do not count: anybody can point one at a file of root's.
fn root_owned_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.uid() == 0)
}

/// How to end the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Leave {
    Logout,
    Reboot,
    Poweroff,
}

/// What is known about the running session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Facts {
    /// `nfua-sessiond.sock` exists.
    pub sessiond: bool,
    /// The daemon behind it only publishes XSETTINGS and cannot end the session.
    pub xsettings_only: bool,
    /// `XDG_CURRENT_DESKTOP` names our desktop.
    pub nfua_desktop: bool,
    /// The old session manager runs for this user.
    pub old_session: bool,
}

impl Facts {
    pub fn gather() -> Self {
        let sock = sessiond_socket();
        let sessiond = sock.exists();
        let xsettings_only = sessiond
            && match ipc::ask(&sock, "STATUS", Duration::from_millis(700)) {
                AskResult::Reply(r) => serde_json::from_str::<serde_json::Value>(&r)
                    .is_ok_and(|v| v["mode"] == "xsettings-only"),
                _ => false,
            };
        Self {
            sessiond,
            xsettings_only,
            nfua_desktop: std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| names_nfua(&d)),
            old_session: process_running(OLD_SESSION),
        }
    }
}

fn names_nfua(desktops: &str) -> bool {
    desktops.split(':').any(|d| d.trim().eq_ignore_ascii_case("nfua"))
}

/// `$XDG_RUNTIME_DIR/nfua-sessiond.sock`.
pub fn sessiond_socket() -> PathBuf {
    paths::runtime_dir().join("nfua-sessiond.sock")
}

/// Whether `nfua-sessiond` answers on its socket.
pub fn sessiond_running() -> bool {
    UnixStream::connect(sessiond_socket()).is_ok()
}

/// A live process of this user with this exact name (names up to 15 bytes).
fn process_running(name: &str) -> bool {
    let uid = paths::effective_uid();
    fs::read_dir("/proc").into_iter().flatten().flatten().any(|e| {
        e.file_name().to_str().is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
            && e.metadata().is_ok_and(|m| m.uid() == uid)
            && fs::read_to_string(e.path().join("comm")).is_ok_and(|c| c.trim_end() == name)
    })
}

/// The command that ends the session, for these facts. Bare program names.
pub fn leave_argv_for(how: Leave, f: Facts) -> Vec<String> {
    let ours = if f.sessiond { !(f.xsettings_only && f.old_session) } else { f.nfua_desktop && !f.old_session };
    let argv: &[&str] = match (ours, f.old_session, how) {
        (false, true, Leave::Logout) => &[OLD_LEAVE, "--logout", "--fast"],
        (false, true, Leave::Reboot) => &[OLD_LEAVE, "--reboot", "--fast"],
        (false, true, Leave::Poweroff) => &[OLD_LEAVE, "--halt", "--fast"],
        // Nobody manages this session: the PC can still be restarted or turned off.
        (false, false, Leave::Reboot) => &["systemctl", "reboot"],
        (false, false, Leave::Poweroff) => &["systemctl", "poweroff"],
        (_, _, Leave::Logout) => &[SESSIOND, "--logout"],
        (_, _, Leave::Reboot) => &[SESSIOND, "--reboot"],
        (_, _, Leave::Poweroff) => &[SESSIOND, "--poweroff"],
    };
    argv.iter().map(|s| (*s).to_string()).collect()
}

/// The command that ends the running session.
pub fn leave_argv(how: Leave) -> Vec<String> {
    leave_argv_for(how, Facts::gather())
}

/// Full path of one of our programs, or its bare name when it is not installed.
///
/// [`paths::resolve_applet_bin`] answers with the calling program then, which must never be started in
/// place of a program that ends the session.
fn program(name: &str) -> PathBuf {
    let p = paths::resolve_applet_bin(name);
    if p.file_name().is_some_and(|f| f == name) { p } else { PathBuf::from(name) }
}

/// End the session in the background. Callers do their own confirmation and automation checks first.
pub fn leave_session(how: Leave) -> io::Result<u32> {
    let argv = leave_argv(how);
    let mut cmd = if argv[0] == SESSIOND { Command::new(program(SESSIOND)) } else { Command::new(&argv[0]) };
    cmd.args(&argv[1..]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    paths::spawn_reaped(&mut cmd)
}

/// Whether `nfua-wm` manages the current display. It never composites and stores nothing in the
/// settings of another window manager, so those must be left alone (reading them starts a service).
pub fn nfua_wm_active() -> bool {
    UnixStream::connect(ipc::socket_path(WM, true)).is_ok() || wm_name().is_some_and(|n| n == WM)
}

/// Name of the running window manager (`_NET_SUPPORTING_WM_CHECK`).
pub fn wm_name() -> Option<String> {
    let (conn, screen) = x11rb::connect(None).ok()?;
    let root = x11rb::connection::Connection::setup(&conn).roots[screen].root;
    let atom = |n: &[u8]| Some(conn.intern_atom(false, n).ok()?.reply().ok()?.atom);
    let check = atom(b"_NET_SUPPORTING_WM_CHECK")?;
    let name = atom(b"_NET_WM_NAME")?;
    let win = conn.get_property(false, root, check, AtomEnum::WINDOW, 0, 1).ok()?.reply().ok()?;
    let win = win.value32()?.next()?;
    let text = conn.get_property(false, win, name, AtomEnum::ANY, 0, 64).ok()?.reply().ok()?;
    String::from_utf8(text.value).ok().filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(how: Leave, f: Facts) -> String {
        leave_argv_for(how, f).join(" ")
    }

    #[test]
    fn our_session_daemon_comes_first() {
        let socket = Facts { sessiond: true, ..Facts::default() };
        assert_eq!(argv(Leave::Logout, socket), "nfua-sessiond --logout");
        assert_eq!(argv(Leave::Reboot, socket), "nfua-sessiond --reboot");
        assert_eq!(argv(Leave::Poweroff, socket), "nfua-sessiond --poweroff");
        let both = Facts { old_session: true, ..socket };
        assert_eq!(argv(Leave::Logout, both), "nfua-sessiond --logout");
        let named = Facts { nfua_desktop: true, ..Facts::default() };
        assert_eq!(argv(Leave::Poweroff, named), "nfua-sessiond --poweroff");
    }

    #[test]
    fn the_old_one_only_while_it_runs() {
        let old = Facts { old_session: true, ..Facts::default() };
        assert_eq!(argv(Leave::Logout, old), "xfce4-session-logout --logout --fast");
        assert_eq!(argv(Leave::Reboot, old), "xfce4-session-logout --reboot --fast");
        assert_eq!(argv(Leave::Poweroff, old), "xfce4-session-logout --halt --fast");
        // A daemon that only serves XSETTINGS cannot end that session.
        let helper = Facts { sessiond: true, xsettings_only: true, ..old };
        assert_eq!(argv(Leave::Logout, helper), "xfce4-session-logout --logout --fast");
        for f in [Facts::default(), Facts { sessiond: true, ..Facts::default() }] {
            for how in [Leave::Logout, Leave::Reboot, Leave::Poweroff] {
                assert!(!argv(how, f).contains("xfce"), "{f:?}");
            }
        }
        assert_eq!(argv(Leave::Reboot, Facts::default()), "systemctl reboot");
    }

    #[test]
    fn only_a_file_of_roots_releases_the_security_keys() {
        let dir = std::env::temp_dir().join(format!("nfua-cad-rule-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (own, link) = (dir.join("own"), dir.join("link"));
        assert!(!root_owned_file(&own), "missing");
        fs::write(&own, "").unwrap();
        assert_eq!(root_owned_file(&own), paths::effective_uid() == 0);
        std::os::unix::fs::symlink("/etc/passwd", &link).unwrap();
        assert!(!root_owned_file(&link));
        assert!(!root_owned_file(Path::new("/etc")), "a folder");
        assert!(root_owned_file(Path::new("/etc/passwd")));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn desktop_names_and_processes() {
        assert!(names_nfua("NFUA") && names_nfua("X-Other:nfua"));
        assert!(!names_nfua("") && !names_nfua("XFCE"));
        let me = fs::read_to_string("/proc/self/comm").unwrap();
        assert!(process_running(me.trim_end()));
        assert!(!process_running("no-such-program"));
        assert_eq!(program("no-such-program"), PathBuf::from("no-such-program"));
    }
}
