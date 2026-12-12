//! A full (or read-only) disk must never end in a silent black screen.
//!
//! * Xorg refuses to start when it cannot rotate/create its log in `/var/log`: the daemon then
//!   points `-logfile` at its own tmpfs runtime dir.
//! * When the X server still cannot start (no room for `/tmp/.X<n>-lock`), the reason goes to
//!   the kernel log and the VT itself (the journal may be unable to write), so the text login
//!   that takes over the VT shows what is wrong and what to do.
//! * When the login screen does come up on a nearly full disk, it says so before anyone types.

use std::ffi::CString;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Less free space than this (for root writes, or for the user's writes on `/` and `/home`)
/// counts as full: Xorg logs, lock files, `~/.Xauthority` and `~/.xsession-errors` need a little.
pub const LOW_SPACE_BYTES: u64 = 32 << 20;

/// Free space of one filesystem, as `statvfs(3)` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FsState {
    /// Bytes any user may still write (`f_bavail`).
    pub avail: u64,
    /// Bytes root may still write (`f_bfree`, reserved blocks included).
    pub free_root: u64,
    pub readonly: bool,
}

impl FsState {
    /// Too little room (or no writes at all) for root.
    pub fn low_for_root(&self) -> bool {
        self.readonly || self.free_root < LOW_SPACE_BYTES
    }

    /// Too little room (or no writes at all) for a user.
    pub fn low_for_user(&self) -> bool {
        self.readonly || self.avail < LOW_SPACE_BYTES
    }
}

/// `statvfs(path)`; `None` when the path cannot be asked (never guessed as full).
pub fn fs_state(path: &Path) -> Option<FsState> {
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: a zeroed statvfs is a valid out-parameter; `c` is a valid C string.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the call.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let frsize = if st.f_frsize > 0 { st.f_frsize } else { st.f_bsize } as u64;
    Some(FsState {
        avail: (st.f_bavail as u64).saturating_mul(frsize),
        free_root: (st.f_bfree as u64).saturating_mul(frsize),
        readonly: st.f_flag & libc::ST_RDONLY != 0,
    })
}

/// The Xorg log goes to the daemon's tmpfs runtime dir when `/var/log` cannot take it.
pub fn xorg_log_fallback(var_log: Option<FsState>, run_dir: &Path, display_num: u32) -> Option<PathBuf> {
    var_log
        .filter(FsState::low_for_root)
        .map(|_| run_dir.join(format!("Xorg.{display_num}.log")))
}

/// Add `-logfile <fallback>` unless the configured command already chose a log file.
pub fn add_logfile_arg(args: &mut Vec<String>, fallback: Option<&Path>) -> bool {
    match fallback {
        Some(p) if !args.iter().any(|a| a == "-logfile") => {
            args.push("-logfile".into());
            args.push(p.to_string_lossy().into_owned());
            true
        }
        _ => false,
    }
}

fn mib(b: u64) -> u64 {
    b >> 20
}

/// One line naming every full place: `"/tmp: 0 MiB free, /var/log: read-only"`.
/// `root` = judged for root's writes (X server), otherwise for the user's.
pub fn describe_low(states: &[(&str, Option<FsState>)], root: bool) -> Option<String> {
    let parts: Vec<String> = states
        .iter()
        .filter_map(|(name, st)| {
            let st = (*st)?;
            let low = if root { st.low_for_root() } else { st.low_for_user() };
            low.then(|| {
                if st.readonly {
                    format!("{name}: read-only")
                } else {
                    let left = if root { st.free_root } else { st.avail };
                    format!("{name}: {} MiB free", mib(left))
                }
            })
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// Places the X server must write to (judged for root).
pub fn x_server_space() -> Option<String> {
    let st = |p: &'static str| (p, fs_state(Path::new(p)));
    describe_low(&[st("/tmp"), st("/var/log")], true)
}

/// Places a user's sign-in must write to (judged for the user).
pub fn user_space() -> Option<String> {
    let st = |p: &'static str| (p, fs_state(Path::new(p)));
    describe_low(&[st("/"), st("/home"), st("/tmp")], false)
}

/// What the login screen shows on a nearly full disk.
pub fn greeter_notice(what: &str) -> String {
    format!(
        "The disk is full ({what}). Signing in may fail. Free some space first: \
         press Ctrl+Alt+F3 for a text console."
    )
}

/// What the VT shows when the display cannot start on a full disk.
pub fn console_text(what: &str) -> String {
    format!(
        "nfua-dm: the login screen cannot start because the disk is full ({what}).\n\
         nfua-dm: sign in on this text console (or Ctrl+Alt+F3), free some space \
         (for example: sudo apt clean, or remove large files), then run: sudo systemctl restart nfua-dm\n"
    )
}

/// Write `text` where a person (and a later boot log) can see it without the journal: the kernel
/// log (`/dev/kmsg`, error level) and the VT the display uses. Best effort, never blocks.
pub fn console_notice(vt: u32, text: &str) {
    let open = |p: &str| {
        std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(p)
    };
    if let Ok(mut k) = open("/dev/kmsg") {
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            let _ = k.write_all(format!("<3>{line}\n").as_bytes());
        }
    }
    if vt > 0 {
        if let Ok(mut t) = open(&format!("/dev/tty{vt}")) {
            let _ = t.write_all(text.replace('\n', "\r\n").as_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(avail_mib: u64, root_mib: u64, ro: bool) -> Option<FsState> {
        Some(FsState { avail: avail_mib << 20, free_root: root_mib << 20, readonly: ro })
    }

    #[test]
    fn test_low_space_rules() {
        assert!(!st(500, 600, false).unwrap().low_for_user());
        assert!(st(0, 600, false).unwrap().low_for_user(), "user blocks gone, root reserve left");
        assert!(!st(0, 600, false).unwrap().low_for_root());
        assert!(st(0, 0, false).unwrap().low_for_root());
        assert!(st(900, 900, true).unwrap().low_for_root(), "read-only is full for writing");
    }

    #[test]
    fn test_xorg_logfile_falls_back_to_runtime_dir() {
        let run = Path::new("/run/nfua-dm");
        assert_eq!(xorg_log_fallback(st(0, 0, false), run, 0), Some(run.join("Xorg.0.log")));
        assert_eq!(xorg_log_fallback(st(0, 0, true), run, 7), Some(run.join("Xorg.7.log")));
        assert_eq!(xorg_log_fallback(st(10, 4096, false), run, 0), None);
        // statvfs failed: never guessed as full.
        assert_eq!(xorg_log_fallback(None, run, 0), None);

        let mut args = vec![":0".to_string()];
        assert!(add_logfile_arg(&mut args, Some(Path::new("/run/nfua-dm/Xorg.0.log"))));
        assert_eq!(args[1..], ["-logfile".to_string(), "/run/nfua-dm/Xorg.0.log".to_string()]);
        // A configured -logfile wins.
        let mut args = vec![":0".to_string(), "-logfile".into(), "/x.log".into()];
        assert!(!add_logfile_arg(&mut args, Some(Path::new("/run/nfua-dm/Xorg.0.log"))));
        assert_eq!(args.len(), 3);
        assert!(!add_logfile_arg(&mut args, None));
    }

    #[test]
    fn test_messages_name_the_full_places() {
        let d = describe_low(&[("/tmp", st(0, 0, false)), ("/var/log", st(900, 900, true)), ("/x", None)], true);
        assert_eq!(d.as_deref(), Some("/tmp: 0 MiB free, /var/log: read-only"));
        assert_eq!(describe_low(&[("/", st(4096, 4096, false))], false), None);
        assert_eq!(describe_low(&[("/home", st(1, 600, false))], false).as_deref(), Some("/home: 1 MiB free"));
        assert!(greeter_notice("/: 0 MiB free").contains("Ctrl+Alt+F3"));
        let c = console_text("/tmp: 0 MiB free");
        assert!(c.contains("/tmp: 0 MiB free") && c.contains("systemctl restart nfua-dm"));
    }

    #[test]
    fn test_fs_state_reads_a_real_filesystem() {
        let s = fs_state(&std::env::temp_dir()).expect("statvfs of the temp dir");
        assert!(s.free_root >= s.avail);
        assert!(fs_state(Path::new("/nonexistent/nfua-dm-diskspace")).is_none());
    }
}
