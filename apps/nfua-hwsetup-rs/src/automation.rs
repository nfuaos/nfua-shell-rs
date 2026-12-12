//! Automation-session and test-harness safety gates (1:1 with `nfua_common.automation`
//! and `nfua_hwsetup.system.agent_ancestor_problem`).

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::ffi::CStr;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub const MAX_DEPTH: usize = 128;

pub const HARNESS_KEYS: &[&str] = &[
    "NFUA_HARNESS",
    "NFUA_COMMON_RESTART_TEST",
    "NFUA_COMMON_INSTALL_FENCE",
    "NFUA_HIDDEN_DISPLAY",
    "NFUA_TEST_NO_ROOT",
];

/// Map of environment variables (convenience type for pure, testable functions).
pub type EnvMap = BTreeMap<String, String>;

/// Snapshot current process environment into an `EnvMap`.
pub fn current_env() -> EnvMap {
    env::vars().collect()
}

/// Extra marker prefixes and session label loaded from `$NFUA_AUTOMATION_FILE` or
/// `/usr/share/nfua/automation.txt`. The built-in agent-session prefixes are always matched by
/// hash (see `agent_gate`), with or without a list.
pub fn automation_data() -> (Vec<String>, String) {
    let mut candidates = Vec::new();
    if let Ok(p) = env::var("NFUA_AUTOMATION_FILE") {
        if !p.is_empty() {
            candidates.push(PathBuf::from(p));
        }
    }
    candidates.push(PathBuf::from("/usr/share/nfua/automation.txt"));

    for cand in candidates {
        if let Ok(text) = fs::read_to_string(&cand) {
            let mut prefixes = Vec::new();
            let mut label = String::new();
            for line in text.lines() {
                let body = line.split('#').next().unwrap_or("").trim();
                if let Some(rest) = body.strip_prefix("prefix ") {
                    let p = rest.trim();
                    if !p.is_empty() {
                        prefixes.push(p.to_string());
                    }
                } else if let Some(rest) = body.strip_prefix("label ") {
                    let l = rest.trim();
                    if !l.is_empty() {
                        label = l.to_string();
                    }
                }
            }
            if !prefixes.is_empty() {
                return (
                    prefixes,
                    if label.is_empty() {
                        "automation session".to_string()
                    } else {
                        label
                    },
                );
            }
        }
    }
    (Vec::new(), "automation session".to_string())
}

/// A marker variable: built-in hashed agent-session prefix (by name), a neutral marker set to
/// anything but empty / `0`, or an extra plain prefix from the list.
fn is_marker(key: &[u8], value: &[u8], prefs: &[String]) -> bool {
    nfua_common_rs::agent_gate::is_agent_env_key(key)
        || nfua_common_rs::agent_gate::is_agent_env_pair(key, value)
        || prefs.iter().any(|p| key.starts_with(p.as_bytes()))
}

pub fn prefixes() -> Vec<String> {
    automation_data().0
}

pub fn label() -> String {
    automation_data().1
}

/// Sorted agent-session marker variable names in `env`.
pub fn keys(env_map: &EnvMap) -> Vec<String> {
    let prefs = prefixes();
    let mut out: Vec<String> = env_map
        .iter()
        .filter(|(k, v)| is_marker(k.as_bytes(), v.as_bytes(), &prefs))
        .map(|(k, _)| k.clone())
        .collect();
    out.sort();
    out
}

pub fn in_environ(env_map: &EnvMap) -> bool {
    !keys(env_map).is_empty()
}

/// Extract marker variable names from raw `/proc/<pid>/environ` bytes (NUL-separated).
pub fn env_keys(data: &[u8]) -> Vec<String> {
    let prefs = prefixes();
    let mut out = Vec::new();
    for entry in data.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let key_bytes = match entry.iter().position(|&b| b == b'=') {
            Some(pos) => &entry[..pos],
            None => entry,
        };
        let value = entry.get(key_bytes.len() + 1..).unwrap_or(b"");
        if is_marker(key_bytes, value, &prefs) {
            out.push(String::from_utf8_lossy(key_bytes).into_owned());
        }
    }
    out
}

fn bytes_marked(data: &[u8]) -> bool {
    let prefs = prefixes();
    data.split(|&b| b == 0).any(|entry| {
        if entry.is_empty() {
            return false;
        }
        let key = entry.split(|&b| b == b'=').next().unwrap_or(entry);
        let value = entry.get(key.len() + 1..).unwrap_or(b"");
        is_marker(key, value, &prefs)
    })
}

/// Canonicalize a path like Python's `os.path.realpath` (resolves symlinks where possible,
/// falls back to lexical normalization when the path does not exist yet).
pub fn realpath(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    // Walk up until an existing ancestor can be canonicalized, then re-append tail.
    let mut parts: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path.to_path_buf();
    loop {
        if let Ok(canon) = fs::canonicalize(&cur) {
            let mut res = canon;
            for p in parts.into_iter().rev() {
                res.push(p);
            }
            return lexical_normalize(&res);
        }
        match cur.file_name() {
            Some(name) => {
                parts.push(name.to_os_string());
                if !cur.pop() {
                    break;
                }
            }
            None => break,
        }
    }
    lexical_normalize(path)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(s) => out.push(s),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// Return the real home directory for `uid` from `/etc/passwd` via `getpwuid`.
pub fn home_of_uid(uid: u32) -> Option<PathBuf> {
    // SAFETY: `getpwuid` returns a pointer to static libc storage or null; we copy
    // `pw_dir` immediately into an owned `PathBuf`.
    unsafe {
        let pw = libc::getpwuid(uid as libc::uid_t);
        if pw.is_null() || (*pw).pw_dir.is_null() {
            return None;
        }
        let s = CStr::from_ptr((*pw).pw_dir).to_string_lossy().into_owned();
        Some(realpath(Path::new(&s)))
    }
}

pub fn real_home(env_map: &EnvMap) -> bool {
    let uid = nfua_common_rs::paths::real_uid();
    let Some(own) = home_of_uid(uid) else {
        return false;
    };
    let h = env_map
        .get("HOME")
        .filter(|s| !s.is_empty())
        .map(String::as_str)
        .unwrap_or("/nonexistent");
    realpath(Path::new(h)) == own
}

pub fn in_harness(env_map: &EnvMap) -> bool {
    HARNESS_KEYS
        .iter()
        .any(|k| env_map.get(*k).map(|v| !v.is_empty()).unwrap_or(false))
        || !real_home(env_map)
}

pub fn has_harness_key(env_map: &EnvMap) -> bool {
    HARNESS_KEYS
        .iter()
        .any(|k| env_map.get(*k).map(|v| !v.is_empty()).unwrap_or(false))
}

fn is_test_home(env_map: &EnvMap, euid: u32) -> bool {
    let home = env_map.get("HOME").map(String::as_str).unwrap_or("");
    if home.is_empty() {
        return false;
    }
    let real_h = realpath(Path::new(home));
    let mut uids = vec![nfua_common_rs::paths::real_uid(), euid];
    if let Some(su) = env_map.get("SUDO_UID").and_then(|s| s.parse::<u32>().ok()) {
        uids.push(su);
    }
    !uids
        .into_iter()
        .filter_map(home_of_uid)
        .any(|h| h == real_h)
}

/// Parse `(comm_bytes, ppid)` from `/proc/<pid>/stat` using the rightmost `)`.
pub fn parse_stat(stat_bytes: &[u8]) -> Option<(Vec<u8>, i32)> {
    let lp = stat_bytes.iter().position(|&b| b == b'(')?;
    let rp = stat_bytes.iter().rposition(|&b| b == b')')?;
    if rp < lp {
        return None;
    }
    let comm = stat_bytes[lp + 1..rp].to_vec();
    let rest = std::str::from_utf8(&stat_bytes[rp + 1..]).ok()?;
    let mut fields = rest.split_whitespace();
    let _state = fields.next()?;
    let ppid = fields.next()?.parse::<i32>().ok()?;
    Some((comm, ppid))
}

fn is_user_systemd(base: &Path) -> bool {
    let Ok(stat) = fs::read(base.join("stat")) else {
        return false;
    };
    let Some((comm, ppid)) = parse_stat(&stat) else {
        return false;
    };
    if ppid != 1 || comm != b"systemd" {
        return false;
    }
    let Ok(cmdline) = fs::read(base.join("cmdline")) else {
        return false;
    };
    let args: Vec<&[u8]> = cmdline.split(|&b| b == 0).collect();
    args.len() >= 2
        && (args[0] == b"/usr/lib/systemd/systemd" || args[0] == b"/lib/systemd/systemd")
        && args[1] == b"--user"
}

/// Root helper / caller tree walk (`nfua_common.automation.in_tree`).
/// Returns `Some(pid)` for marked process, `Some(-1)` on fail-closed error, `None` when clean.
pub fn in_tree(pid: i32, stop_pid: i32, proc_dir: &Path, max_depth: usize) -> Option<i32> {
    if pid <= 0 {
        return Some(-1);
    }
    let mut cur = pid;
    let mut seen: usize = 0;
    let euid = nfua_common_rs::paths::effective_uid();
    while cur > 1 && cur != stop_pid {
        if seen >= max_depth {
            return Some(-1);
        }
        seen += 1;
        let base = proc_dir.join(cur.to_string());
        let env_bytes = match fs::read(base.join("environ")) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && euid != 0 => {
                let Ok(meta) = fs::metadata(&base) else {
                    return Some(-1);
                };
                if meta.uid() != euid || is_user_systemd(&base) {
                    return None;
                }
                let Ok(stat) = fs::read(base.join("stat")) else {
                    return Some(-1);
                };
                let Some((_comm, ppid)) = parse_stat(&stat) else {
                    return Some(-1);
                };
                if ppid <= 1 {
                    return Some(-1);
                }
                cur = ppid;
                continue;
            }
            Err(_) => return Some(-1),
        };
        let Ok(stat) = fs::read(base.join("stat")) else {
            return Some(-1);
        };
        let Some((_comm, ppid)) = parse_stat(&stat) else {
            return Some(-1);
        };
        if bytes_marked(&env_bytes) {
            return Some(cur);
        }
        if ppid <= 0 {
            return Some(-1);
        }
        cur = ppid;
    }
    None
}

/// Non-root / pre-sudo ancestor walk matching `nfua_hwsetup.system.agent_ancestor_problem`.
pub fn agent_ancestor_problem(
    proc_dir: &Path,
    start_pid: Option<i32>,
    max_depth: usize,
) -> Option<String> {
    let mut pid = start_pid.unwrap_or_else(|| {
        // SAFETY: `getppid` is always safe.
        unsafe { libc::getppid() }
    });
    if pid <= 0 {
        return Some(format!("invalid parent pid {pid} (failing closed)"));
    }
    let uid = nfua_common_rs::paths::effective_uid();
    let mut seen = HashSet::new();
    while pid > 1 {
        if seen.contains(&pid) || seen.len() >= max_depth {
            return Some(format!(
                "parent chain loops or exceeds {max_depth} levels (failing closed)"
            ));
        }
        seen.insert(pid);
        let base = proc_dir.join(pid.to_string());
        match fs::read(base.join("environ")) {
            Ok(data) => {
                let hits = env_keys(&data);
                if let Some(hit) = hits.first() {
                    let name = fs::read_to_string(base.join("comm"))
                        .map(|s| s.trim().to_string())
                        .unwrap_or_else(|_| "?".to_string());
                    return Some(format!("parent {pid} ({name}) has {hit}"));
                }
            }
            Err(e) => {
                if uid == 0 {
                    return Some(format!(
                        "cannot read {}/environ ({e}): refusing (failing closed)",
                        base.display()
                    ));
                }
                if is_user_systemd(&base) {
                    return None;
                }
                let Ok(meta) = fs::metadata(&base) else {
                    return Some(format!(
                        "cannot inspect parent {pid} ({e}): refusing (failing closed)"
                    ));
                };
                if meta.uid() == uid {
                    return Some(format!(
                        "cannot read {}/environ ({e}): refusing (failing closed)",
                        base.display()
                    ));
                }
            }
        }
        let stat = match fs::read(base.join("stat")) {
            Ok(s) => s,
            Err(e) => {
                return Some(format!(
                    "cannot read parent of pid {pid} ({e}): refusing (failing closed)"
                ));
            }
        };
        let Some((_comm, ppid)) = parse_stat(&stat) else {
            return Some(format!(
                "cannot read parent of pid {pid} (ValueError): refusing (failing closed)"
            ));
        };
        if ppid <= 0 {
            return Some(format!(
                "invalid parent pid {ppid} for pid {pid} (failing closed)"
            ));
        }
        pid = ppid;
    }
    None
}

fn ancestor_problem_root(
    env_map: &EnvMap,
    euid: u32,
    proc_dir: &Path,
    start_pid: Option<i32>,
) -> Option<String> {
    let mut pid = start_pid.unwrap_or_else(|| {
        // SAFETY: `getppid` is always safe.
        unsafe { libc::getppid() }
    });
    let lenient = is_test_home(env_map, euid);
    let mut seen = HashSet::new();
    while pid > 1 {
        if seen.contains(&pid) || seen.len() > 4096 {
            return Some(format!("the parent chain of this process loops at pid {pid}"));
        }
        seen.insert(pid);
        let base = proc_dir.join(pid.to_string());
        let hit = match fs::read(base.join("environ")) {
            Ok(data) => env_keys(&data),
            Err(e) => {
                if lenient {
                    Vec::new()
                } else {
                    return Some(format!(
                        "cannot read {}/environ as root ({e}): refusing (fail closed)",
                        base.display()
                    ));
                }
            }
        };
        if let Some(first) = hit.first() {
            let name = fs::read_to_string(base.join("comm"))
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| "?".to_string());
            return Some(format!("parent {pid} ({name}) has {first}"));
        }
        let status = match fs::read_to_string(base.join("status")) {
            Ok(s) => s,
            Err(e) => {
                if lenient {
                    break;
                }
                return Some(format!(
                    "cannot read the parent of pid {pid} from {}/status as root ({e}): refusing (fail closed)",
                    base.display()
                ));
            }
        };
        let next_pid = status
            .lines()
            .find_map(|l| l.strip_prefix("PPid:"))
            .and_then(|rest| rest.trim().parse::<i32>().ok());
        match next_pid {
            Some(p) => pid = p,
            None => {
                if lenient {
                    break;
                }
                return Some(format!(
                    "cannot read the parent of pid {pid} from {}/status as root (StopIteration): refusing (fail closed)",
                    base.display()
                ));
            }
        }
    }
    None
}

/// Exact 1:1 port of `nfua_common.automation.session_problem`.
pub fn session_problem(
    env_map: &EnvMap,
    euid: Option<u32>,
    proc_dir: &Path,
    start_pid: Option<i32>,
) -> Option<String> {
    let euid = euid.unwrap_or_else(nfua_common_rs::paths::effective_uid);
    let marked = keys(env_map);
    let home = env_map.get("HOME").map(String::as_str).unwrap_or("");
    let lab = label();
    if euid == 0 {
        if let Some(first) = marked.first() {
            return Some(format!(
                "refusing to change the system as root from a {lab} ({first} set): the user runs \
                 root steps from their own session"
            ));
        }
        if let Some(why) = ancestor_problem_root(env_map, euid, proc_dir, start_pid) {
            return Some(format!(
                "refusing to change the system as root from a {lab}: {why}. The user runs root \
                 steps from their own session (a Desktop launcher)"
            ));
        }
        return None;
    }
    if marked.is_empty() {
        return None;
    }
    let own = home_of_uid(nfua_common_rs::paths::real_uid());
    if !home.is_empty() && own.as_deref() != Some(realpath(Path::new(home)).as_path()) {
        return None;
    }
    Some(format!(
        "refusing to change the real home from a {lab} ({} set, HOME={}): run it from the \
         user's own session or the coordinator's deploy (env -i), or with a test HOME",
        marked[0],
        if home.is_empty() { "unset" } else { home }
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_in_tree_and_ancestor_walk() {
        let dir = env::temp_dir().join(format!("nfua-hwsetup-auto-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mk = |pid: i32, ppid: i32, envb: &[u8]| {
            let p = dir.join(pid.to_string());
            fs::create_dir_all(&p).unwrap();
            fs::write(p.join("stat"), format!("{pid} (sh) S {ppid} 0 0")).unwrap();
            fs::write(p.join("environ"), envb).unwrap();
        };
        mk(10, 1, b"PATH=/bin\0");
        mk(11, 10, b"ANTIGRAVITY_AGENT=1\0");
        mk(12, 10, b"AGY_ACCOUNT=x\0");
        mk(13, 10, b"CLAUDE_X=1\0");
        mk(20, 21, b"PATH=/bin\0");
        mk(21, 20, b"PATH=/bin\0");
        mk(22, 0, b"PATH=/bin\0");

        assert_eq!(in_tree(10, 1, &dir, MAX_DEPTH), None);
        assert_eq!(in_tree(11, 1, &dir, MAX_DEPTH), Some(11));
        assert_eq!(in_tree(12, 1, &dir, MAX_DEPTH), Some(12));
        assert_eq!(in_tree(13, 1, &dir, MAX_DEPTH), Some(13));
        assert_eq!(in_tree(20, 1, &dir, MAX_DEPTH), Some(-1));
        assert_eq!(in_tree(22, 1, &dir, MAX_DEPTH), Some(-1));
        assert_eq!(in_tree(0, 1, &dir, MAX_DEPTH), Some(-1));
        assert_eq!(in_tree(-5, 1, &dir, MAX_DEPTH), Some(-1));

        assert!(agent_ancestor_problem(&dir, Some(10), MAX_DEPTH).is_none());
        assert!(agent_ancestor_problem(&dir, Some(11), MAX_DEPTH)
            .unwrap()
            .contains("ANTIGRAVITY_AGENT"));
        assert!(agent_ancestor_problem(&dir, Some(12), MAX_DEPTH)
            .unwrap()
            .contains("AGY_ACCOUNT"));
        assert!(agent_ancestor_problem(&dir, Some(20), MAX_DEPTH)
            .unwrap()
            .contains("loops"));
        assert!(agent_ancestor_problem(&dir, Some(22), MAX_DEPTH)
            .unwrap()
            .contains("invalid parent pid 0"));

        let _ = fs::remove_dir_all(&dir);
    }
}
