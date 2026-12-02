//! `gio` command interface for GVfs devices (`mtp://`, `afc://`, `gphoto2://`) and volume monitors.

use crate::safety;
use crate::sha256::Sha256;
use std::env;
use std::fmt;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const LOCK_WORDS: &[&str] = &[
    "password protected",
    "passcode",
    "locked",
    "trust",
    "pair",
    "lockdown",
    "unlock",
];

#[derive(Debug, Clone)]
pub struct GioError {
    pub message: String,
    #[allow(dead_code)]
    pub rc: i32,
}

impl GioError {
    pub fn new(text: impl Into<String>, rc: i32) -> Self {
        let s = text.into();
        let trimmed = s.trim();
        let msg = if trimmed.is_empty() {
            format!("gio failed ({rc})")
        } else {
            trimmed.to_string()
        };
        Self { message: msg, rc }
    }

    pub fn is_locked(&self) -> bool {
        is_locked_text(&self.message)
    }
}

impl fmt::Display for GioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

pub fn is_locked_text(text: &str) -> bool {
    let low = text.to_ascii_lowercase();
    LOCK_WORDS.iter().any(|w| low.contains(w))
}

pub fn find_in_path(bin: &str) -> Option<String> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(bin);
        if cand.is_file() {
            if let Ok(meta) = std::fs::metadata(&cand) {
                use std::os::unix::fs::PermissionsExt;
                if meta.permissions().mode() & 0o111 != 0 {
                    return Some(cand.to_string_lossy().into_owned());
                }
            }
        }
    }
    None
}

pub fn command() -> Result<String, GioError> {
    if let Ok(c) = env::var("NFUA_IMPORT_GIO") {
        if !c.is_empty() {
            return Ok(c);
        }
    }
    if safety::in_harness() {
        return Err(GioError::new(
            "test harness without a stand-in gio ($NFUA_IMPORT_GIO): no real device is used",
            1,
        ));
    }
    find_in_path("gio").ok_or_else(|| GioError::new("the gio command is missing", 1))
}

fn wait_with_timeout(
    child: &mut std::process::Child,
    timeout: Duration,
    op: &str,
) -> Result<std::process::ExitStatus, GioError> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return Ok(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(GioError::new(
                        format!("gio {op} did not answer in {} s", timeout.as_secs()),
                        1,
                    ));
                }
                std::thread::sleep(Duration::from_millis(8));
            }
            Err(e) => return Err(GioError::new(format!("gio wait error: {e}"), 1)),
        }
    }
}

pub fn run_bytes(args: &[&str], timeout_secs: u64) -> Result<(i32, Vec<u8>, String), GioError> {
    let cmd = command()?;
    let mut child = Command::new(&cmd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| GioError::new(format!("gio could not start: {e}"), 1))?;

    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();

    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = out_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = err_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });

    let op = args.first().copied().unwrap_or("");
    let st = wait_with_timeout(&mut child, Duration::from_secs(timeout_secs), op)?;
    let stdout = out_handle.join().unwrap_or_default();
    let stderr_bytes = err_handle.join().unwrap_or_default();
    let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();
    let rc = st.code().unwrap_or(1);
    Ok((rc, stdout, stderr))
}

pub fn run_text(args: &[&str], timeout_secs: u64) -> Result<(i32, String, String), GioError> {
    let (rc, out, err) = run_bytes(args, timeout_secs)?;
    Ok((rc, String::from_utf8_lossy(&out).into_owned(), err))
}

pub fn scheme(uri: &str) -> String {
    match uri.split_once("://") {
        Some((s, _)) => s.to_ascii_lowercase(),
        None => String::new(),
    }
}

pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let h1 = (bytes[i + 1] as char).to_digit(16);
            let h2 = (bytes[i + 2] as char).to_digit(16);
            if let (Some(a), Some(b)) = (h1, h2) {
                out.push(((a << 4) | b) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn percent_encode_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        let keep = b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~');
        if keep {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

pub fn percent_encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        let keep = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if keep {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

pub fn host(uri: &str) -> String {
    let rest = match uri.split_once("://") {
        Some((_, r)) => r,
        None => uri,
    };
    let h = rest.split('/').next().unwrap_or("");
    percent_decode(h)
}

pub fn child(uri: &str, name: &str) -> String {
    format!("{}/{}", uri.trim_end_matches('/'), percent_encode_segment(name))
}

pub fn safe_name(name: &str) -> Result<String, String> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err(format!("unsafe file name: {name:?}"));
    }
    Ok(name.to_string())
}

pub fn basename(uri: &str) -> Result<String, String> {
    let trimmed = uri.trim_end_matches('/');
    let raw = trimmed.rsplit('/').next().unwrap_or(trimmed);
    let decoded = percent_decode(raw);
    safe_name(&decoded)
}

#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub struct MountEntry {
    pub kind: String,
    pub name: String,
    pub monitor: String,
    pub uri: String,
    pub activation_root: String,
    pub uuid: String,
    pub unix_device: String,
    pub drive: String,
    pub can_mount: bool,
    pub mounted: bool,
    pub removable: bool,
}

fn parse_header(line: &str) -> Option<(usize, &str, &str)> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    let rest = &line[indent..];
    for what in ["Drive", "Volume", "Mount"] {
        if let Some(after) = rest.strip_prefix(what) {
            if let Some(after_open) = after.strip_prefix('(') {
                if let Some((num, tail)) = after_open.split_once("):") {
                    if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) {
                        let name = tail.strip_prefix(' ').unwrap_or(tail);
                        return Some((indent, what, name));
                    }
                }
            }
        }
    }
    None
}

fn parse_type_monitor(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    let after = trimmed.strip_prefix("Type:")?.trim_start();
    let open = after.find('(')?;
    let rest = &after[open + 1..];
    let close = rest.find(')')?;
    let mon = &rest[..close];
    let mon = mon.strip_prefix("GProxyVolumeMonitor").unwrap_or(mon);
    Some(mon.to_string())
}

fn parse_id_line(line: &str) -> Option<(&str, &str)> {
    if !line.starts_with(' ') && !line.starts_with('\t') {
        return None;
    }
    let trimmed = line.trim();
    let (k, rest) = trimmed.split_once(':')?;
    if k.is_empty() || !k.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') {
        return None;
    }
    let v = rest.trim();
    if v.starts_with('\'') && v.ends_with('\'') && v.len() >= 2 {
        Some((k, &v[1..v.len() - 1]))
    } else {
        None
    }
}

fn parse_kv_line(line: &str) -> Option<(&str, &str)> {
    if !line.starts_with(' ') && !line.starts_with('\t') {
        return None;
    }
    let trimmed = line.trim();
    let (k, v) = trimmed.split_once('=')?;
    if k.is_empty() || !k.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
        return None;
    }
    Some((k, v.trim()))
}

pub fn parse_mounts(text: &str) -> Vec<MountEntry> {
    #[derive(Clone, Copy)]
    enum Cur {
        None,
        Drive,
        Entry(usize),
        MountOf(usize),
    }

    let mut out: Vec<MountEntry> = Vec::new();
    let mut drive_name = String::new();
    let mut drive_removable = false;
    let mut has_drive = false;
    let mut cur_vol: Option<usize> = None;
    let mut cur = Cur::None;

    for line in text.lines() {
        if let Some((indent, what, name)) = parse_header(line) {
            match what {
                "Drive" => {
                    drive_name = name.to_string();
                    drive_removable = false;
                    has_drive = true;
                    cur_vol = None;
                    cur = Cur::Drive;
                }
                "Volume" => {
                    if indent == 0 {
                        has_drive = false;
                        drive_name.clear();
                        drive_removable = false;
                    }
                    let idx = out.len();
                    out.push(MountEntry {
                        kind: "volume".into(),
                        name: name.to_string(),
                        drive: if has_drive { drive_name.clone() } else { String::new() },
                        removable: has_drive && drive_removable,
                        ..Default::default()
                    });
                    cur_vol = Some(idx);
                    cur = Cur::Entry(idx);
                }
                "Mount" => {
                    let (mname, uri) = match name.split_once(" -> ") {
                        Some((a, b)) => (a.trim(), b.trim()),
                        None => (name.trim(), ""),
                    };
                    if indent == 0 {
                        has_drive = false;
                        cur_vol = None;
                    }
                    if let (Some(vidx), true) = (cur_vol, indent > 0) {
                        out[vidx].uri = uri.to_string();
                        out[vidx].mounted = true;
                        cur = Cur::MountOf(vidx);
                    } else {
                        let idx = out.len();
                        out.push(MountEntry {
                            kind: "mount".into(),
                            name: mname.to_string(),
                            uri: uri.to_string(),
                            mounted: true,
                            ..Default::default()
                        });
                        cur = Cur::Entry(idx);
                    }
                }
                _ => {}
            }
            continue;
        }

        match cur {
            Cur::None => continue,
            Cur::Drive => {
                if let Some((k, v)) = parse_kv_line(line) {
                    if k == "is_removable" {
                        drive_removable = v == "1";
                    }
                }
            }
            Cur::Entry(idx) => {
                if let Some(mon) = parse_type_monitor(line) {
                    if out[idx].monitor.is_empty() {
                        out[idx].monitor = mon;
                    }
                    continue;
                }
                if let Some((k, v)) = parse_id_line(line) {
                    if k == "uuid" {
                        out[idx].uuid = v.to_string();
                    } else if k == "unix-device" {
                        out[idx].unix_device = v.to_string();
                    }
                    continue;
                }
                if let Some((k, v)) = parse_kv_line(line) {
                    match k {
                        "activation_root" => out[idx].activation_root = v.to_string(),
                        "uuid" if out[idx].uuid.is_empty() => out[idx].uuid = v.to_string(),
                        "can_mount" => out[idx].can_mount = v == "1",
                        _ => {}
                    }
                }
            }
            Cur::MountOf(idx) => {
                if let Some((k, v)) = parse_kv_line(line) {
                    if k == "default_location" && out[idx].uri.is_empty() {
                        out[idx].uri = v.to_string();
                    }
                }
            }
        }
    }

    for e in &mut out {
        if e.monitor.is_empty() {
            let probe = if !e.uri.is_empty() {
                &e.uri
            } else {
                &e.activation_root
            };
            e.monitor = match scheme(probe).as_str() {
                "mtp" => "MTP".into(),
                "afc" => "AFC".into(),
                "gphoto2" => "GPhoto2".into(),
                _ => String::new(),
            };
        }
    }

    out
}

pub fn mounts() -> Result<Vec<MountEntry>, GioError> {
    let (rc, out, err) = run_text(&["mount", "-li"], 30)?;
    if rc != 0 && out.trim().is_empty() {
        return Err(GioError::new(err, rc));
    }
    Ok(parse_mounts(&out))
}

pub fn mount(uri: &str) -> Result<(), GioError> {
    let (rc, out, err) = run_text(&["mount", uri], 60)?;
    if rc != 0 && !err.to_ascii_lowercase().contains("already mounted") {
        let msg = if err.trim().is_empty() { out } else { err };
        return Err(GioError::new(msg, rc));
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct DirEntry {
    pub uri: String,
    pub name: String,
    pub size: u64,
    pub is_dir: bool,
    pub mtime: Option<f64>,
}

pub fn list_dir(uri: &str) -> Result<Vec<DirEntry>, GioError> {
    let (rc, out, err) = run_text(
        &[
            "list",
            "-h",
            "-l",
            "-u",
            "-a",
            "standard::type,standard::size,time::modified",
            uri,
        ],
        120,
    )?;
    if rc != 0 {
        let msg = if err.trim().is_empty() { out } else { err };
        return Err(GioError::new(msg, rc));
    }
    let mut res = Vec::new();
    for line in out.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 3 || !parts[0].contains("://") {
            continue;
        }
        let u = parts[0];
        let Ok(name) = basename(u) else {
            continue;
        };
        let size = parts[1].trim().parse::<u64>().unwrap_or(0);
        let typ = parts[2].trim_matches(|c| c == '(' || c == ')');
        let mut mtime = None;
        for a in &parts[3..] {
            if let Some(v) = a.strip_prefix("time::modified=") {
                if let Ok(ts) = v.trim().parse::<i64>() {
                    mtime = Some(ts as f64);
                }
            }
        }
        res.push(DirEntry {
            uri: u.to_string(),
            name,
            size,
            is_dir: typ == "directory",
            mtime,
        });
    }
    Ok(res)
}

pub fn copy(src: &str, dest: &Path) -> Result<(), GioError> {
    let abs = if dest.is_absolute() {
        dest.to_path_buf()
    } else {
        env::current_dir()
            .unwrap_or_else(|_| Path::new("/").to_path_buf())
            .join(dest)
    };
    let dst_uri = format!("file://{}", percent_encode_path(&abs.to_string_lossy()));
    let (rc, out, err) = run_text(&["copy", "-T", "--preserve", src, &dst_uri], 1800)?;
    if rc != 0 {
        let msg = if err.trim().is_empty() { out } else { err };
        return Err(GioError::new(msg, rc));
    }
    if !dest.is_file() {
        let bn = dest
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        return Err(GioError::new(format!("gio copy ended but {bn} is not there"), 1));
    }
    Ok(())
}

pub fn remove(uri: &str) -> Result<(), GioError> {
    let (rc, out, err) = run_text(&["remove", uri], 120)?;
    if rc != 0 {
        let msg = if err.trim().is_empty() { out } else { err };
        return Err(GioError::new(msg, rc));
    }
    Ok(())
}

pub fn read(uri: &str) -> Result<Vec<u8>, GioError> {
    let (rc, out, err) = run_bytes(&["cat", uri], 600)?;
    if rc != 0 {
        return Err(GioError::new(err, rc));
    }
    Ok(out)
}

pub fn head(uri: &str, n: usize) -> Result<Vec<u8>, GioError> {
    let cmd = command()?;
    let mut child = Command::new(&cmd)
        .args(["cat", uri])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| GioError::new(format!("gio could not start: {e}"), 1))?;

    let mut data = Vec::with_capacity(n.min(262_144));
    if let Some(mut stdout) = child.stdout.take() {
        let mut take = stdout.by_ref().take(n as u64);
        let _ = take.read_to_end(&mut data);
    }
    let _ = child.kill();
    let _ = child.wait();
    Ok(data)
}

pub fn sha256(uri: &str) -> Result<String, GioError> {
    let cmd = command()?;
    let mut child = Command::new(&cmd)
        .args(["cat", uri])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| GioError::new(format!("gio could not start: {e}"), 1))?;

    let mut stderr = child.stderr.take();
    let err_thread = std::thread::spawn(move || {
        let mut b = Vec::new();
        if let Some(ref mut s) = stderr {
            let _ = s.read_to_end(&mut b);
        }
        String::from_utf8_lossy(&b).into_owned()
    });

    let mut hasher = Sha256::new();
    if let Some(mut stdout) = child.stdout.take() {
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            match stdout.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => hasher.update(&buf[..n]),
                Err(_) => break,
            }
        }
    }
    let st = wait_with_timeout(&mut child, Duration::from_secs(1800), "cat")?;
    let err = err_thread.join().unwrap_or_default();
    let rc = st.code().unwrap_or(1);
    if rc != 0 {
        return Err(GioError::new(err, rc));
    }
    Ok(hasher.finalize_hex())
}
