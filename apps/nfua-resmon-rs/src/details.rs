//! On-demand CPU-tab detail readers: systemd services, open handles, mapped modules,
//! wait chain analysis, and process tree children.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::procfs;
use crate::sampler::Proc;

const UNIT_DIRS_SYSTEM: &[&str] = &[
    "/etc/systemd/system",
    "/run/systemd/system",
    "/run/systemd/transient",
    "/usr/local/lib/systemd/system",
    "/usr/lib/systemd/system",
    "/lib/systemd/system",
];

fn desc_cache() -> &'static Mutex<HashMap<String, String>> {
    static CACHE: std::sync::OnceLock<Mutex<HashMap<String, String>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn unit_description(unit: &str) -> String {
    if let Ok(guard) = desc_cache().lock() {
        if let Some(d) = guard.get(unit) {
            return d.clone();
        }
    }
    let mut names = vec![unit.to_string()];
    if let Some((prefix, _)) = unit.split_once('@') {
        names.push(format!("{prefix}@.service"));
    }
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    let uid = unsafe { libc::getuid() };
    let mut dirs = vec![
        home.join(".config/systemd/user"),
        PathBuf::from("/etc/systemd/user"),
        PathBuf::from(format!("/run/user/{uid}/systemd/transient")),
        PathBuf::from("/usr/local/lib/systemd/user"),
        PathBuf::from("/usr/lib/systemd/user"),
    ];
    for d in UNIT_DIRS_SYSTEM {
        dirs.push(PathBuf::from(d));
    }
    let mut desc = String::new();
    'outer: for d in dirs {
        for n in &names {
            if let Some(text) = procfs::read_text(&d.join(n)) {
                for line in text.lines() {
                    if let Some(rest) = line.strip_prefix("Description=") {
                        desc = rest.trim().to_string();
                        break 'outer;
                    }
                }
            }
        }
    }
    if let Ok(mut guard) = desc_cache().lock() {
        guard.insert(unit.to_string(), desc.clone());
    }
    desc
}

#[derive(Debug, Clone)]
pub struct ServiceRow {
    pub name: String,
    pub unit: String,
    pub pid: u32,
    pub description: String,
    pub status: String,
    pub group: String,
    pub cpu: f64,
    pub cpu_avg: f64,
    pub image: String,
}

pub fn services(procs: &[&Proc]) -> Vec<ServiceRow> {
    let my_uid = unsafe { libc::getuid() };
    let mut rows = Vec::new();
    for pr in procs {
        if let Some(ref unit) = pr.unit {
            let name = unit.strip_suffix(".service").unwrap_or(unit).to_string();
            let status = if pr.status() != "Terminated" {
                "Running"
            } else {
                "Stopped"
            };
            let group = if pr.uid == Some(my_uid) && my_uid != 0 {
                "user"
            } else {
                "system"
            };
            rows.push(ServiceRow {
                name,
                unit: unit.clone(),
                pid: pr.pid,
                description: unit_description(unit),
                status: status.to_string(),
                group: group.to_string(),
                cpu: pr.cpu,
                cpu_avg: pr.cpu_avg,
                image: pr.image.clone(),
            });
        }
    }
    rows
}

pub fn handle_kind(target: &str) -> &'static str {
    if target.starts_with("socket:[") {
        "Socket"
    } else if target.starts_with("pipe:[") {
        "Pipe"
    } else if target.starts_with("anon_inode:") {
        if target.contains("event") {
            "Event"
        } else {
            "Anonymous"
        }
    } else if target.starts_with("/dev/") {
        "Device"
    } else if target.starts_with('/') {
        if Path::new(target).is_dir() {
            "Directory"
        } else {
            "File"
        }
    } else {
        "Other"
    }
}

#[derive(Debug, Clone)]
pub struct HandleRow {
    pub pid: u32,
    pub image: String,
    pub fd: i32,
    pub kind: String,
    pub name: String,
}

pub fn handles(pid: u32, image: &str, root: &Path) -> (Vec<HandleRow>, bool) {
    let fdd = root.join(pid.to_string()).join("fd");
    let Ok(rd) = fs::read_dir(&fdd) else {
        return (Vec::new(), true);
    };
    let mut entries: Vec<(i32, String)> = rd
        .flatten()
        .filter_map(|e| {
            let s = e.file_name().into_string().ok()?;
            let n = s.parse::<i32>().unwrap_or(0);
            Some((n, s))
        })
        .collect();
    entries.sort_by_key(|&(n, _)| n);

    let mut rows = Vec::with_capacity(entries.len());
    for (fd, fname) in entries {
        if let Ok(target) = fs::read_link(fdd.join(&fname)) {
            let t = target.to_string_lossy().into_owned();
            let kind = handle_kind(&t).to_string();
            rows.push(HandleRow {
                pid,
                image: image.to_string(),
                fd,
                kind,
                name: t,
            });
        }
    }
    (rows, false)
}

pub fn find_handles(
    query: &str,
    procs: &[&Proc],
    root: &Path,
    limit: usize,
) -> (Vec<HandleRow>, usize) {
    let needle = query.to_lowercase();
    let mut rows = Vec::new();
    let mut denied = 0usize;
    for pr in procs {
        let fdd = root.join(pr.pid.to_string()).join("fd");
        let Ok(rd) = fs::read_dir(&fdd) else {
            denied += 1;
            continue;
        };
        for entry in rd.flatten() {
            let Some(fname) = entry.file_name().into_string().ok() else {
                continue;
            };
            let Ok(target) = fs::read_link(fdd.join(&fname)) else {
                continue;
            };
            let t = target.to_string_lossy();
            if t.to_lowercase().contains(&needle) {
                let ts = t.into_owned();
                let kind = handle_kind(&ts).to_string();
                rows.push(HandleRow {
                    pid: pr.pid,
                    image: pr.image.clone(),
                    fd: fname.parse::<i32>().unwrap_or(0),
                    kind,
                    name: ts,
                });
                if rows.len() >= limit {
                    return (rows, denied);
                }
            }
        }
    }
    (rows, denied)
}

pub fn module_version(path: &str) -> String {
    let base = Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(path);
    // Pattern 1: `.so.1.2.3` at end
    if let Some(pos) = base.rfind(".so.") {
        let rest = &base[pos + 4..];
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit() || c == '.') && !rest.ends_with('.') {
            return rest.to_string();
        }
    }
    // Pattern 2: `-1.2.3.so`
    if let Some(so_pos) = base.find(".so") {
        let before = &base[..so_pos];
        if let Some(dash) = before.rfind('-') {
            let ver = &before[dash + 1..];
            if !ver.is_empty()
                && ver.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false)
                && ver.chars().all(|c| c.is_ascii_digit() || c == '.')
            {
                return ver.to_string();
            }
        }
    }
    String::new()
}

#[derive(Debug, Clone)]
pub struct ModuleRow {
    pub pid: u32,
    pub image: String,
    pub name: String,
    pub version: String,
    pub path: String,
    pub size: Option<u64>,
}

pub fn modules(pid: u32, image: &str, root: &Path) -> (Vec<ModuleRow>, bool) {
    let Some(raw) = procfs::read_all(&root.join(pid.to_string()).join("maps")) else {
        return (Vec::new(), true);
    };
    let text = String::from_utf8_lossy(&raw);
    let mut seen_order: Vec<(String, bool)> = Vec::new();
    let mut seen_set: HashSet<String> = HashSet::new();

    for line in text.lines() {
        let mut parts = line.splitn(6, |c: char| c.is_ascii_whitespace());
        let _addr = parts.next();
        let Some(perms) = parts.next() else { continue };
        let _off = parts.next();
        let _dev = parts.next();
        let _ino = parts.next();
        let Some(rest) = parts.next() else { continue };
        let path_raw = rest.trim();
        if !path_raw.starts_with('/')
            || path_raw.starts_with("/dev/")
            || path_raw.starts_with("/memfd:")
        {
            continue;
        }
        let (path, deleted) = match path_raw.strip_suffix(" (deleted)") {
            Some(p) => (p, true),
            None => (path_raw, false),
        };
        let bn = Path::new(path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if !bn.contains(".so") && !perms.contains('x') {
            continue;
        }
        if seen_set.insert(path.to_string()) {
            seen_order.push((path.to_string(), deleted));
        }
    }

    let mut rows = Vec::with_capacity(seen_order.len());
    for (path, deleted) in seen_order {
        let size = fs::metadata(&path).ok().map(|m| m.len());
        let name = Path::new(&path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&path)
            .to_string();
        let version = module_version(&path);
        let display_path = if deleted {
            format!("{path} (deleted)")
        } else {
            path
        };
        rows.push(ModuleRow {
            pid,
            image: image.to_string(),
            name,
            version,
            path: display_path,
            size,
        });
    }
    (rows, false)
}

fn syscall_name(nr: i64) -> String {
    match nr {
        0 => "read",
        1 => "write",
        7 => "poll",
        17 => "pread64",
        18 => "pwrite64",
        19 => "readv",
        20 => "writev",
        23 => "select",
        34 => "pause",
        35 => "nanosleep",
        42 => "connect",
        43 => "accept",
        45 => "recvfrom",
        47 => "recvmsg",
        61 => "wait4",
        72 => "fcntl",
        73 => "flock",
        128 => "rt_sigtimedwait",
        202 => "futex",
        230 => "clock_nanosleep",
        232 => "epoll_wait",
        247 => "waitid",
        270 => "pselect6",
        271 => "ppoll",
        281 => "epoll_pwait",
        288 => "accept4",
        435 => "clone3",
        441 => "epoll_pwait2",
        other => return format!("syscall {other}"),
    }
    .to_string()
}

fn is_fd_call(nr: i64) -> bool {
    matches!(nr, 0 | 1 | 17 | 18 | 19 | 20 | 42 | 43 | 45 | 47 | 72 | 73 | 288)
}

fn state_label(st: char) -> String {
    match st {
        'R' => "Running".into(),
        'S' => "Waiting (sleeping)".into(),
        'D' => "Waiting (disk / uninterruptible)".into(),
        'T' => "Suspended (stopped)".into(),
        't' => "Stopped by a debugger".into(),
        'Z' => "Ended (zombie)".into(),
        'X' => "Ended".into(),
        'I' => "Idle".into(),
        'P' => "Parked".into(),
        other => other.to_string(),
    }
}

#[derive(Debug, Clone)]
pub struct WaitThread {
    pub tid: u32,
    pub name: String,
    pub state: String,
    pub wchan: String,
    pub syscall: Option<String>,
    pub on: Option<String>,
    pub holders: Vec<(u32, String)>,
}

#[derive(Debug, Clone)]
pub struct WaitChainInfo {
    pub pid: u32,
    pub image: String,
    pub state: String,
    pub error: Option<String>,
    pub threads: Vec<WaitThread>,
    pub notes: Vec<String>,
}

fn pipe_holders(target: &str, root: &Path, skip_pid: u32) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    for pid in procfs::pids(root) {
        if pid == skip_pid {
            continue;
        }
        let fdd = root.join(pid.to_string()).join("fd");
        let Ok(rd) = fs::read_dir(&fdd) else { continue };
        for entry in rd.flatten() {
            if let Ok(link) = fs::read_link(entry.path()) {
                if link.to_string_lossy() == target {
                    let comm = procfs::read_small(&root.join(pid.to_string()).join("stat"), 4096)
                        .and_then(|b| procfs::parse_stat(&b))
                        .map(|s| s.comm)
                        .unwrap_or_else(|| "?".to_string());
                    out.push((pid, comm));
                    break;
                }
            }
        }
    }
    out
}

pub fn wait_chain(pid: u32, root: &Path) -> WaitChainInfo {
    let base = root.join(pid.to_string());
    let Some(st) = procfs::read_small(&base.join("stat"), 4096)
        .and_then(|b| procfs::parse_stat(&b))
    else {
        return WaitChainInfo {
            pid,
            image: String::new(),
            state: String::new(),
            error: Some("The process has ended.".into()),
            threads: Vec::new(),
            notes: Vec::new(),
        };
    };

    let mut tids: Vec<u32> = fs::read_dir(base.join("task"))
        .ok()
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
                .collect()
        })
        .unwrap_or_else(|| vec![pid]);
    tids.sort_unstable();

    let mut threads = Vec::new();
    let mut unreadable = 0usize;
    for tid in tids.into_iter().take(256) {
        let tb = base.join("task").join(tid.to_string());
        let Some(ts) = procfs::read_small(&tb.join("stat"), 4096)
            .and_then(|b| procfs::parse_stat(&b))
        else {
            continue;
        };
        let wchan_raw = procfs::read_small(&tb.join("wchan"), 256)
            .map(|b| String::from_utf8_lossy(&b).trim().to_string())
            .unwrap_or_default();
        let wchan = if wchan_raw == "0" {
            String::new()
        } else {
            wchan_raw
        };
        let mut sc_name = None;
        let mut on = None;
        let mut holders = Vec::new();
        match procfs::read_small(&tb.join("syscall"), 256) {
            None => unreadable += 1,
            Some(sc_raw) => {
                let s = String::from_utf8_lossy(&sc_raw);
                let p: Vec<&str> = s.split_whitespace().collect();
                if let Some(&first) = p.first() {
                    if first != "running" && first != "-1" {
                        if let Ok(nr) = first.parse::<i64>() {
                            sc_name = Some(syscall_name(nr));
                            if is_fd_call(nr) && p.len() > 1 {
                                let fd_hex = p[1].trim_start_matches("0x");
                                if let Ok(fd_num) = u64::from_str_radix(fd_hex, 16) {
                                    let target = fs::read_link(base.join("fd").join(fd_num.to_string()))
                                        .ok()
                                        .map(|l| l.to_string_lossy().into_owned())
                                        .unwrap_or_else(|| format!("fd {fd_num}"));
                                    if target.starts_with("pipe:[") || target.starts_with("socket:[") {
                                        holders = pipe_holders(&target, root, pid);
                                    }
                                    on = Some(target);
                                }
                            } else if nr == 61 && p.len() > 1 {
                                let arg_hex = p[1].trim_start_matches("0x");
                                if let Ok(child) = u64::from_str_radix(arg_hex, 16) {
                                    if child > 0 && child < (1u64 << 31) {
                                        on = Some(format!("child process {child}"));
                                    } else {
                                        on = Some("any child process".into());
                                    }
                                }
                            } else if nr == 202 {
                                on = Some("a lock (futex)".into());
                            }
                        }
                    }
                }
            }
        }
        threads.push(WaitThread {
            tid,
            name: ts.comm,
            state: state_label(ts.state),
            wchan,
            syscall: sc_name,
            on,
            holders,
        });
    }

    let mut notes = Vec::new();
    if unreadable > 0 {
        notes.push(format!(
            "The system call of {unreadable} thread(s) is not readable for a normal user \
             (kernel ptrace rules): only the state and the kernel wait point are shown."
        ));
    }
    if matches!(st.state, 'T' | 't') {
        notes.push("The process is suspended: Resume it to let it run again.".into());
    }

    WaitChainInfo {
        pid,
        image: st.comm,
        state: state_label(st.state),
        error: None,
        threads,
        notes,
    }
}

/// All descendants of `pid`, deepest-first (for End Process Tree).
pub fn children(procs: &HashMap<u32, Proc>, pid: u32) -> Vec<u32> {
    let mut kids: HashMap<u32, Vec<u32>> = HashMap::new();
    for p in procs.values() {
        if p.ended.is_none() {
            kids.entry(p.ppid).or_default().push(p.pid);
        }
    }
    let mut out = Vec::new();
    fn walk(x: u32, depth: usize, kids: &HashMap<u32, Vec<u32>>, out: &mut Vec<u32>) {
        if depth > 64 {
            return;
        }
        if let Some(list) = kids.get(&x) {
            for &c in list {
                walk(c, depth + 1, kids, out);
                out.push(c);
            }
        }
    }
    walk(pid, 0, &kids, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_module_version_and_handle_kind() {
        assert_eq!(module_version("/usr/lib/libc.so.6"), "6");
        assert_eq!(module_version("/usr/lib/libssl.so.3.1.2"), "3.1.2");
        assert_eq!(module_version("/usr/lib/libfoo-2.4.so"), "2.4");
        assert_eq!(module_version("/usr/bin/bash"), "");
        assert_eq!(handle_kind("socket:[123]"), "Socket");
        assert_eq!(handle_kind("pipe:[456]"), "Pipe");
        assert_eq!(handle_kind("anon_inode:[eventfd]"), "Event");
        assert_eq!(handle_kind("/dev/null"), "Device");
    }

    #[test]
    fn test_wait_chain_self() {
        let info = wait_chain(std::process::id(), &procfs::proc_root());
        assert!(info.error.is_none());
        assert!(!info.threads.is_empty());
    }
}
