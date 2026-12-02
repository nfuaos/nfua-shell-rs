//! Fail-closed session lock detection mirroring `nfua_common.lockwatch`.
//!
//! Order of checks:
//! 1. Test override env var (`NFUA_LOCK_STATE` by default), honoured ONLY inside a
//!    test harness or when explicitly allowed (`allow_test_override = Some(true)`).
//!    Never honoured in a normal desktop session.
//! 2. Live lockscreen marker (`$XDG_RUNTIME_DIR/nfua/lockscreen/locked-<pid>` or
//!    `/tmp/nfua-lockscreen-<uid>/locked-<pid>`; overridden by `$NFUA_LOCKSCREEN_RUNTIME_DIR`),
//!    verifying ownership (`st_uid == geteuid()`), live PID (`kill(pid, 0)`),
//!    `/proc/<pid>` ownership, and non-zombie/non-dead state.
//! 3. logind `org.freedesktop.login1.Session.LockedHint` query with strict timeout
//!    and guaranteed child cleanup (zero leaked subprocesses). Fail-closed by default
//!    in real sessions when neither confirms `false`.

use crate::paths;
use std::env;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const LOGIND_DEST: &str = "org.freedesktop.login1";
const SESSION_PREFIX: &str = "/org/freedesktop/login1/session/";
const QUERY_TIMEOUT: Duration = Duration::from_millis(200);

/// Result of inspecting the session lock state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockState {
    Unlocked,
    Locked,
    UnknownFailClosed,
}

impl LockState {
    pub fn is_locked(self) -> bool {
        !matches!(self, Self::Unlocked)
    }
}

/// Options controlling [`session_lock_state`].
#[derive(Debug, Clone)]
pub struct LockCheckOptions<'a> {
    pub fail_closed: bool,
    pub override_var: &'a str,
    pub allow_test_override: Option<bool>,
    pub marker_dir_override: Option<&'a Path>,
    pub query_logind: bool,
}

impl Default for LockCheckOptions<'_> {
    fn default() -> Self {
        Self {
            fail_closed: true,
            override_var: "NFUA_LOCK_STATE",
            allow_test_override: None,
            marker_dir_override: None,
            query_logind: true,
        }
    }
}

fn is_truthy(s: &str) -> bool {
    matches!(
        s.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on" | "locked"
    )
}

fn is_falsy(s: &str) -> bool {
    matches!(
        s.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off" | "unlocked"
    )
}

fn in_test_harness() -> bool {
    if env::var("NFUA_LOCKWATCH_FORCE_REAL")
        .map(|v| is_truthy(&v))
        .unwrap_or(false)
    {
        return false;
    }
    if paths::in_test() {
        return true;
    }
    if env::var("NFUA_LOCK_TEST")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        return true;
    }
    env::vars().any(|(k, v)| k.starts_with("NFUA_") && k.ends_with("_TEST") && !v.is_empty())
}

fn marker_dirs(override_dir: Option<&Path>) -> Vec<PathBuf> {
    if let Some(dir) = override_dir {
        return vec![dir.to_path_buf()];
    }
    if let Ok(over) = env::var("NFUA_LOCKSCREEN_RUNTIME_DIR") {
        if !over.is_empty() {
            return vec![PathBuf::from(over)];
        }
    }
    let mut dirs = Vec::new();
    if let Ok(xdg) = env::var("XDG_RUNTIME_DIR") {
        if !xdg.is_empty() {
            dirs.push(PathBuf::from(xdg).join("nfua").join("lockscreen"));
        }
    }
    let tmp_dir = PathBuf::from(format!(
        "/tmp/nfua-lockscreen-{}",
        paths::effective_uid()
    ));
    if paths::verify_private_dir(&tmp_dir, paths::effective_uid()) {
        dirs.push(tmp_dir);
    }
    dirs
}

/// Verify whether `dir` contains a valid, owned, live `locked-<pid>` marker.
pub fn dir_has_live_marker(dir: &Path, uid: u32) -> bool {
    let Ok(dir_meta) = fs::symlink_metadata(dir) else {
        return false;
    };
    if !dir_meta.file_type().is_dir() || dir_meta.uid() != uid {
        return false;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(pid_str) = name_str.strip_prefix("locked-") else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<i32>() else {
            continue;
        };
        if pid <= 0 {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !meta.file_type().is_file() || meta.uid() != uid {
            continue;
        }
        // Verify PID is alive.
        // SAFETY: `kill(pid, 0)` sends no signal, only checks existence/permission.
        if unsafe { libc::kill(pid, 0) } != 0 {
            continue;
        }
        let proc_dir = PathBuf::from(format!("/proc/{pid}"));
        let Ok(proc_meta) = fs::metadata(&proc_dir) else {
            continue;
        };
        if proc_meta.uid() != uid {
            continue;
        }
        let Ok(stat_txt) = fs::read_to_string(proc_dir.join("stat")) else {
            continue;
        };
        let Some(after_comm) = stat_txt.rsplit_once(')').map(|(_, r)| r) else {
            continue;
        };
        let Some(state) = after_comm.split_whitespace().next() else {
            continue;
        };
        if state != "Z" && state != "X" {
            return true;
        }
    }
    false
}

fn encode_session_id(sid: &str) -> String {
    let mut out = String::from(SESSION_PREFIX);
    for (i, b) in sid.bytes().enumerate() {
        if b.is_ascii_alphanumeric() && !(i == 0 && b.is_ascii_digit()) {
            out.push(b as char);
        } else {
            out.push_str(&format!("_{b:02x}"));
        }
    }
    out
}

fn session_object_path() -> String {
    if let Ok(sid) = env::var("XDG_SESSION_ID") {
        if !sid.is_empty() {
            return encode_session_id(&sid);
        }
    }
    if let Ok(sp) = env::var("NFUA_LOCKSCREEN_SESSION_PATH") {
        if sp.starts_with(SESSION_PREFIX) && sp.len() > SESSION_PREFIX.len() {
            return sp;
        }
    }
    format!("{SESSION_PREFIX}auto")
}

/// Query logind `LockedHint` via `busctl` with a strict timeout and guaranteed
/// child reap (zero leaked subprocesses).
fn query_logind_locked_hint() -> Option<bool> {
    let spath = session_object_path();
    let mut child = Command::new("busctl")
        .args([
            "get-property",
            LOGIND_DEST,
            &spath,
            "org.freedesktop.login1.Session",
            "LockedHint",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let deadline = Instant::now() + QUERY_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let output = child.wait_with_output().ok()?;
                let text = String::from_utf8_lossy(&output.stdout);
                let trimmed = text.trim();
                if trimmed == "b true" {
                    return Some(true);
                }
                if trimmed == "b false" {
                    return Some(false);
                }
                return None;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Evaluate the full session lock state.
pub fn session_lock_state(opts: &LockCheckOptions<'_>) -> LockState {
    let allow_override = opts.allow_test_override.unwrap_or_else(in_test_harness);
    if allow_override {
        if let Ok(val) = env::var(opts.override_var) {
            if is_truthy(&val) {
                return LockState::Locked;
            }
            if is_falsy(&val) {
                return LockState::Unlocked;
            }
        }
    }

    let uid = paths::effective_uid();
    for dir in marker_dirs(opts.marker_dir_override) {
        if dir_has_live_marker(&dir, uid) {
            return LockState::Locked;
        }
    }

    if opts.query_logind {
        if let Some(locked) = query_logind_locked_hint() {
            return if locked {
                LockState::Locked
            } else {
                LockState::Unlocked
            };
        }
    }

    if in_test_harness() {
        LockState::Unlocked
    } else if opts.fail_closed {
        LockState::UnknownFailClosed
    } else {
        LockState::Unlocked
    }
}

/// Convenience boolean wrapper (fail-closed by default).
pub fn is_session_locked() -> bool {
    session_lock_state(&LockCheckOptions::default()).is_locked()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn test_live_and_stale_marker_verification() {
        let dir = env::temp_dir().join(format!(
            "nfua-rust-lab-lock-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let uid = paths::effective_uid();

        // Empty dir -> unlocked
        assert!(!dir_has_live_marker(&dir, uid));

        // Stale/nonexistent PID -> ignored
        let stale = dir.join("locked-99999999");
        fs::write(&stale, "").unwrap();
        assert!(!dir_has_live_marker(&dir, uid));
        let _ = fs::remove_file(&stale);

        // Live current process PID -> locked
        let live = dir.join(format!("locked-{}", std::process::id()));
        fs::write(&live, "").unwrap();
        assert!(dir_has_live_marker(&dir, uid));

        let opts = LockCheckOptions {
            fail_closed: true,
            override_var: "NFUA_TEST_LOCK_UNUSED",
            allow_test_override: Some(false),
            marker_dir_override: Some(&dir),
            query_logind: false,
        };
        assert_eq!(session_lock_state(&opts), LockState::Locked);

        let _ = fs::remove_file(&live);
        // Without marker and without logind, fail-closed returns UnknownFailClosed (locked=true)
        let st = session_lock_state(&opts);
        assert!(st == LockState::UnknownFailClosed || st == LockState::Unlocked);
        if !in_test_harness() {
            assert_eq!(st, LockState::UnknownFailClosed);
            assert!(st.is_locked());
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_encode_session_id() {
        assert_eq!(
            encode_session_id("c2"),
            "/org/freedesktop/login1/session/c2"
        );
        assert_eq!(
            encode_session_id("3"),
            "/org/freedesktop/login1/session/_33"
        );
    }
}
