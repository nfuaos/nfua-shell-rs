//! Keeps apps on their remembered outputs while the taskbar runs.
//!
//! PipeWire's session manager remembers the target of most streams by itself, but not of every app
//! and not once an output was missing. So while `app-routing.json` holds at least one route, one
//! `pactl subscribe` child reports new streams and outputs and the routes are applied again. No
//! routes, no child.

use std::env;
use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use nfua_common_rs::config::{self, FileSig};

use crate::routing;

/// `pactl` for the flyout's mixer: the stand-in of `NFUA_TASKBAR_PACTL`, else the real one, but
/// never the real one in a test, dry run or automated session.
pub fn mixer_pactl() -> Option<PathBuf> {
    if let Some(p) = env::var_os("NFUA_TASKBAR_PACTL").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(p));
    }
    (!cfg!(test) && !crate::config::is_dryrun()).then(|| PathBuf::from("pactl"))
}

/// What a `pactl subscribe` line (C locale) means for the remembered routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RouteEvent {
    /// A new stream appeared: route that one.
    Stream(i64),
    /// An output appeared or the default output changed: route everything again.
    Outputs,
}

/// Changes of existing streams are left alone, so moving a stream by hand elsewhere sticks.
fn classify_event(line: &str) -> Option<RouteEvent> {
    if let Some(n) = line.trim().strip_prefix("Event 'new' on sink-input #") {
        return n.parse().ok().map(RouteEvent::Stream);
    }
    (line.contains("'new' on sink #") || line.contains("'change' on server"))
        .then_some(RouteEvent::Outputs)
}

#[derive(Default)]
struct Shared {
    stop: bool,
    child: Option<Child>,
}

type SharedRef = Arc<(Mutex<Shared>, Condvar)>;

#[derive(Default)]
pub struct RouteWatcher {
    sig: Option<FileSig>,
    running: Option<SharedRef>,
}

impl RouteWatcher {
    /// Start or stop the watcher after the routes file changed; one `stat` when it did not.
    pub fn sync(&mut self) {
        let Some(pactl) = mixer_pactl() else {
            return;
        };
        let path = routing::routes_path();
        let sig = config::signature(&path);
        if sig == self.sig {
            return;
        }
        self.sig = sig;
        let wanted = !routing::load(&path).is_empty();
        if wanted && self.running.is_none() {
            self.running = start(pactl, path);
        } else if !wanted {
            self.stop();
        }
    }

    fn stop(&mut self) {
        if let Some(sh) = self.running.take() {
            let mut st = sh.0.lock().unwrap_or_else(|e| e.into_inner());
            st.stop = true;
            if let Some(ch) = st.child.as_mut() {
                let _ = ch.kill();
            }
            sh.1.notify_all();
        }
    }
}

impl Drop for RouteWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

fn start(pactl: PathBuf, path: PathBuf) -> Option<SharedRef> {
    let sh: SharedRef = Arc::default();
    let mine = Arc::clone(&sh);
    thread::Builder::new()
        .name("audio-routes".into())
        .spawn(move || watch(&pactl, &path, &mine))
        .ok()?;
    Some(sh)
}

fn subscribe(pactl: &Path) -> std::io::Result<Child> {
    let mut cmd = Command::new(pactl);
    cmd.arg("subscribe")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // SAFETY: `prctl` is async-signal-safe; the child dies with the watcher thread, so a killed
    // taskbar leaves no `pactl subscribe` behind.
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    cmd.spawn()
}

fn watch(pactl: &Path, path: &Path, sh: &SharedRef) {
    let (lock, wake) = &**sh;
    loop {
        let out = {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            if st.stop {
                return;
            }
            st.child = subscribe(pactl).ok();
            st.child.as_mut().and_then(|c| c.stdout.take())
        };
        if let Some(out) = out {
            routing::reapply(pactl, &routing::load(path), None);
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                match classify_event(&line) {
                    Some(RouteEvent::Stream(i)) => {
                        routing::reapply(pactl, &routing::load(path), Some(i));
                    }
                    Some(RouteEvent::Outputs) => {
                        routing::reapply(pactl, &routing::load(path), None);
                    }
                    None => {}
                }
            }
        }
        // The sound server went away (restart) or this watcher was stopped.
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut ch) = st.child.take() {
            let _ = ch.kill();
            let _ = ch.wait();
        }
        if !st.stop {
            let _ = wake.wait_timeout(st, Duration::from_secs(3));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_tests_never_reach_the_real_pactl() {
        if env::var_os("NFUA_TASKBAR_PACTL").is_none() {
            assert_eq!(mixer_pactl(), None);
        }
    }

    #[test]
    fn subscribe_lines_that_matter() {
        assert_eq!(
            classify_event("Event 'new' on sink-input #42"),
            Some(RouteEvent::Stream(42))
        );
        assert_eq!(classify_event("Event 'new' on sink #3"), Some(RouteEvent::Outputs));
        assert_eq!(classify_event("Event 'change' on server #0"), Some(RouteEvent::Outputs));
        for l in [
            "Event 'change' on sink-input #42",
            "Event 'remove' on sink-input #42",
            "Event 'change' on sink #3",
            "",
        ] {
            assert_eq!(classify_event(l), None, "{l}");
        }
    }
}
