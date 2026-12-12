//! "Change…" clips folder: runs a native folder dialog on a worker thread (the X11 UI loop never
//! blocks on it), then validates the answer before it is written to the capture settings.
//!
//! Dialogs, in order: `nfua-filedialog --folder` (prints the folder, exit 1 = cancelled), then
//! `zenity --file-selection --directory`. A dialog that is missing or fails for any other reason
//! falls through to the next one.

use crate::strings::tr;
use std::ffi::OsString;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{mpsc, Arc};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickOutcome {
    Chosen(PathBuf),
    Cancelled,
    /// Neither dialog is installed.
    NoPicker,
    /// A dialog exists but failed (last error).
    Failed(String),
}

/// Dialog command lines for a folder dialog that opens at `start`.
pub fn candidates(start: &Path, title: &str) -> Vec<Vec<OsString>> {
    let mut zen_start = start.as_os_str().to_os_string();
    zen_start.push("/");
    let mut zen_file = OsString::from("--filename=");
    zen_file.push(&zen_start);
    vec![
        vec!["nfua-filedialog".into(), "--folder".into(), "--dir".into(), start.into(), "--title".into(), title.into()],
        vec!["zenity".into(), "--file-selection".into(), "--directory".into(), zen_file, format!("--title={title}").into()],
    ]
}

/// Run the dialogs in order until one answers. `pid` holds the running dialog's PID (0 when
/// none), so the window can close a dialog that is still open when it exits.
pub fn run_dialog(cands: &[Vec<OsString>], pid: &AtomicI32) -> PickOutcome {
    let mut failure: Option<String> = None;
    for argv in cands {
        let Some((prog, args)) = argv.split_first() else { continue };
        let child = Command::new(prog).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn();
        let child = match child {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                failure = Some(format!("{}: {e}", prog.to_string_lossy()));
                continue;
            }
        };
        pid.store(child.id() as i32, Ordering::SeqCst);
        let out = child.wait_with_output();
        pid.store(0, Ordering::SeqCst);
        let out = match out {
            Ok(o) => o,
            Err(e) => {
                failure = Some(format!("{}: {e}", prog.to_string_lossy()));
                continue;
            }
        };
        match out.status.code() {
            Some(0) => {
                let line = out.stdout.split(|&b| b == b'\n').next().unwrap_or_default();
                if line.is_empty() {
                    return PickOutcome::Cancelled;
                }
                return PickOutcome::Chosen(PathBuf::from(std::ffi::OsStr::from_bytes(line)));
            }
            Some(1) => return PickOutcome::Cancelled,
            code => {
                let how = code.map_or_else(|| "signal".to_string(), |c| format!("exit {c}"));
                failure = Some(format!("{} ({how})", prog.to_string_lossy()));
            }
        }
    }
    failure.map_or(PickOutcome::NoPicker, PickOutcome::Failed)
}

/// Folders that must never receive video files (even if writable, e.g. by root).
const SYSTEM_DIRS: [&str; 12] = ["/proc", "/sys", "/dev", "/boot", "/etc", "/usr", "/bin", "/sbin", "/lib", "/lib64", "/var/lib", "/run/user"];

/// Check a chosen folder and return the value to store as `clips_dir`: `""` for the default
/// folder, `~/…` inside the home folder, the absolute path otherwise.
pub fn validate(p: &Path, home: &Path, default_dir: &Path) -> Result<String, &'static str> {
    let Some(text) = p.to_str() else { return Err(tr("the path is not valid text")) };
    if text.chars().any(char::is_control) {
        return Err(tr("the path has control characters"));
    }
    if !p.is_absolute() {
        return Err(tr("the path is not absolute"));
    }
    if !p.is_dir() {
        return Err(tr("it is not a folder"));
    }
    let real = std::fs::canonicalize(p).map_err(|_| tr("it is not a folder"))?;
    if real == Path::new("/") || SYSTEM_DIRS.iter().any(|d| real.starts_with(d)) {
        return Err(tr("it is a system folder"));
    }
    let c = std::ffi::CString::new(real.as_os_str().as_bytes()).map_err(|_| tr("the path has control characters"))?;
    if unsafe { libc::access(c.as_ptr(), libc::W_OK | libc::X_OK) } != 0 {
        return Err(tr("it is not writable"));
    }
    if std::fs::canonicalize(default_dir).is_ok_and(|d| d == real) || p == default_dir {
        return Ok(String::new());
    }
    let p = p.to_path_buf();
    Ok(match p.strip_prefix(home) {
        Ok(rest) if !rest.as_os_str().is_empty() && home != Path::new("/") => format!("~/{}", rest.display()),
        _ => text.trim_end_matches('/').to_string(),
    })
}

/// Where the dialog opens: the current folder, or its nearest existing parent.
pub fn start_dir(current: &Path, home: &Path) -> PathBuf {
    current.ancestors().find(|a| a.is_dir() && *a != Path::new("/")).map(Path::to_path_buf).unwrap_or_else(|| home.to_path_buf())
}

/// One folder dialog at a time on a worker thread; the result wakes the event loop.
#[derive(Default)]
pub struct FolderPicker {
    rx: Option<mpsc::Receiver<PickOutcome>>,
    pid: Arc<AtomicI32>,
}

impl FolderPicker {
    pub fn busy(&self) -> bool {
        self.rx.is_some()
    }

    /// Start the dialogs `cands`. `false` if one is already open or no thread could start.
    pub fn start(&mut self, cands: Vec<Vec<OsString>>, wake: Option<UnixStream>) -> bool {
        if self.busy() {
            return false;
        }
        let (tx, rx) = mpsc::channel();
        let pid = Arc::clone(&self.pid);
        let spawned = std::thread::Builder::new().name("nfua-hud-pick".into()).spawn(move || {
            let _ = tx.send(run_dialog(&cands, &pid));
            if let Some(mut w) = wake {
                let _ = w.write(&[1]);
            }
        });
        if spawned.is_ok() {
            self.rx = Some(rx);
        }
        spawned.is_ok()
    }

    /// The dialog's answer, once it has one.
    pub fn poll(&mut self) -> Option<PickOutcome> {
        let r = self.rx.as_ref()?.try_recv();
        match r {
            Ok(o) => {
                self.rx = None;
                Some(o)
            }
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.rx = None;
                Some(PickOutcome::Failed("worker stopped".into()))
            }
        }
    }

    /// Close a dialog that is still open (the settings window is going away).
    pub fn close(&self) {
        let pid = self.pid.swap(0, Ordering::SeqCst);
        if pid > 0 {
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nfua-hud-pick-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn script(dir: &Path, name: &str, body: &str) -> OsString {
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p.into_os_string()
    }

    #[test]
    fn dialogs_fall_through_until_one_answers() {
        let d = tmp("run");
        let pid = AtomicI32::new(0);
        let missing: Vec<OsString> = vec![d.join("no-such-dialog").into()];
        let broken = vec![script(&d, "broken", "exit 2")];
        let chosen = vec![script(&d, "chosen", "echo '/srv/My Clips'")];
        let cancel = vec![script(&d, "cancel", "exit 1")];
        assert_eq!(run_dialog(&[missing.clone(), chosen.clone()], &pid), PickOutcome::Chosen("/srv/My Clips".into()));
        assert_eq!(run_dialog(&[broken.clone(), chosen], &pid), PickOutcome::Chosen("/srv/My Clips".into()));
        assert_eq!(run_dialog(&[cancel, broken.clone()], &pid), PickOutcome::Cancelled, "cancel is final");
        assert_eq!(run_dialog(std::slice::from_ref(&missing), &pid), PickOutcome::NoPicker);
        assert!(matches!(run_dialog(&[missing, broken], &pid), PickOutcome::Failed(e) if e.contains("exit 2")));
        assert_eq!(pid.load(Ordering::SeqCst), 0);
        // The real command lines carry the start folder and the title.
        let c = candidates(Path::new("/srv/x"), "Pick");
        assert_eq!(c[0][..4], ["nfua-filedialog", "--folder", "--dir", "/srv/x"].map(OsString::from));
        assert!(c[1].contains(&OsString::from("--filename=/srv/x/")) && c[1].contains(&OsString::from("--directory")));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn picker_runs_off_the_ui_thread_and_wakes_the_loop() {
        let d = tmp("thread");
        let slow = vec![script(&d, "slow", "sleep 0.3; echo /srv/clips")];
        let (wake_rx, wake_tx) = UnixStream::pair().unwrap();
        let mut p = FolderPicker::default();
        let t0 = std::time::Instant::now();
        assert!(p.start(vec![slow.clone()], Some(wake_tx)));
        assert!(t0.elapsed() < std::time::Duration::from_millis(200), "start must not wait for the dialog");
        assert!(p.busy() && !p.start(vec![slow], None), "one dialog at a time");
        assert_eq!(p.poll(), None);
        let mut b = [0u8; 1];
        use std::io::Read as _;
        (&wake_rx).read_exact(&mut b).unwrap();
        // The byte is written after the answer was sent.
        assert_eq!(p.poll(), Some(PickOutcome::Chosen("/srv/clips".into())));
        assert!(!p.busy());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn chosen_folders_are_checked_and_stored_portably() {
        let home = tmp("home");
        let default_dir = home.join("Videos/NFUA Captures");
        std::fs::create_dir_all(&default_dir).unwrap();
        let clips = home.join("Game Clips");
        std::fs::create_dir_all(&clips).unwrap();
        assert_eq!(validate(&clips, &home, &default_dir), Ok("~/Game Clips".to_string()));
        assert_eq!(validate(&default_dir, &home, &default_dir), Ok(String::new()), "default folder = default");
        let file = home.join("f.txt");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(validate(&file, &home, &default_dir), Err(tr("it is not a folder")));
        assert_eq!(validate(&home.join("missing"), &home, &default_dir), Err(tr("it is not a folder")));
        assert_eq!(validate(Path::new("/usr/share"), &home, &default_dir), Err(tr("it is a system folder")));
        assert_eq!(validate(Path::new("/"), &home, &default_dir), Err(tr("it is a system folder")));
        assert_eq!(validate(Path::new("rel/dir"), &home, &default_dir), Err(tr("the path is not absolute")));
        assert_eq!(validate(Path::new("/tmp/a\nb"), &home, &default_dir), Err(tr("the path has control characters")));
        // Outside the home folder: stored as an absolute path.
        let outside = tmp("outside");
        assert_eq!(validate(&outside, &home, &default_dir), Ok(outside.display().to_string()));
        // Read-only folder (skipped as root, which can write anywhere).
        let ro = home.join("ro");
        std::fs::create_dir_all(&ro).unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        if unsafe { libc::geteuid() } != 0 {
            assert_eq!(validate(&ro, &home, &default_dir), Err(tr("it is not writable")));
        }
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(start_dir(&home.join("gone/deeper"), &home), home);
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
