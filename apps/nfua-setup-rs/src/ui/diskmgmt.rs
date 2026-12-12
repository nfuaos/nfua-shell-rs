//! "Edit partitions…" on the disk page: open the NFUA partition editor (`nfua-diskmgmt`) in the
//! live user's desktop session.
//!
//! The installer runs as root (`sudo -n` or `pkexec`), while the partition editor belongs in the
//! live user's session: their session bus (disk service + authorization prompts), their theme
//! and their X authority. So as root the editor is started through `runuser` as that user, with
//! the session's environment spelled out; otherwise it is started as is.

/// The partition editor on the live system.
pub const DISKMGMT_BIN: &str = "/usr/bin/nfua-diskmgmt";
/// The command name when no user switch is needed (found on `PATH`).
pub const DISKMGMT_NAME: &str = "nfua-diskmgmt";
/// Fallback partition editor locations when `nfua-diskmgmt` is absent.
pub const GPARTED_BINS: &[&str] = &["/usr/bin/gparted", "/usr/sbin/gparted"];

/// The desktop user behind the root installer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveUser {
    pub name: String,
    pub uid: u32,
    pub home: String,
}

/// What the launch looks at: who runs the installer and the session it was started from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchEnv {
    pub euid: u32,
    /// `SUDO_USER`
    pub sudo_user: Option<String>,
    /// `PKEXEC_UID`
    pub pkexec_uid: Option<u32>,
    /// `DISPLAY`
    pub display: Option<String>,
    /// `XAUTHORITY`
    pub xauthority: Option<String>,
}

impl LaunchEnv {
    /// This process's identity and session environment.
    pub fn current() -> Self {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        LaunchEnv {
            // SAFETY: geteuid has no preconditions and cannot fail.
            euid: unsafe { libc::geteuid() },
            sudo_user: var("SUDO_USER"),
            pkexec_uid: var("PKEXEC_UID").and_then(|v| v.parse().ok()),
            display: var("DISPLAY"),
            xauthority: var("XAUTHORITY"),
        }
    }
}

/// One `/etc/passwd` entry: (name, uid, home).
fn passwd_entries(passwd: &str) -> impl Iterator<Item = (&str, u32, &str)> {
    passwd.lines().filter_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        if f.len() < 7 || f[0].is_empty() {
            return None;
        }
        Some((f[0], f[2].parse().ok()?, f[5]))
    })
}

/// The live desktop user from `SUDO_USER` (else `PKEXEC_UID`), looked up in `passwd`. Root or
/// an unknown user is no live user.
pub fn live_user(env: &LaunchEnv, passwd: &str) -> Option<LiveUser> {
    let found = match (&env.sudo_user, env.pkexec_uid) {
        (Some(name), _) => passwd_entries(passwd).find(|e| e.0 == name),
        (None, Some(uid)) => passwd_entries(passwd).find(|e| e.1 == uid),
        (None, None) => None,
    };
    found.filter(|e| e.1 != 0).map(|(name, uid, home)| LiveUser { name: name.into(), uid, home: home.into() })
}

/// True when `path` is a regular file readable by `uid` (rejects `/root/...`, missing files,
/// and root-only `0600` authority files left behind by `sudo`).
pub fn xauthority_readable_by_uid(path: &std::path::Path, uid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    if path.starts_with("/root") {
        return false;
    }
    let Ok(md) = std::fs::metadata(path) else {
        return false;
    };
    if !md.is_file() {
        return false;
    }
    let mode = md.mode();
    (md.uid() == uid && (mode & 0o400) != 0) || (mode & 0o004) != 0
}

fn find_on_path(name: &str) -> Option<String> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand.to_string_lossy().into_owned());
        }
    }
    None
}

/// Resolve an installed partition editor binary: `DISKMGMT_BIN` first, then `nfua-diskmgmt` on
/// `PATH`, then `gparted` as a fallback, or a clear error if neither is installed.
pub fn resolve_editor_bin() -> Result<String, String> {
    if std::path::Path::new(DISKMGMT_BIN).is_file() {
        return Ok(DISKMGMT_BIN.into());
    }
    if let Some(p) = find_on_path(DISKMGMT_NAME) {
        return Ok(p);
    }
    for cand in GPARTED_BINS {
        if std::path::Path::new(cand).is_file() {
            return Ok((*cand).into());
        }
    }
    if let Some(p) = find_on_path("gparted") {
        return Ok(p);
    }
    Err(format!("no partition editor is installed (checked {DISKMGMT_BIN} and gparted)"))
}

/// The exact argv that opens the partition editor.
///
/// As root with a known live user:
/// `runuser -u USER -- env [DISPLAY=…] XAUTHORITY=… DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/UID/bus
/// XDG_RUNTIME_DIR=/run/user/UID /usr/bin/nfua-diskmgmt`. Otherwise just `nfua-diskmgmt`.
pub fn diskmgmt_command(env: &LaunchEnv, user: Option<&LiveUser>) -> Vec<String> {
    let Some(u) = user.filter(|_| env.euid == 0) else {
        return vec![DISKMGMT_NAME.into()];
    };
    let run = format!("/run/user/{}", u.uid);
    let mut v: Vec<String> = vec!["runuser".into(), "-u".into(), u.name.clone(), "--".into(), "env".into()];
    if let Some(d) = &env.display {
        v.push(format!("DISPLAY={d}"));
    }
    // Only pass env.xauthority when it is actually readable by the live user; otherwise fall back
    // to their home ~/.Xauthority so sudo/root-owned authority files never break X11 auth.
    let xauth = env
        .xauthority
        .clone()
        .filter(|x| xauthority_readable_by_uid(std::path::Path::new(x), u.uid))
        .unwrap_or_else(|| format!("{}/.Xauthority", u.home.trim_end_matches('/')));
    v.push(format!("XAUTHORITY={xauth}"));
    v.push(format!("DBUS_SESSION_BUS_ADDRESS=unix:path={run}/bus"));
    v.push(format!("XDG_RUNTIME_DIR={run}"));
    v.push(DISKMGMT_BIN.into());
    v
}

/// The argv for this process (reads `/etc/passwd`).
pub fn command_for_this_session() -> Vec<String> {
    let env = LaunchEnv::current();
    let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    let user = live_user(&env, &passwd);
    diskmgmt_command(&env, user.as_ref())
}

/// Verify the target partition editor binary exists (falling back to `gparted` when
/// `nfua-diskmgmt` is absent) before spawning so `runuser` never silently exits 127 in the reaper.
fn resolve_argv_for_spawn(argv: &[String]) -> Result<Vec<String>, String> {
    if argv.is_empty() {
        return Err("empty command".into());
    }
    let mut out = argv.to_vec();
    let target_idx = if out[0] == "runuser" { out.len() - 1 } else { 0 };
    if matches!(out[target_idx].as_str(), DISKMGMT_BIN | DISKMGMT_NAME) {
        if !std::path::Path::new(DISKMGMT_BIN).is_file() {
            out[target_idx] = resolve_editor_bin()?;
        } else {
            out[target_idx] = DISKMGMT_BIN.into();
        }
    }
    Ok(out)
}

/// Start the editor detached (own process group, no stdio); a thread reaps it when it exits.
pub fn spawn_detached(argv: &[String]) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let resolved = resolve_argv_for_spawn(argv)?;
    let (bin, args) = resolved.split_first().ok_or("empty command")?;
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("{bin}: {e}"))?;
    let _ = std::thread::Builder::new().name("nfua-diskmgmt-reaper".into()).spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWD: &str = "root:x:0:0:root:/root:/bin/bash\nnobody:x:65534:65534:nobody:/nonexistent:/usr/sbin/nologin\nlive:x:1000:1000:Live session user,,,:/home/live:/bin/bash\nbroken line\n";

    fn env(euid: u32, sudo: Option<&str>, pk: Option<u32>) -> LaunchEnv {
        LaunchEnv { euid, sudo_user: sudo.map(String::from), pkexec_uid: pk, display: Some(":7".into()), xauthority: None }
    }

    #[test]
    fn root_with_sudo_user() {
        let e = env(0, Some("live"), None);
        let u = live_user(&e, PASSWD);
        assert_eq!(u, Some(LiveUser { name: "live".into(), uid: 1000, home: "/home/live".into() }));
        assert_eq!(
            diskmgmt_command(&e, u.as_ref()),
            [
                "runuser",
                "-u",
                "live",
                "--",
                "env",
                "DISPLAY=:7",
                "XAUTHORITY=/home/live/.Xauthority",
                "DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus",
                "XDG_RUNTIME_DIR=/run/user/1000",
                DISKMGMT_BIN,
            ]
        );
        // an unreadable / missing / root authority file falls back to ~/.Xauthority;
        // a real file readable by u.uid is kept
        let e_missing = LaunchEnv { xauthority: Some("/run/user/1000/nonexistent_xauth_abc".into()), ..e.clone() };
        assert!(diskmgmt_command(&e_missing, u.as_ref()).contains(&"XAUTHORITY=/home/live/.Xauthority".to_string()));
        let e3 = LaunchEnv { xauthority: Some("/root/.Xauthority".into()), ..e.clone() };
        assert!(diskmgmt_command(&e3, u.as_ref()).contains(&"XAUTHORITY=/home/live/.Xauthority".to_string()));

        // Create a real temp xauthority file owned by current uid and verify readability check
        let my_uid = unsafe { libc::geteuid() };
        let tmp_path = std::env::temp_dir().join(format!("nfua-setup-xauth-test-{}", std::process::id()));
        std::fs::write(&tmp_path, b"xauth").unwrap();
        let u_me = LiveUser { name: "live".into(), uid: my_uid, home: "/home/live".into() };
        let e_real = LaunchEnv { xauthority: Some(tmp_path.to_string_lossy().into_owned()), ..e.clone() };
        assert!(diskmgmt_command(&e_real, Some(&u_me)).contains(&format!("XAUTHORITY={}", tmp_path.display())));
        // Make it unreadable by other uids (0600) and verify another uid falls back
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600));
            let u_other = LiveUser { name: "other".into(), uid: my_uid.wrapping_add(12345), home: "/home/other".into() };
            assert!(diskmgmt_command(&e_real, Some(&u_other)).contains(&"XAUTHORITY=/home/other/.Xauthority".to_string()));
        }
        let _ = std::fs::remove_file(&tmp_path);
    }

    #[test]
    fn root_with_pkexec_uid() {
        let e = LaunchEnv { display: None, ..env(0, None, Some(1000)) };
        let u = live_user(&e, PASSWD);
        assert_eq!(u.as_ref().map(|u| u.name.as_str()), Some("live"));
        let argv = diskmgmt_command(&e, u.as_ref());
        assert_eq!(&argv[..5], ["runuser", "-u", "live", "--", "env"]);
        assert!(!argv.iter().any(|a| a.starts_with("DISPLAY=")), "no display is invented");
        assert!(argv.contains(&"DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus".to_string()));
        assert!(argv.contains(&"XDG_RUNTIME_DIR=/run/user/1000".to_string()));
        assert_eq!(argv.last().map(String::as_str), Some(DISKMGMT_BIN));
    }

    #[test]
    fn plain_command_without_a_live_user() {
        // not root: start it directly
        let e = env(1000, Some("live"), None);
        assert_eq!(diskmgmt_command(&e, live_user(&e, PASSWD).as_ref()), [DISKMGMT_NAME]);
        // root, but started from a root shell or by an unknown user
        for e in [env(0, None, None), env(0, Some("root"), None), env(0, None, Some(0)), env(0, Some("ghost"), None), env(0, None, Some(4242))] {
            assert_eq!(live_user(&e, PASSWD), None, "{e:?}");
            assert_eq!(diskmgmt_command(&e, None), [DISKMGMT_NAME]);
        }
    }
}
