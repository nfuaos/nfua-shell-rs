//! Fast, zero-panic readers for `/proc` and `/sys`.
//!
//! Honors `$NFUA_RESMON_PROC`, `$NFUA_RESMON_SYS`, and `$NFUA_RESMON_DMI` for
//! stand-in trees during tests.

use std::collections::HashMap;
use std::env;
use std::ffi::CStr;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub const PF_KTHREAD: u64 = 0x0020_0000;
pub const GIB: u64 = 1u64 << 30;

pub const INTERPRETERS: &[&str] = &[
    "python", "perl", "ruby", "node", "bash", "sh", "dash", "java", "lua", "php",
];

pub fn clk_tck() -> f64 {
    static VAL: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *VAL.get_or_init(|| {
        let v = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if v > 0 { v as f64 } else { 100.0 }
    })
}

pub fn page_size() -> u64 {
    static VAL: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *VAL.get_or_init(|| {
        let v = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if v > 0 { v as u64 } else { 4096 }
    })
}

pub fn proc_root() -> PathBuf {
    env::var_os("NFUA_RESMON_PROC")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/proc"))
}

pub fn sys_root() -> PathBuf {
    env::var_os("NFUA_RESMON_SYS")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/sys"))
}

/// Read up to `limit` bytes from a small `/proc` or `/sys` file in a single read.
pub fn read_small(path: &Path, limit: usize) -> Option<Vec<u8>> {
    let mut f = File::open(path).ok()?;
    let mut buf = vec![0u8; limit];
    let n = f.read(&mut buf).ok()?;
    buf.truncate(n);
    Some(buf)
}

/// Read an entire `/proc` or `/sys` file (e.g. `maps`, `mounts`, `net/tcp`).
pub fn read_all(path: &Path) -> Option<Vec<u8>> {
    fs::read(path).ok()
}

pub fn read_text(path: &Path) -> Option<String> {
    let b = read_all(path)?;
    Some(String::from_utf8_lossy(&b).into_owned())
}

/// Enumerate numeric PID directories under `root`.
pub fn pids(root: &Path) -> Vec<u32> {
    let mut out = Vec::with_capacity(512);
    let Ok(rd) = fs::read_dir(root) else {
        return out;
    };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(s) = name.to_str() else { continue };
        let b = s.as_bytes();
        if !b.is_empty()
            && (b'1'..=b'9').contains(&b[0])
            && b.iter().all(|c| c.is_ascii_digit())
        {
            if let Ok(pid) = s.parse::<u32>() {
                out.push(pid);
            }
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct StatInfo {
    pub comm: String,
    pub state: char,
    pub ppid: u32,
    pub majflt: u64,
    pub utime: u64,
    pub stime: u64,
    pub nice: i32,
    pub threads: u32,
    pub start: u64,
    pub flags: u64,
}

/// Parse `/proc/<pid>/stat` safely even when `comm` contains spaces or parentheses.
pub fn parse_stat(b: &[u8]) -> Option<StatInfo> {
    if b.is_empty() {
        return None;
    }
    let l = b.iter().position(|&c| c == b'(')?;
    let r = b.iter().rposition(|&c| c == b')')?;
    if r <= l || r + 2 > b.len() {
        return None;
    }
    let comm = String::from_utf8_lossy(&b[l + 1..r]).into_owned();
    let rest = std::str::from_utf8(&b[r + 2..]).ok()?;
    let f: Vec<&str> = rest.split_whitespace().collect();
    if f.len() < 22 {
        return None;
    }
    let state = f[0].chars().next().unwrap_or('R');
    let ppid = f[1].parse::<i64>().ok()?.max(0) as u32;
    let flags = f[6].parse::<u64>().ok()?;
    let majflt = f[9].parse::<u64>().ok()?;
    let utime = f[11].parse::<u64>().ok()?;
    let stime = f[12].parse::<u64>().ok()?;
    let nice = f[16].parse::<i32>().ok()?;
    let threads = f[17].parse::<i64>().ok()?.max(0) as u32;
    let start = f[19].parse::<u64>().ok()?;
    Some(StatInfo {
        comm,
        state,
        ppid,
        majflt,
        utime,
        stime,
        nice,
        threads,
        start,
        flags,
    })
}

#[derive(Debug, Clone, Copy, Default)]
pub struct StatmInfo {
    pub ws: u64,
    pub share: u64,
    pub priv_bytes: u64,
    pub commit: u64,
}

/// Parse `/proc/<pid>/statm` (pages -> bytes; `commit = data + stack`).
pub fn parse_statm(b: &[u8]) -> Option<StatmInfo> {
    let s = std::str::from_utf8(b).ok()?;
    let f: Vec<&str> = s.split_whitespace().collect();
    if f.len() < 6 {
        return None;
    }
    let pg = page_size();
    let res = f[1].parse::<u64>().ok()?.saturating_mul(pg);
    let shared = f[2].parse::<u64>().ok()?.saturating_mul(pg);
    let data = f[5].parse::<u64>().ok()?.saturating_mul(pg);
    Some(StatmInfo {
        ws: res,
        share: shared,
        priv_bytes: res.saturating_sub(shared),
        commit: data,
    })
}

#[derive(Debug, Clone, Copy, Default)]
pub struct IoInfo {
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub cancelled_write_bytes: u64,
}

/// Parse `/proc/<pid>/io`.
pub fn parse_io(b: &[u8]) -> Option<IoInfo> {
    if b.is_empty() {
        return None;
    }
    let s = String::from_utf8_lossy(b);
    let mut info = IoInfo::default();
    let mut found = false;
    for line in s.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let val = v.trim().parse::<u64>().unwrap_or(0);
            match k.trim() {
                "read_bytes" => {
                    info.read_bytes = val;
                    found = true;
                }
                "write_bytes" => {
                    info.write_bytes = val;
                    found = true;
                }
                "cancelled_write_bytes" => {
                    info.cancelled_write_bytes = val;
                    found = true;
                }
                _ => {}
            }
        }
    }
    if found { Some(info) } else { None }
}

/// Parse NUL-separated `/proc/<pid>/cmdline`.
pub fn parse_cmdline(b: &[u8]) -> Vec<String> {
    if b.is_empty() {
        return Vec::new();
    }
    let mut trimmed = b;
    while trimmed.last() == Some(&0) {
        trimmed = &trimmed[..trimmed.len() - 1];
    }
    if trimmed.is_empty() {
        return Vec::new();
    }
    trimmed
        .split(|&c| c == 0)
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect()
}

/// Parse `Key: 123 kB` or `Key 123` lines (e.g. `/proc/meminfo`, `/proc/vmstat`).
pub fn parse_kv(b: &[u8], sep: char) -> HashMap<String, u64> {
    let mut d = HashMap::new();
    let s = String::from_utf8_lossy(b);
    for line in s.lines() {
        let Some((k, v)) = line.split_once(sep) else {
            continue;
        };
        let mut it = v.split_whitespace();
        let Some(num_s) = it.next() else { continue };
        let Ok(mut n) = num_s.parse::<u64>() else {
            continue;
        };
        if it.next() == Some("kB") {
            n = n.saturating_mul(1024);
        }
        d.insert(k.trim().to_string(), n);
    }
    d
}

/// Parse `cpu` / `cpuN` lines from `/proc/stat`.
pub fn parse_cpu_lines(b: &[u8]) -> Vec<(String, Vec<u64>)> {
    let mut out = Vec::new();
    let s = String::from_utf8_lossy(b);
    for line in s.lines() {
        if line.starts_with("cpu") {
            let mut it = line.split_whitespace();
            let Some(name) = it.next() else { continue };
            let nums: Vec<u64> = it.filter_map(|x| x.parse::<u64>().ok()).collect();
            if !nums.is_empty() {
                out.push((name.to_string(), nums));
            }
        }
    }
    out
}

/// `(busy, total)` jiffies for one `/proc/stat` cpu line (idle + iowait are idle).
pub fn cpu_busy_total(f: &[u64]) -> (u64, u64) {
    if f.is_empty() {
        return (0, 0);
    }
    let total: u64 = f.iter().take(8).copied().sum();
    let idle = f.get(3).copied().unwrap_or(0) + f.get(4).copied().unwrap_or(0);
    (total.saturating_sub(idle), total)
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DiskStatRaw {
    pub reads: u64,
    pub rd_sectors: u64,
    pub writes: u64,
    pub wr_sectors: u64,
    pub in_flight: u64,
    pub io_ticks_ms: u64,
    pub weighted_ms: u64,
}

/// Parse `/proc/diskstats`.
pub fn parse_diskstats(b: &[u8]) -> HashMap<String, DiskStatRaw> {
    let mut out = HashMap::new();
    let s = String::from_utf8_lossy(b);
    for line in s.lines() {
        let p: Vec<&str> = line.split_whitespace().collect();
        if p.len() < 14 {
            continue;
        }
        let Ok(reads) = p[3].parse::<u64>() else { continue };
        let Ok(rd_sectors) = p[5].parse::<u64>() else { continue };
        let Ok(writes) = p[7].parse::<u64>() else { continue };
        let Ok(wr_sectors) = p[9].parse::<u64>() else { continue };
        let Ok(in_flight) = p[11].parse::<u64>() else { continue };
        let Ok(io_ticks_ms) = p[12].parse::<u64>() else { continue };
        let Ok(weighted_ms) = p[13].parse::<u64>() else { continue };
        out.insert(
            p[2].to_string(),
            DiskStatRaw {
                reads,
                rd_sectors,
                writes,
                wr_sectors,
                in_flight,
                io_ticks_ms,
                weighted_ms,
            },
        );
    }
    out
}

/// Parse `/proc/net/dev` -> `{iface: (rx_bytes, tx_bytes)}`.
pub fn parse_netdev(b: &[u8]) -> HashMap<String, (u64, u64)> {
    let mut out = HashMap::new();
    let s = String::from_utf8_lossy(b);
    for line in s.lines().skip(2) {
        let Some((name, rest)) = line.split_once(':') else {
            continue;
        };
        let p: Vec<&str> = rest.split_whitespace().collect();
        if p.len() >= 9 {
            if let (Ok(rx), Ok(tx)) = (p[0].parse::<u64>(), p[8].parse::<u64>()) {
                out.insert(name.trim().to_string(), (rx, tx));
            }
        }
    }
    out
}

pub fn owner(path: &Path) -> Option<u32> {
    fs::metadata(path).ok().map(|m| m.uid())
}

pub fn user_name(uid: u32, cache: &mut HashMap<u32, String>) -> String {
    if let Some(name) = cache.get(&uid) {
        return name.clone();
    }
    let name = unsafe {
        let mut pwd = std::mem::zeroed::<libc::passwd>();
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let mut buf = vec![0u8; 4096];
        let rc = libc::getpwuid_r(
            uid,
            &mut pwd,
            buf.as_mut_ptr().cast(),
            buf.len(),
            &mut result,
        );
        if rc == 0 && !result.is_null() && !pwd.pw_name.is_null() {
            CStr::from_ptr(pwd.pw_name).to_string_lossy().into_owned()
        } else {
            uid.to_string()
        }
    };
    cache.insert(uid, name.clone());
    name
}

/// Image name matching `sampler.image_of`: basename of `exe` (stripping ` (deleted)`),
/// else basename of `argv[0]`, else `comm`.
pub fn image_of(comm: &str, cmdline: &[String], exe: &str) -> String {
    let mut base = if !exe.is_empty() {
        Path::new(exe)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
    } else {
        ""
    };
    if let Some(stripped) = base.strip_suffix(" (deleted)") {
        base = stripped;
    }
    if base.is_empty() {
        if let Some(arg0) = cmdline.first() {
            if !arg0.is_empty() {
                let first_tok = arg0.split(' ').next().unwrap_or("");
                base = Path::new(first_tok)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("");
            }
        }
    }
    if !base.is_empty() {
        base.to_string()
    } else {
        comm.to_string()
    }
}

fn is_interpreter(image: &str) -> bool {
    INTERPRETERS.iter().any(|p| image.starts_with(p))
}

/// Description column matching `sampler.description_of`.
pub fn description_of(
    image: &str,
    cmdline: &[String],
    desktop_names: &HashMap<String, String>,
) -> String {
    if cmdline.len() > 1 && is_interpreter(image) {
        let args = &cmdline[1..];
        let mut skip = false;
        for (i, a) in args.iter().enumerate() {
            if skip {
                skip = false;
                continue;
            }
            if matches!(a.as_str(), "-X" | "-W" | "-Q" | "-c") {
                skip = true;
                continue;
            }
            if a == "-m" && i + 1 < args.len() {
                return args[i + 1].clone();
            }
            if !a.is_empty() && !a.starts_with('-') {
                let p = Path::new(a);
                let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or(a);
                let dname = if a.contains('/') {
                    p.parent()
                        .and_then(|d| d.file_name())
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                } else {
                    ""
                };
                return if !dname.is_empty() {
                    format!("{dname}/{fname}")
                } else {
                    fname.to_string()
                };
            }
        }
    }
    if !is_interpreter(image) {
        if let Some(name) = desktop_names.get(image) {
            return name.clone();
        }
    }
    if cmdline.is_empty() {
        String::new()
    } else {
        let joined = cmdline.join(" ");
        joined.chars().take(120).collect()
    }
}

/// Extract systemd `.service` unit name from `/proc/<pid>/cgroup` v2 line (`0::/...`).
pub fn unit_of(cgroup_bytes: &[u8]) -> Option<String> {
    let s = String::from_utf8_lossy(cgroup_bytes);
    for line in s.lines() {
        if let Some(rest) = line.strip_prefix("0::") {
            let trimmed = rest.trim_matches('/');
            for part in trimmed.split('/').rev() {
                if part.ends_with(".service") && !part.starts_with("user@") {
                    return Some(part.to_string());
                }
            }
            return None;
        }
    }
    None
}

/// Build `{program basename: Name=}` from XDG `.desktop` files (read once).
pub fn desktop_index() -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut dirs = Vec::new();
    let data_home = env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/tmp"))
                .join(".local/share")
        });
    dirs.push(data_home.join("applications"));
    let data_dirs = env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".to_string());
    for d in data_dirs.split(':').filter(|s| !s.is_empty()) {
        dirs.push(PathBuf::from(d).join("applications"));
    }
    for d in dirs.into_iter().rev() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("desktop") {
                continue;
            }
            let Some(raw) = read_small(&path, 16384) else {
                continue;
            };
            let text = String::from_utf8_lossy(&raw);
            let sec = text.split("\n[").next().unwrap_or(&text);
            let mut name: Option<String> = None;
            let mut exe: Option<String> = None;
            for line in sec.lines() {
                if name.is_none() {
                    if let Some(rest) = line.strip_prefix("Name=") {
                        name = Some(rest.trim().to_string());
                    }
                }
                if exe.is_none() {
                    if let Some(rest) = line.strip_prefix("Exec=") {
                        let mut words: Vec<&str> = rest.split_whitespace().collect();
                        if words.first().copied() == Some("env") {
                            words = words[1..]
                                .iter()
                                .copied()
                                .filter(|x| !x.contains('='))
                                .collect();
                        }
                        if let Some(first) = words.first() {
                            if let Some(bn) = Path::new(first).file_name().and_then(|s| s.to_str()) {
                                exe = Some(bn.to_string());
                            }
                        }
                    }
                }
            }
            if let (Some(n), Some(e)) = (name, exe) {
                out.insert(e, n);
            }
        }
    }
    out
}

/// Round usable RAM up to estimated installed hardware RAM.
pub fn round_installed(mem_total: u64, blocks: u64) -> u64 {
    if mem_total == 0 {
        return 0;
    }
    let step = if mem_total >= 8 * GIB { 2 * GIB } else { GIB / 2 };
    let est = mem_total.div_ceil(step).saturating_mul(step);
    if blocks >= mem_total && blocks > 0 {
        est.min(blocks)
    } else {
        est
    }
}

/// Parse `Size:` lines from `dmidecode -t 17` output.
pub fn dmi_module_bytes(text: &str) -> u64 {
    let mut total = 0u64;
    for line in text.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("Size:") else {
            continue;
        };
        let p: Vec<&str> = rest.split_whitespace().collect();
        if p.len() >= 2 {
            let mult = match p[1] {
                "KB" => 1u64 << 10,
                "MB" => 1u64 << 20,
                "GB" => 1u64 << 30,
                "TB" => 1u64 << 40,
                _ => continue,
            };
            if let Ok(v) = p[0].parse::<u64>() {
                total = total.saturating_add(v.saturating_mul(mult));
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_stat_with_parens_and_spaces() {
        let line = b"1234 (my (weird) proc) S 1 1234 1234 0 -1 4194304 100 0 5 0 42 18 0 0 20 0 4 0 987654 1048576 256 18446744073709551615\n";
        let st = parse_stat(line).expect("parse_stat");
        assert_eq!(st.comm, "my (weird) proc");
        assert_eq!(st.state, 'S');
        assert_eq!(st.ppid, 1);
        assert_eq!(st.majflt, 5);
        assert_eq!(st.utime, 42);
        assert_eq!(st.stime, 18);
        assert_eq!(st.threads, 4);
        assert_eq!(st.start, 987654);
    }

    #[test]
    fn test_parse_stat_malformed_no_panic() {
        assert!(parse_stat(b"").is_none());
        assert!(parse_stat(b"123 (abc").is_none());
        assert!(parse_stat(b"123 (abc) R 1 2").is_none());
        assert!(parse_stat(&[0xff, 0xfe, b'(', 0x80, b')', b' ', b'R']).is_none());
    }

    #[test]
    fn test_parse_statm_and_io_and_kv() {
        let sm = parse_statm(b"1000 300 100 10 0 250 0\n").expect("statm");
        let pg = page_size();
        assert_eq!(sm.ws, 300 * pg);
        assert_eq!(sm.share, 100 * pg);
        assert_eq!(sm.priv_bytes, 200 * pg);
        assert_eq!(sm.commit, 250 * pg);

        let io = parse_io(b"rchar: 10\nread_bytes: 4096\nwrite_bytes: 8192\ncancelled_write_bytes: 1024\n").expect("io");
        assert_eq!(io.read_bytes, 4096);
        assert_eq!(io.write_bytes, 8192);
        assert_eq!(io.cancelled_write_bytes, 1024);

        let kv = parse_kv(b"MemTotal:       65761280 kB\nMemFree:        1048576 kB\n", ':');
        assert_eq!(kv.get("MemTotal"), Some(&(65761280 * 1024)));
        assert_eq!(kv.get("MemFree"), Some(&(1048576 * 1024)));
    }

    #[test]
    fn test_image_and_description() {
        let empty = HashMap::new();
        let cmd = vec!["python3".into(), "-u".into(), "/opt/demo/app.py".into()];
        assert_eq!(image_of("python3", &cmd, "/usr/bin/python3.14 (deleted)"), "python3.14");
        assert_eq!(description_of("python3.14", &cmd, &empty), "demo/app.py");
        assert_eq!(
            unit_of(b"0::/system.slice/NetworkManager.service\n").as_deref(),
            Some("NetworkManager.service")
        );
        assert_eq!(round_installed(64_220 * 1024 * 1024, 66 * GIB), 64 * GIB);
        assert_eq!(dmi_module_bytes("Size: 32 GB\nSize: No Module Installed\nSize: 32 GB\n"), 64 * GIB);
    }
}
