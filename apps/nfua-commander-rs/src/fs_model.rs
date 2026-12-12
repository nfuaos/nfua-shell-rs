//! Filesystem listing, natural sorting, volume/mount telemetry, dual-pane state,
//! tabs, directory history, and non-blocking async copy/move/trash/delete engine.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::CString;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nfua_common_rs::i18n;
use nfua_common_rs::paths::{self, XdgKind};

use crate::archive::ArchiveVfs;

/// Read / write ends of the background-wake pipe (`-1` until [`init_main_loop_wake`]).
/// Worker threads (folder scans, folder sizes, file operations) write one byte after they
/// hand a result to the main loop, so the loop can sleep in `poll(2)` without a timeout.
static WAKE_RX: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
static WAKE_TX: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// Create the background-wake pipe once; returns its read end (or `-1` if unavailable).
pub fn init_main_loop_wake() -> i32 {
    let rx = WAKE_RX.load(AtomicOrdering::SeqCst);
    if rx >= 0 {
        return rx;
    }
    let mut fds = [-1i32; 2];
    // SAFETY: `fds` is a valid 2-element array for pipe2(2).
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
        return -1;
    }
    WAKE_TX.store(fds[1], AtomicOrdering::SeqCst);
    WAKE_RX.store(fds[0], AtomicOrdering::SeqCst);
    fds[0]
}

/// Wake the main loop (no-op before [`init_main_loop_wake`]; a full pipe already wakes it).
pub fn wake_main_loop() {
    let fd = WAKE_TX.load(AtomicOrdering::SeqCst);
    if fd >= 0 {
        let b = 1u8;
        // SAFETY: non-blocking write of one byte from a valid buffer.
        unsafe {
            libc::write(fd, (&b as *const u8).cast(), 1);
        }
    }
}

/// Empty the wake pipe after `poll(2)` reported it readable.
pub fn drain_main_loop_wake() {
    let fd = WAKE_RX.load(AtomicOrdering::SeqCst);
    if fd < 0 {
        return;
    }
    let mut buf = [0u8; 64];
    // SAFETY: non-blocking reads into a valid buffer until the pipe is empty.
    while unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
}

pub const ARCHIVE_EXTS: &[&str] = &[
    ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tgz", ".tbz2", ".tbz", ".txz", ".tzst", ".tar",
    ".zip", ".7z", ".rar", ".iso", ".cab", ".gz", ".bz2", ".xz", ".zst", ".cbz", ".cbr", ".jar",
    ".apk", ".epub", ".whl", ".deb", ".rpm",
];

pub const PLAIN_ARCHIVE_EXTS: &[&str] = &[
    ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tgz", ".tbz2", ".tbz", ".txz", ".tzst", ".tar",
    ".zip", ".7z", ".rar", ".iso", ".cab", ".gz", ".bz2", ".xz", ".zst",
];

const SYSTEM_HIDDEN: &[&str] = &[
    "$recycle.bin",
    "system volume information",
    "desktop.ini",
    "thumbs.db",
    "pagefile.sys",
    "hiberfil.sys",
    "swapfile.sys",
    "dumpstack.log.tmp",
    "$winreagent",
];

const NETWORK_FS: &[&str] = &[
    "cifs",
    "smb3",
    "smbfs",
    "nfs",
    "nfs4",
    "fuse.sshfs",
    "davfs",
    "fuse.rclone",
    "9p",
    "ceph",
];

const SKIP_FS: &[&str] = &[
    "tmpfs",
    "squashfs",
    "overlay",
    "devtmpfs",
    "efivarfs",
    "ramfs",
    "proc",
    "sysfs",
    "fuse.portal",
    "fuse.snapfuse",
    "autofs",
    "nsfs",
    "fusectl",
    "tracefs",
    "cgroup",
    "cgroup2",
    "devpts",
    "mqueue",
    "hugetlbfs",
    "debugfs",
    "securityfs",
    "pstore",
    "bpf",
    "configfs",
    "binfmt_misc",
    "rpc_pipefs",
    "fuse.gvfsd-fuse",
    "fuse.xdg-desktop-portal",
];

const SKIP_MOUNTS: &[&str] = &[
    "/snap",
    "/boot",
    "/run/user",
    "/var/snap",
    "/sys",
    "/proc",
    "/dev",
    "/run/credentials",
    "/run/lock",
    "/var/lib",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Side {
    Left,
    Right,
}

impl Side {
    pub fn as_str(self) -> &'static str {
        match self {
            Side::Left => "left",
            Side::Right => "right",
        }
    }

    pub fn other(self) -> Self {
        match self {
            Side::Left => Side::Right,
            Side::Right => Side::Left,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub base: String,
    pub ext: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub is_link: bool,
    pub size: u64,
    pub mtime: i64,
    pub hidden: bool,
    pub up: bool,
    pub executable: bool,
    pub dir_size: i64, // -1 = unknown, -2 = calculating, >=0 = known bytes
    pub archive_inner: Option<String>,
}

impl Entry {
    pub fn new(
        name: String,
        path: PathBuf,
        is_dir: bool,
        is_link: bool,
        size: u64,
        mtime: i64,
        flags: (bool, bool, bool),
    ) -> Self {
        let (hidden, up, executable) = flags;
        let (base, ext) = if is_dir || up {
            (name.clone(), String::new())
        } else if let Some((b, e)) = name.rsplit_once('.') {
            if !b.is_empty() && !e.contains('/') {
                (b.to_string(), e.to_string())
            } else {
                (name.clone(), String::new())
            }
        } else {
            (name.clone(), String::new())
        };
        Self {
            name,
            base,
            ext,
            path,
            is_dir,
            is_link,
            size,
            mtime,
            hidden,
            up,
            executable,
            dir_size: -1,
            archive_inner: None,
        }
    }

    pub fn display_cells(&self, dir_in_ext: bool, region: &RegionFormat) -> [String; 4] {
        if self.up {
            if dir_in_ext {
                ["[..]".into(), "<DIR>".into(), String::new(), String::new()]
            } else {
                ["[..]".into(), String::new(), "<DIR>".into(), String::new()]
            }
        } else if self.is_dir {
            let tag = if self.is_link { "<LNK>" } else { "<DIR>" };
            let date = if self.mtime != 0 {
                region.fmt_date(self.mtime)
            } else {
                String::new()
            };
            let size_s = if self.dir_size >= 0 {
                Some(region.fmt_num(self.dir_size as u64))
            } else if self.dir_size == -2 {
                Some("…".to_string())
            } else {
                None
            };
            let name = format!("[{}]", display_name(&self.name));
            if dir_in_ext {
                [name, tag.into(), size_s.unwrap_or_default(), date]
            } else {
                [name, String::new(), size_s.unwrap_or_else(|| tag.into()), date]
            }
        } else {
            let date = if self.mtime != 0 {
                region.fmt_date(self.mtime)
            } else {
                String::new()
            };
            [
                display_name(&self.base),
                display_name(&self.ext),
                region.fmt_num(self.size),
                date,
            ]
        }
    }
}

pub fn display_name(name: &str) -> String {
    if name.chars().all(|c| !c.is_control()) {
        return name.to_string();
    }
    name.chars()
        .map(|c| match c {
            '\n' | '\r' | '\t' => '␣',
            c if c.is_control() => '?',
            c => c,
        })
        .collect()
}

pub fn is_archive(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    ARCHIVE_EXTS.iter().any(|ext| low.ends_with(ext))
}

pub fn is_plain_archive(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    PLAIN_ARCHIVE_EXTS.iter().any(|ext| low.ends_with(ext))
}

pub fn is_hidden_name(name: &str) -> bool {
    if name.starts_with('.') {
        return true;
    }
    if let Some(first) = name.as_bytes().first() {
        if matches!(
            first,
            b'$' | b's' | b'S' | b'd' | b'D' | b't' | b'T' | b'p' | b'P' | b'h' | b'H'
        ) {
            let low = name.to_ascii_lowercase();
            return SYSTEM_HIDDEN.contains(&low.as_str());
        }
    }
    false
}

/// Normalize string for Ukrainian/Cyrillic + case-insensitive collation.
fn norm_char(c: char, out: &mut String) {
    for lc in c.to_lowercase() {
        match lc {
            'ґ' => {
                out.push('г');
                out.push('\u{ffff}');
            }
            'є' => {
                out.push('е');
                out.push('\u{ffff}');
            }
            'і' => {
                out.push('и');
                out.push('\u{fffe}');
            }
            'ї' => {
                out.push('и');
                out.push('\u{ffff}');
            }
            other => out.push(other),
        }
    }
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum NatPart {
    Text(String),
    Num(u128, usize),
}

fn natural_key(name: &str, natural: bool) -> Vec<NatPart> {
    let mut norm = String::with_capacity(name.len());
    for c in name.chars() {
        norm_char(c, &mut norm);
    }
    if !natural || !norm.bytes().any(|b| b.is_ascii_digit()) {
        return vec![NatPart::Text(norm)];
    }
    let mut out = Vec::new();
    let bytes = norm.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            let slice = &norm[start..i];
            let val = slice.parse::<u128>().unwrap_or(u128::MAX);
            out.push(NatPart::Num(val, slice.len()));
        } else {
            let start = i;
            while i < bytes.len() && !bytes[i].is_ascii_digit() {
                i += 1;
            }
            out.push(NatPart::Text(norm[start..i].to_string()));
        }
    }
    out
}

pub fn cmp_names(a: &str, b: &str, natural: bool) -> Ordering {
    natural_key(a, natural)
        .cmp(&natural_key(b, natural))
        .then_with(|| a.cmp(b))
}

/// Glob matching supporting `*`, `?`, and case-insensitive matching.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_pi, mut star_ti) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DateOrder {
    Dmy(char),
    Mdy(char),
    Ymd(char),
}

/// Shell-wide regional number & date formatting, matching `nfua_common/fmt.py` 1:1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegionFormat {
    pub group: String,
    pub decimal: String,
    pub date_order: DateOrder,
    pub twelve_hour: bool,
}

impl Default for RegionFormat {
    fn default() -> Self {
        Self::uk_ua()
    }
}

impl RegionFormat {
    /// Shell-wide region settings file (`$NFUA_SHELL_REGION_FILE` or `<config>/nfua/shell/region.json`).
    pub fn config_file() -> PathBuf {
        env::var("NFUA_SHELL_REGION_FILE")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                paths::xdg_base(XdgKind::Config)
                    .join("nfua")
                    .join("shell")
                    .join("region.json")
            })
    }

    pub fn uk_ua() -> Self {
        Self {
            group: " ".to_string(),
            decimal: ",".to_string(),
            date_order: DateOrder::Dmy('.'),
            twelve_hour: false,
        }
    }

    pub fn en_us() -> Self {
        Self {
            group: ",".to_string(),
            decimal: ".".to_string(),
            date_order: DateOrder::Mdy('/'),
            twelve_hour: false,
        }
    }

    pub fn for_locales(
        num_loc: &str,
        date_loc: &str,
        clock: &str,
        group_over: &str,
        dec_over: &str,
        date_short_over: &str,
    ) -> Self {
        let nl = num_loc.split('.').next().unwrap_or(num_loc).split('@').next().unwrap_or("");
        let dl = date_loc.split('.').next().unwrap_or(date_loc).split('@').next().unwrap_or("");

        let (mut group, mut decimal) = match nl {
            "en_US" | "en_GB" | "en_AU" | "en_CA" | "en_NZ" | "en_IE" | "ja_JP" | "zh_CN"
            | "zh_TW" | "ko_KR" => (",".to_string(), ".".to_string()),
            "C" | "POSIX" | "" => (" ".to_string(), ".".to_string()),
            l if l.starts_with("de_")
                || l.starts_with("tr_")
                || l.starts_with("da_")
                || l.starts_with("nl_")
                || l.starts_with("es_")
                || l.starts_with("it_")
                || l.starts_with("pt_")
                || l.starts_with("el_")
                || l.starts_with("ro_")
                || l.starts_with("sr_")
                || l.starts_with("hr_")
                || l.starts_with("sl_") =>
            {
                (".".to_string(), ",".to_string())
            }
            // uk_UA, fr_*, pl_*, cs_*, sk_*, sv_*, fi_*, nb_*, nn_*, ru_*, be_*, bg_*, et_*, lv_*, lt_*
            _ => (" ".to_string(), ",".to_string()),
        };

        let (mut date_order, mut twelve_hour) = match dl {
            "en_US" => (DateOrder::Mdy('/'), true),
            "en_GB" | "en_AU" | "en_NZ" | "en_IE" => (DateOrder::Dmy('/'), false),
            "en_CA" | "sv_SE" | "ja_JP" | "zh_CN" | "ko_KR" | "lt_LT" => {
                (DateOrder::Ymd('-'), false)
            }
            "C" | "POSIX" | "" => (DateOrder::Dmy('.'), false),
            l if l.starts_with("fr_")
                || l.starts_with("es_")
                || l.starts_with("it_")
                || l.starts_with("pt_")
                || l.starts_with("nl_") =>
            {
                (DateOrder::Dmy('/'), false)
            }
            // uk_UA, de_*, pl_*, cs_*, sk_*, fi_*, nb_*, ru_*, et_*, lv_*, tr_*, da_*, ro_*
            _ => (DateOrder::Dmy('.'), false),
        };

        if clock == "12" {
            twelve_hour = true;
        } else if clock == "24" {
            twelve_hour = false;
        }

        if !dec_over.is_empty() && dec_over.chars().count() == 1 {
            decimal = dec_over.to_string();
        }
        if !group_over.is_empty() && group_over.chars().count() == 1 {
            // Normalize narrow/non-breaking space to ASCII space for crisp FreeType rendering
            group = group_over.replace(['\u{202f}', '\u{00a0}'], " ");
        }
        if group == decimal {
            group.clear();
        }

        if !date_short_over.is_empty() {
            if let Some(parsed) = parse_date_short_pattern(date_short_over) {
                date_order = parsed;
            }
        }

        Self {
            group,
            decimal,
            date_order,
            twelve_hour,
        }
    }

    /// Detect shell-wide region format from `NFUA_SHELL_REGION`, `region.json`, and `LC_*` env vars.
    pub fn detect() -> Self {
        let mut num_setting = "system".to_string();
        let mut date_setting = "system".to_string();
        let mut clock = "system".to_string();
        let mut group_over = String::new();
        let mut dec_over = String::new();
        let mut date_short_over = String::new();

        if let Ok(pin) = env::var("NFUA_SHELL_REGION") {
            let pin = pin.trim();
            if !pin.is_empty() {
                let parts: Vec<&str> = pin.split(':').collect();
                if let Some(n) = parts.first() {
                    if !n.is_empty() {
                        num_setting = (*n).to_string();
                        date_setting = (*n).to_string();
                    }
                }
                if let Some(d) = parts.get(1) {
                    if !d.is_empty() {
                        date_setting = (*d).to_string();
                    }
                }
                if let Some(c) = parts.get(2) {
                    if !c.is_empty() {
                        clock = (*c).to_string();
                    }
                }
                let nl = resolve_session_locale(&num_setting, "LC_NUMERIC");
                let dl = resolve_session_locale(&date_setting, "LC_TIME");
                return Self::for_locales(&nl, &dl, &clock, "", "", "");
            }
        }

        let cfg = Self::config_file();

        if let Ok(raw) = fs::read_to_string(&cfg) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                if let Some(s) = v.get("numbers").and_then(|x| x.as_str()) {
                    num_setting = s.to_string();
                }
                if let Some(s) = v
                    .get("dates")
                    .or_else(|| v.get("date"))
                    .and_then(|x| x.as_str())
                {
                    date_setting = s.to_string();
                }
                if let Some(s) = v.get("clock").and_then(|x| x.as_str()) {
                    clock = s.to_string();
                }
                if let Some(s) = v.get("group").and_then(|x| x.as_str()) {
                    group_over = s.to_string();
                }
                if let Some(s) = v.get("decimal").and_then(|x| x.as_str()) {
                    dec_over = s.to_string();
                }
                if let Some(s) = v.get("date_short").and_then(|x| x.as_str()) {
                    date_short_over = s.to_string();
                }
            }
        }

        let nl = resolve_session_locale(&num_setting, "LC_NUMERIC");
        let dl = resolve_session_locale(&date_setting, "LC_TIME");
        Self::for_locales(&nl, &dl, &clock, &group_over, &dec_over, &date_short_over)
    }

    pub fn fmt_num(&self, n: u64) -> String {
        let s = n.to_string();
        if self.group.is_empty() || s.len() <= 3 {
            return s;
        }
        let bytes = s.as_bytes();
        let rem = bytes.len() % 3;
        let mut out = String::with_capacity(s.len() + s.len() / 3 * self.group.len());
        if rem > 0 {
            out.push_str(&s[..rem]);
        }
        let mut i = rem;
        while i < bytes.len() {
            if !out.is_empty() {
                out.push_str(&self.group);
            }
            out.push_str(&s[i..i + 3]);
            i += 3;
        }
        out
    }

    pub fn fmt_k(&self, bytes: u64) -> String {
        let k = bytes.saturating_add(1023) / 1024;
        self.fmt_num(k)
    }

    pub fn fmt_bytes(&self, bytes: u64) -> String {
        let units = ["B", "KB", "MB", "GB", "TB"];
        let mut val = bytes as f64;
        for (i, unit) in units.iter().enumerate() {
            if val < 1024.0 || i == units.len() - 1 {
                if i == 0 {
                    return format!("{} B", self.fmt_num(bytes));
                }
                let raw = format!("{val:.1}");
                let (whole_s, frac_s) = raw.split_once('.').unwrap_or((&raw, "0"));
                let whole_fmt = whole_s
                    .parse::<u64>()
                    .map(|w| self.fmt_num(w))
                    .unwrap_or_else(|_| whole_s.to_string());
                return format!("{whole_fmt}{}{frac_s} {unit}", self.decimal);
            }
            val /= 1024.0;
        }
        format!("{} B", self.fmt_num(bytes))
    }

    pub fn fmt_date(&self, ts: i64) -> String {
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let t = ts as libc::time_t;
        let ok = unsafe { !libc::localtime_r(&t, &mut tm).is_null() };
        if !ok {
            return String::new();
        }
        let y = tm.tm_year + 1900;
        let mo = tm.tm_mon + 1;
        let d = tm.tm_mday;
        let h = tm.tm_hour;
        let mi = tm.tm_min;
        let date_part = match self.date_order {
            DateOrder::Dmy(sep) => format!("{d:02}{sep}{mo:02}{sep}{y:04}"),
            DateOrder::Mdy(sep) => format!("{mo:02}{sep}{d:02}{sep}{y:04}"),
            DateOrder::Ymd(sep) => format!("{y:04}{sep}{mo:02}{sep}{d:02}"),
        };
        if self.twelve_hour {
            let ampm = if h < 12 { "AM" } else { "PM" };
            let h12 = match h % 12 {
                0 => 12,
                v => v,
            };
            format!("{date_part} {h12}:{mi:02} {ampm}")
        } else {
            format!("{date_part} {h:02}:{mi:02}")
        }
    }
}

fn resolve_session_locale(setting: &str, category: &str) -> String {
    if !setting.is_empty() && setting != "system" {
        return setting.to_string();
    }
    for key in ["LC_ALL", category, "LANG"] {
        if let Ok(v) = env::var(key) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    "C".to_string()
}

fn parse_date_short_pattern(pat: &str) -> Option<DateOrder> {
    let pos_d = pat.find("%d").or_else(|| pat.find("%-d")).or_else(|| pat.find("%e"));
    let pos_m = pat.find("%m").or_else(|| pat.find("%-m"));
    let pos_y = pat.find("%Y").or_else(|| pat.find("%y"));
    let sep = if pat.contains('.') {
        '.'
    } else if pat.contains('-') {
        '-'
    } else if pat.contains('/') {
        '/'
    } else {
        '.'
    };
    match (pos_d, pos_m, pos_y) {
        (Some(d), Some(m), Some(y)) => {
            if y < m && m < d {
                Some(DateOrder::Ymd(sep))
            } else if m < d {
                Some(DateOrder::Mdy(sep))
            } else {
                Some(DateOrder::Dmy(sep))
            }
        }
        _ => None,
    }
}

#[cfg(test)]
pub fn fmt_k(bytes: u64) -> String {
    RegionFormat::uk_ua().fmt_k(bytes)
}

pub fn fmt_bytes(bytes: u64) -> String {
    RegionFormat::en_us().fmt_bytes(bytes)
}

pub fn fs_space(path: &Path) -> (i64, i64) {
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
        return (-1, -1);
    };
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(cpath.as_ptr(), &mut st) };
    if rc != 0 {
        return (-1, -1);
    }
    let fr = st.f_frsize as i128;
    let free = (st.f_bavail as i128 * fr).min(i64::MAX as i128) as i64;
    let total = (st.f_blocks as i128 * fr).min(i64::MAX as i128) as i64;
    (free, total)
}

pub fn scan_dir(path: &Path, show_hidden: bool) -> io::Result<Vec<Entry>> {
    let mut out = Vec::with_capacity(64);
    for ent in fs::read_dir(path)? {
        let Ok(de) = ent else { continue };
        let fname = de.file_name();
        let name = fname.to_string_lossy().into_owned();
        let hidden = is_hidden_name(&name);
        if hidden && !show_hidden {
            continue;
        }
        let fpath = de.path();
        let is_link = de
            .file_type()
            .map(|ft| ft.is_symlink())
            .unwrap_or(false);
        let (is_dir, size, mtime, executable) = match fs::metadata(&fpath) {
            Ok(md) => {
                let d = md.is_dir();
                let exec = !d && (md.permissions().mode() & 0o111 != 0);
                (d, if d { 0 } else { md.len() }, md.mtime(), exec)
            }
            Err(_) => match fs::symlink_metadata(&fpath) {
                Ok(md) => (false, md.len(), md.mtime(), false),
                Err(_) => continue,
            },
        };
        out.push(Entry::new(
            name, fpath, is_dir, is_link, size, mtime, (hidden, false, executable),
        ));
    }
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct MountEntry {
    pub mount_point: String,
    pub fs_type: String,
    pub source: String,
}

#[derive(Debug, Clone)]
pub struct VolumeItem {
    pub label: String,
    pub root: PathBuf,
    pub icon: String,
}

fn unescape_octal(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && (b'0'..=b'7').contains(&bytes[i + 1])
            && (b'0'..=b'7').contains(&bytes[i + 2])
            && (b'0'..=b'7').contains(&bytes[i + 3])
        {
            let val = ((bytes[i + 1] - b'0') << 6)
                | ((bytes[i + 2] - b'0') << 3)
                | (bytes[i + 3] - b'0');
            out.push(val);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn mount_table() -> Vec<MountEntry> {
    let Ok(raw) = fs::read_to_string("/proc/self/mountinfo") else {
        return Vec::new();
    };
    let mut map: HashMap<String, MountEntry> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for line in raw.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let lf: Vec<&str> = left.split_whitespace().collect();
        let rf: Vec<&str> = right.split_whitespace().collect();
        if lf.len() < 5 || rf.len() < 2 {
            continue;
        }
        let mp = unescape_octal(lf[4]);
        let fs_type = rf[0].to_string();
        let source = unescape_octal(rf[1]);
        if !map.contains_key(&mp) {
            order.push(mp.clone());
        }
        map.insert(
            mp.clone(),
            MountEntry {
                mount_point: mp,
                fs_type,
                source,
            },
        );
    }
    order.into_iter().filter_map(|k| map.remove(&k)).collect()
}

pub fn mount_for(path: &Path, table: &[MountEntry]) -> MountEntry {
    let p = path.to_string_lossy();
    let mut best = MountEntry {
        mount_point: "/".to_string(),
        fs_type: String::new(),
        source: String::new(),
    };
    for m in table {
        let mp = &m.mount_point;
        let matches = p == *mp
            || (mp == "/" && p.starts_with('/'))
            || p.starts_with(&format!("{}/", mp.trim_end_matches('/')));
        if matches && mp.len() >= best.mount_point.len() {
            best = m.clone();
        }
    }
    best
}

pub fn device_labels() -> HashMap<PathBuf, String> {
    let mut out = HashMap::new();
    let base = Path::new("/dev/disk/by-label");
    let Ok(rd) = fs::read_dir(base) else {
        return out;
    };
    for ent in rd.flatten() {
        let raw_name = ent.file_name();
        let raw = raw_name.as_bytes();
        let mut decoded = Vec::with_capacity(raw.len());
        let mut i = 0;
        while i < raw.len() {
            if raw[i] == b'\\' && i + 3 < raw.len() && raw[i + 1] == b'x' {
                if let (Ok(s), Some(v)) = (
                    std::str::from_utf8(&raw[i + 2..i + 4]),
                    std::str::from_utf8(&raw[i + 2..i + 4])
                        .ok()
                        .and_then(|h| u8::from_str_radix(h, 16).ok()),
                ) {
                    let _ = s;
                    decoded.push(v);
                    i += 4;
                    continue;
                }
            }
            decoded.push(raw[i]);
            i += 1;
        }
        if let Ok(real) = fs::canonicalize(ent.path()) {
            out.insert(real, String::from_utf8_lossy(&decoded).into_owned());
        }
    }
    out
}

pub fn volume_label(m: &MountEntry, labels: &HashMap<PathBuf, String>) -> String {
    if m.source.starts_with("/dev/") {
        if let Ok(real) = fs::canonicalize(&m.source) {
            if let Some(lbl) = labels.get(&real) {
                return lbl.clone();
            }
        }
    }
    Path::new(&m.mount_point)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/".to_string())
}

pub fn list_volumes() -> Vec<VolumeItem> {
    let home = env::var("HOME").unwrap_or_else(|_| "/".to_string());
    let labels = device_labels();
    let table = mount_table();
    let mut raw: Vec<(String, PathBuf, String, Option<MountEntry>)> = vec![
        ("/".to_string(), PathBuf::from("/"), "drive-harddisk".into(), None),
        ("~".to_string(), PathBuf::from(home), "user-home".into(), None),
    ];
    for m in table {
        if m.mount_point == "/"
            || SKIP_FS.contains(&m.fs_type.as_str())
            || SKIP_MOUNTS.iter().any(|p| m.mount_point.starts_with(p))
        {
            continue;
        }
        let icon = if NETWORK_FS.contains(&m.fs_type.as_str()) {
            "folder-remote"
        } else if m.mount_point.starts_with("/media")
            || m.mount_point.starts_with("/run/media")
            || m.mount_point.starts_with("/mnt")
        {
            "drive-removable-media"
        } else {
            "drive-harddisk"
        };
        let lbl = volume_label(&m, &labels);
        raw.push((lbl, PathBuf::from(&m.mount_point), icon.into(), Some(m)));
    }
    let mut counts: HashMap<String, usize> = HashMap::new();
    for (lbl, _, _, _) in &raw {
        *counts.entry(lbl.clone()).or_insert(0) += 1;
    }
    raw.into_iter()
        .map(|(mut lbl, root, icon, m)| {
            if let Some(me) = m {
                if counts.get(&lbl).copied().unwrap_or(0) > 1 {
                    if NETWORK_FS.contains(&me.fs_type.as_str()) {
                        lbl.push_str(" (net)");
                    } else {
                        let base = Path::new(&me.source)
                            .file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| me.mount_point.clone());
                        lbl.push_str(&format!(" ({base})"));
                    }
                }
            }
            VolumeItem { label: lbl, root, icon }
        })
        .collect()
}

pub fn tree_size(path: &Path, cancel: &AtomicBool) -> u64 {
    let Ok(st) = fs::symlink_metadata(path) else {
        return 0;
    };
    if st.file_type().is_symlink() {
        return 0;
    }
    if !st.is_dir() {
        return st.len();
    }
    let mut total: u64 = 0;
    let mut seen: HashSet<(u64, u64)> = HashSet::new();
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if cancel.load(AtomicOrdering::Relaxed) {
            break;
        }
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for ent in rd.flatten() {
            let p = ent.path();
            let Ok(md) = fs::symlink_metadata(&p) else {
                continue;
            };
            if md.file_type().is_symlink() {
                continue;
            }
            if md.is_dir() {
                stack.push(p);
            } else {
                if md.nlink() > 1 && !seen.insert((md.dev(), md.ino())) {
                    continue;
                }
                total = total.saturating_add(md.len());
            }
        }
    }
    total
}

#[derive(Debug, Clone)]
pub struct FolderTab {
    pub path: PathBuf,
    pub archive_vfs: Option<ArchiveVfs>,
    pub back: Vec<PathBuf>,
    pub fwd: Vec<PathBuf>,
    pub sort_col: usize,
    pub sort_desc: bool,
    pub cursor: Option<String>,
}

impl FolderTab {
    pub fn new(path: PathBuf, sort_col: usize, sort_desc: bool) -> Self {
        Self {
            path,
            archive_vfs: None,
            back: Vec::new(),
            fwd: Vec::new(),
            sort_col,
            sort_desc,
            cursor: None,
        }
    }

    pub fn title(&self) -> String {
        if let Some(ref vfs) = self.archive_vfs {
            if !vfs.inner_dir.is_empty() {
                if let Some(last) = vfs.inner_dir.rsplit('/').next() {
                    return last.to_string();
                }
            }
            if let Some(nm) = vfs.archive_path.file_name() {
                return nm.to_string_lossy().into_owned();
            }
        }
        self.path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/".to_string())
    }
}

#[derive(Debug, Clone)]
pub struct ListingResult {
    pub side: Side,
    pub gen: u64,
    pub path: PathBuf,
    pub entries: Vec<Entry>,
    pub free: i64,
    pub total: i64,
    pub select: Option<String>,
    pub add_history: bool,
    pub is_reload: bool,
    pub vlist_title: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DirSizeResult {
    pub side: Side,
    pub gen: u64,
    pub dir_path: PathBuf,
    pub name: String,
    pub bytes: u64,
}

/// In-panel rename editor (Shift+F6 / F2). While `sel_all` is set, characters
/// `0..sel_end` are selected: on open that is the name without its extension, so
/// typing replaces the name and keeps `.txt` (folders select the whole name).
#[derive(Debug, Clone)]
pub struct InlineEdit {
    pub text: String,
    pub cursor: usize,
    pub sel_all: bool,
    pub sel_end: usize,
    pub original: String,
    pub entry_path: PathBuf,
}

/// Length in chars of the part of `name` the rename editor pre-selects.
pub fn rename_stem_len(name: &str, is_dir: bool) -> usize {
    let len = name.chars().count();
    if is_dir {
        return len;
    }
    match name.rfind('.') {
        // A leading dot (".bashrc") is part of the name, not an extension separator.
        Some(b) if b > 0 => name[..b].chars().count(),
        _ => len,
    }
}

impl InlineEdit {
    pub fn new(name: &str, is_dir: bool, entry_path: PathBuf) -> Self {
        let stem = rename_stem_len(name, is_dir);
        Self {
            text: name.to_string(),
            cursor: stem,
            sel_all: stem > 0,
            sel_end: stem,
            original: name.to_string(),
            entry_path,
        }
    }

    /// Selected char range, if any.
    pub fn selection(&self) -> Option<(usize, usize)> {
        let end = self.sel_end.min(self.text.chars().count());
        (self.sel_all && end > 0).then_some((0, end))
    }

    fn take_selection(&mut self) -> bool {
        let Some((a, b)) = self.selection() else {
            self.sel_all = false;
            return false;
        };
        let mut chs: Vec<char> = self.text.chars().collect();
        chs.drain(a..b);
        self.text = chs.into_iter().collect();
        self.cursor = a;
        self.sel_all = false;
        true
    }

    pub fn insert_char(&mut self, c: char) {
        self.take_selection();
        let mut chs: Vec<char> = self.text.chars().collect();
        let pos = self.cursor.min(chs.len());
        chs.insert(pos, c);
        self.text = chs.into_iter().collect();
        self.cursor = pos + 1;
    }

    pub fn backspace(&mut self) {
        if self.take_selection() || self.cursor == 0 {
            return;
        }
        let mut chs: Vec<char> = self.text.chars().collect();
        let pos = self.cursor.min(chs.len());
        if pos > 0 {
            chs.remove(pos - 1);
            self.cursor = pos - 1;
        }
        self.text = chs.into_iter().collect();
    }

    pub fn delete(&mut self) {
        if self.take_selection() {
            return;
        }
        let mut chs: Vec<char> = self.text.chars().collect();
        if self.cursor < chs.len() {
            chs.remove(self.cursor);
            self.text = chs.into_iter().collect();
        }
    }

    pub fn left(&mut self) {
        if let Some((a, _)) = self.selection() {
            self.cursor = a;
        } else {
            self.cursor = self.cursor.saturating_sub(1);
        }
        self.sel_all = false;
    }

    pub fn right(&mut self) {
        if let Some((_, b)) = self.selection() {
            self.cursor = b;
        } else {
            self.cursor = (self.cursor + 1).min(self.text.chars().count());
        }
        self.sel_all = false;
    }

    pub fn home(&mut self) {
        self.cursor = 0;
        self.sel_all = false;
    }

    pub fn end(&mut self) {
        self.cursor = self.text.chars().count();
        self.sel_all = false;
    }
}

/// True when renaming `src` to `dst` would replace a different existing entry.
/// (Same inode = case-only rename on a case-insensitive mount, or a hard link: allowed.)
pub fn rename_would_replace(src: &Path, dst: &Path) -> bool {
    let Ok(dm) = fs::symlink_metadata(dst) else {
        return false;
    };
    match fs::symlink_metadata(src) {
        Ok(sm) => !(sm.dev() == dm.dev() && sm.ino() == dm.ino()),
        Err(_) => true,
    }
}

#[derive(Debug, Clone, Default)]
pub struct QuickSearchState {
    pub active: bool,
    pub filter_mode: bool,
    pub text: String,
}

pub struct PanelState {
    pub side: Side,
    pub path: PathBuf,
    pub archive_vfs: Option<ArchiveVfs>,
    pub is_active: bool,
    pub show_hidden: bool,
    pub natural_sort: bool,
    pub dir_in_ext: bool,
    pub entries: Vec<Entry>,
    pub all_entries: Vec<Entry>,
    pub up_entry: Option<Entry>,
    pub marked: HashSet<String>,
    pub saved_marks: HashSet<String>,
    pub filter: String,
    pub vlist_title: Option<String>,
    pub sort_col: usize,
    pub sort_desc: bool,
    pub cursor_row: usize,
    pub anchor_row: usize,
    pub scroll_row: usize,
    pub n_files: usize,
    pub n_dirs: usize,
    pub total_bytes: u64,
    pub fs_free: i64,
    pub fs_total: i64,
    pub volume_label: String,
    pub drive_combo_label: String,
    pub drive_combo_icon: String,
    pub back: Vec<PathBuf>,
    pub fwd: Vec<PathBuf>,
    pub positions: HashMap<PathBuf, String>,
    pub tabs: Vec<FolderTab>,
    pub cur_tab: usize,
    pub col_widths: Option<[i32; 3]>, // [Ext, Size, Date] logical px
    pub loading_path: Option<PathBuf>,
    pub load_gen: u64,
    pub size_gen: u64,
    pub size_cancel: Arc<AtomicBool>,
    pub path_editing: Option<(String, usize, bool)>, // (text, cursor, sel_all)
    pub inline_rename: Option<InlineEdit>,
    pub quick: QuickSearchState,
    pub drop_hover_row: Option<usize>,
}

impl PanelState {
    pub fn new(side: Side, show_hidden: bool, natural_sort: bool, dir_in_ext: bool) -> Self {
        Self {
            side,
            path: PathBuf::from("/"),
            archive_vfs: None,
            is_active: side == Side::Left,
            show_hidden,
            natural_sort,
            dir_in_ext,
            entries: Vec::new(),
            all_entries: Vec::new(),
            up_entry: None,
            marked: HashSet::new(),
            saved_marks: HashSet::new(),
            filter: String::new(),
            vlist_title: None,
            sort_col: 0,
            sort_desc: false,
            cursor_row: 0,
            anchor_row: 0,
            scroll_row: 0,
            n_files: 0,
            n_dirs: 0,
            total_bytes: 0,
            fs_free: -1,
            fs_total: -1,
            volume_label: "/".to_string(),
            drive_combo_label: "/".to_string(),
            drive_combo_icon: "drive-harddisk".to_string(),
            back: Vec::new(),
            fwd: Vec::new(),
            positions: HashMap::new(),
            tabs: vec![FolderTab::new(PathBuf::from("/"), 0, false)],
            cur_tab: 0,
            col_widths: None,
            loading_path: None,
            load_gen: 0,
            size_gen: 0,
            size_cancel: Arc::new(AtomicBool::new(false)),
            path_editing: None,
            inline_rename: None,
            quick: QuickSearchState::default(),
            drop_hover_row: None,
        }
    }

    pub fn current_entry(&self) -> Option<&Entry> {
        self.entries.get(self.cursor_row)
    }

    pub fn selected_entries(&self) -> Vec<Entry> {
        if !self.marked.is_empty() {
            let v: Vec<Entry> = self
                .entries
                .iter()
                .filter(|e| !e.up && self.marked.contains(&e.name))
                .cloned()
                .collect();
            if !v.is_empty() {
                return v;
            }
        }
        match self.current_entry() {
            Some(e) if !e.up => vec![e.clone()],
            _ => Vec::new(),
        }
    }

    pub fn set_row(&mut self, row: usize, visible_rows: usize) {
        if self.entries.is_empty() {
            self.cursor_row = 0;
            self.scroll_row = 0;
            return;
        }
        self.cursor_row = row.min(self.entries.len() - 1);
        self.ensure_visible(visible_rows);
    }

    pub fn ensure_visible(&mut self, visible_rows: usize) {
        let vis = visible_rows.max(1);
        if self.cursor_row < self.scroll_row {
            self.scroll_row = self.cursor_row;
        } else if self.cursor_row >= self.scroll_row + vis {
            self.scroll_row = self.cursor_row + 1 - vis;
        }
        let max_scroll = self.entries.len().saturating_sub(vis);
        if self.scroll_row > max_scroll {
            self.scroll_row = max_scroll;
        }
    }

    pub fn move_cursor(&mut self, delta: isize, visible_rows: usize) {
        if self.entries.is_empty() {
            return;
        }
        let next = (self.cursor_row as isize + delta)
            .clamp(0, self.entries.len() as isize - 1) as usize;
        self.set_row(next, visible_rows);
    }

    pub fn scroll_by(&mut self, delta: isize, visible_rows: usize) {
        let vis = visible_rows.max(1);
        let max_scroll = self.entries.len().saturating_sub(vis);
        let next = (self.scroll_row as isize + delta).clamp(0, max_scroll as isize) as usize;
        self.scroll_row = next;
    }

    pub fn row_of(&self, name: &str, up: bool) -> Option<usize> {
        self.entries
            .iter()
            .position(|e| e.up == up && (up || e.name == name))
    }

    pub fn rebuild(&mut self) {
        let mut ents: Vec<Entry> = if self.filter.is_empty() {
            self.all_entries.clone()
        } else {
            let pats = self.filter_patterns();
            self.all_entries
                .iter()
                .filter(|e| e.is_dir || pats.iter().any(|p| glob_match(p, &e.name)))
                .cloned()
                .collect()
        };
        self.sort_entries(&mut ents);
        self.entries.clear();
        if let Some(ref up) = self.up_entry {
            self.entries.push(up.clone());
        }
        self.entries.extend(ents);
        let present: HashSet<&str> = self
            .entries
            .iter()
            .filter(|e| !e.up)
            .map(|e| e.name.as_str())
            .collect();
        self.marked.retain(|m| present.contains(m.as_str()));
        self.recount();
        if !self.entries.is_empty() && self.cursor_row >= self.entries.len() {
            self.cursor_row = self.entries.len() - 1;
        }
    }

    pub fn filter_patterns(&self) -> Vec<String> {
        self.filter
            .replace(';', " ")
            .split_whitespace()
            .map(|p| {
                let mut s = p.to_lowercase();
                if !s.contains('*') && !s.contains('?') {
                    s = format!("*{s}*");
                }
                if s == "*.*" {
                    "*".to_string()
                } else {
                    s
                }
            })
            .collect()
    }

    pub fn set_filter(&mut self, mask: &str, visible_rows: usize) {
        let mut m = mask.trim().to_string();
        if m == "*" || m == "*.*" {
            m.clear();
        }
        if m == self.filter {
            return;
        }
        let cur = self.current_entry().map(|e| (e.name.clone(), e.up));
        self.filter = m;
        self.rebuild();
        if let Some((name, up)) = cur {
            if let Some(r) = self.row_of(&name, up) {
                self.set_row(r, visible_rows);
                return;
            }
        }
        self.set_row(0, visible_rows);
    }

    pub fn sort_entries(&self, ents: &mut [Entry]) {
        let mut dirs: Vec<Entry> = Vec::new();
        let mut files: Vec<Entry> = Vec::new();
        for e in ents.iter() {
            if e.is_dir {
                dirs.push(e.clone());
            } else {
                files.push(e.clone());
            }
        }
        let col = self.sort_col;
        let rev = self.sort_desc;
        let nat = self.natural_sort;
        let any_dir_size = dirs.iter().any(|d| d.dir_size >= 0);

        dirs.sort_by(|a, b| {
            let ord = match col {
                0 => cmp_names(&a.name, &b.name, nat),
                1 => cmp_names(&a.name, &b.name, nat),
                2 if any_dir_size => a
                    .dir_size
                    .cmp(&b.dir_size)
                    .then_with(|| cmp_names(&a.name, &b.name, nat)),
                2 => cmp_names(&a.name, &b.name, nat),
                _ => a
                    .mtime
                    .cmp(&b.mtime)
                    .then_with(|| cmp_names(&a.name, &b.name, nat)),
            };
            let use_rev = match col {
                1 => false,
                2 => any_dir_size && rev,
                _ => rev,
            };
            if use_rev {
                ord.reverse()
            } else {
                ord
            }
        });

        files.sort_by(|a, b| {
            let ord = match col {
                0 => cmp_names(&a.name, &b.name, nat),
                1 => cmp_names(&a.ext, &b.ext, nat)
                    .then_with(|| cmp_names(&a.base, &b.base, nat))
                    .then_with(|| a.name.cmp(&b.name)),
                2 => a
                    .size
                    .cmp(&b.size)
                    .then_with(|| cmp_names(&a.name, &b.name, nat)),
                _ => a
                    .mtime
                    .cmp(&b.mtime)
                    .then_with(|| cmp_names(&a.name, &b.name, nat)),
            };
            if rev {
                ord.reverse()
            } else {
                ord
            }
        });

        let mut i = 0;
        for d in dirs {
            ents[i] = d;
            i += 1;
        }
        for f in files {
            ents[i] = f;
            i += 1;
        }
    }

    pub fn sort_by(&mut self, col: usize, desc: Option<bool>, visible_rows: usize) {
        let cur = self.current_entry().map(|e| (e.name.clone(), e.up));
        let new_desc = match desc {
            Some(d) => d,
            None => {
                if col == self.sort_col {
                    !self.sort_desc
                } else {
                    matches!(col, 2 | 3)
                }
            }
        };
        self.sort_col = col.min(3);
        self.sort_desc = new_desc;
        self.rebuild();
        if let Some((name, up)) = cur {
            if let Some(r) = self.row_of(&name, up) {
                self.set_row(r, visible_rows);
            }
        }
    }

    pub fn recount(&mut self) {
        let mut nf = 0usize;
        let mut nd = 0usize;
        let mut bytes = 0u64;
        for e in &self.entries {
            if e.up {
                continue;
            }
            if e.is_dir {
                nd += 1;
                if e.dir_size > 0 {
                    bytes = bytes.saturating_add(e.dir_size as u64);
                }
            } else {
                nf += 1;
                bytes = bytes.saturating_add(e.size);
            }
        }
        self.n_files = nf;
        self.n_dirs = nd;
        self.total_bytes = bytes;
    }

    pub fn status_text(&self, region: &RegionFormat) -> String {
        let (mut sel_bytes, mut sel_f, mut sel_d) = (0u64, 0usize, 0usize);
        if !self.marked.is_empty() {
            for e in &self.entries {
                if !e.up && self.marked.contains(&e.name) {
                    if e.is_dir {
                        sel_d += 1;
                        sel_bytes = sel_bytes.saturating_add(e.dir_size.max(0) as u64);
                    } else {
                        sel_f += 1;
                        sel_bytes = sel_bytes.saturating_add(e.size);
                    }
                }
            }
        }
        let mut s = format!(
            "{} k / {} k · {}: {} / {} · {}: {} / {}",
            region.fmt_k(sel_bytes),
            region.fmt_k(self.total_bytes),
            i18n::tr("Files"),
            sel_f,
            self.n_files,
            i18n::tr("Folders"),
            sel_d,
            self.n_dirs
        );
        if !self.filter.is_empty() {
            s.push_str(&format!("   ·  {} {}", i18n::tr("Filter:"), self.filter));
        }
        s
    }

    pub fn free_texts(&self, region: &RegionFormat) -> [String; 3] {
        if self.fs_total >= 0 {
            let fk = (self.fs_free.max(0) as u64) / 1024;
            let tk = (self.fs_total.max(0) as u64) / 1024;
            let fb = region.fmt_bytes(self.fs_free.max(0) as u64);
            let tb = region.fmt_bytes(self.fs_total.max(0) as u64);
            let free_lbl = i18n::tr("Free space:");
            [
                format!(
                    "[{}]  {free_lbl} {} k / {} k",
                    self.volume_label,
                    region.fmt_num(fk),
                    region.fmt_num(tk)
                ),
                format!("[{}]  {free_lbl} {fb} / {tb}", self.volume_label),
                format!("{free_lbl} {fb}"),
            ]
        } else {
            let s = format!("[{}]", self.volume_label);
            [s.clone(), s.clone(), s]
        }
    }

    pub fn in_archive(&self) -> bool {
        self.archive_vfs.is_some()
    }

    pub fn path_header_text(&self) -> String {
        if let Some(ref lp) = self.loading_path {
            let reading = i18n::tr("Reading...").trim_end_matches(['.', '…']);
            return format!("{reading} {} …   ({})", lp.display(), i18n::tr("Esc: cancel"));
        }
        if let Some(ref title) = self.vlist_title {
            return title.clone();
        }
        let mask = if self.filter.is_empty() {
            "*".to_string()
        } else if self.filter.contains('*') || self.filter.contains('?') {
            self.filter.clone()
        } else {
            format!("*{}*", self.filter)
        };
        if let Some(ref vfs) = self.archive_vfs {
            return format!("{}/{mask}", vfs.display_path().trim_end_matches('/'));
        }
        let p = self.path.to_string_lossy();
        if p == "/" {
            format!("/{mask}")
        } else {
            format!("{}/{mask}", p.trim_end_matches('/'))
        }
    }

    pub fn toggle_mark_row(&mut self, row: usize) {
        let Some(e) = self.entries.get(row) else {
            return;
        };
        if e.up {
            return;
        }
        let name = e.name.clone();
        if !self.marked.remove(&name) {
            self.marked.insert(name);
        }
    }

    pub fn mark_rows(&mut self, lo: usize, hi: usize, on: bool) {
        if !self.marked.is_empty() {
            self.saved_marks = self.marked.clone();
        }
        for r in lo..=hi.min(self.entries.len().saturating_sub(1)) {
            let e = &self.entries[r];
            if e.up {
                continue;
            }
            if on {
                self.marked.insert(e.name.clone());
            } else {
                self.marked.remove(&e.name);
            }
        }
    }

    pub fn mark_all(&mut self, on: bool) {
        if !self.entries.is_empty() {
            self.mark_rows(0, self.entries.len() - 1, on);
        }
    }

    pub fn invert_marks(&mut self) {
        if !self.marked.is_empty() {
            self.saved_marks = self.marked.clone();
        }
        for e in &self.entries {
            if e.up || e.is_dir {
                continue;
            }
            if !self.marked.remove(&e.name) {
                self.marked.insert(e.name.clone());
            }
        }
    }

    pub fn restore_marks(&mut self) {
        let names: HashSet<String> = self
            .entries
            .iter()
            .filter(|e| !e.up)
            .map(|e| e.name.clone())
            .collect();
        self.marked = self
            .saved_marks
            .iter()
            .filter(|n| names.contains(*n))
            .cloned()
            .collect();
    }

    pub fn mark_same_ext(&mut self, on: bool) {
        let Some(cur) = self.current_entry().cloned() else {
            return;
        };
        if cur.up {
            return;
        }
        if !self.marked.is_empty() {
            self.saved_marks = self.marked.clone();
        }
        let ext_low = cur.ext.to_lowercase();
        for e in &self.entries {
            if !e.up && e.is_dir == cur.is_dir && e.ext.to_lowercase() == ext_low {
                if on {
                    self.marked.insert(e.name.clone());
                } else {
                    self.marked.remove(&e.name);
                }
            }
        }
    }

    pub fn mark_group(&mut self, mask: &str, on: bool) {
        if !self.marked.is_empty() {
            self.saved_marks = self.marked.clone();
        }
        let pats: Vec<&str> = mask
            .split(';')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        for e in &self.entries {
            if e.up {
                continue;
            }
            for &p in &pats {
                let want_dir = p.ends_with('/');
                let mut p2 = p.trim_end_matches('/');
                if p2.is_empty() || p2 == "*.*" {
                    p2 = "*";
                }
                if e.is_dir != want_dir {
                    continue;
                }
                if glob_match(p2, &e.name) {
                    if on {
                        self.marked.insert(e.name.clone());
                    } else {
                        self.marked.remove(&e.name);
                    }
                    break;
                }
            }
        }
    }

    pub fn start_load(
        &mut self,
        target: PathBuf,
        select: Option<String>,
        add_history: bool,
        is_reload: bool,
        tx: mpsc::Sender<ListingResult>,
    ) -> Option<ListingResult> {
        self.load_gen = self.load_gen.wrapping_add(1);
        let gen = self.load_gen;
        let side = self.side;
        let show_hidden = self.show_hidden;
        let (done_tx, done_rx) = mpsc::channel();
        let target_bg = target.clone();

        thread::spawn(move || {
            let mut dir = target_bg;
            if !dir.is_absolute() {
                if let Ok(cwd) = env::current_dir() {
                    dir = cwd.join(dir);
                }
            }
            dir = normalize_path(&dir);
            while dir != Path::new("/") && !dir.is_dir() {
                if let Some(p) = dir.parent() {
                    dir = p.to_path_buf();
                } else {
                    dir = PathBuf::from("/");
                    break;
                }
            }
            let res = match scan_dir(&dir, show_hidden) {
                Ok(entries) => {
                    let (free, total) = fs_space(&dir);
                    ListingResult {
                        side,
                        gen,
                        path: dir,
                        entries,
                        free,
                        total,
                        select,
                        add_history,
                        is_reload,
                        vlist_title: None,
                        error: None,
                    }
                }
                Err(e) => ListingResult {
                    side,
                    gen,
                    path: dir,
                    entries: Vec::new(),
                    free: -1,
                    total: -1,
                    select,
                    add_history,
                    is_reload,
                    vlist_title: None,
                    error: Some(e.to_string()),
                },
            };
            let _ = done_tx.send(res.clone());
            let _ = tx.send(res);
            wake_main_loop();
        });

        // Fast-wait 80ms so local directories feel instant/synchronous without stalling on dead mounts
        match done_rx.recv_timeout(Duration::from_millis(80)) {
            Ok(res) => Some(res),
            Err(_) => {
                if !is_reload {
                    self.loading_path = Some(target);
                }
                None
            }
        }
    }

    pub fn apply_listing(&mut self, res: ListingResult, visible_rows: usize) -> Option<String> {
        if res.gen != self.load_gen {
            return None;
        }
        self.loading_path = None;
        if let Some(err) = res.error {
            return Some(err);
        }
        let table = mount_table();
        let labels = device_labels();
        let m = mount_for(&res.path, &table);
        self.volume_label = volume_label(&m, &labels);
        let vols = list_volumes();
        let here = format!("{}/", res.path.to_string_lossy().trim_end_matches('/'));
        let mut best_lbl = "/".to_string();
        let mut best_ic = "drive-harddisk".to_string();
        let mut best_len = 0usize;
        for v in &vols {
            let pref = format!("{}/", v.root.to_string_lossy().trim_end_matches('/'));
            if here.starts_with(&pref) && pref.len() >= best_len {
                best_len = pref.len();
                best_lbl = v.label.clone();
                best_ic = v.icon.clone();
            }
        }
        self.drive_combo_label = best_lbl;
        self.drive_combo_icon = best_ic;
        self.fs_free = res.free;
        self.fs_total = res.total;

        if res.is_reload && res.path == self.path {
            let cur = self.current_entry().map(|e| (e.name.clone(), e.up));
            let old_row = self.cursor_row;
            let old_scroll = self.scroll_row;
            let prev_sizes: HashMap<String, i64> = self
                .all_entries
                .iter()
                .filter(|e| e.is_dir && e.dir_size >= 0)
                .map(|e| (e.name.clone(), e.dir_size))
                .collect();
            let mut entries = res.entries;
            for e in &mut entries {
                if e.is_dir {
                    if let Some(&sz) = prev_sizes.get(&e.name) {
                        e.dir_size = sz;
                    }
                }
            }
            self.all_entries = entries;
            self.vlist_title = res.vlist_title;
            self.up_entry = if self.path != Path::new("/") {
                Some(Entry::new(
                    "..".into(),
                    self.path
                        .parent()
                        .unwrap_or_else(|| Path::new("/"))
                        .to_path_buf(),
                    true,
                    false,
                    0,
                    0,
                    (false, true, false),
                ))
            } else {
                None
            };
            self.rebuild();
            let target_row = if let Some(ref sel) = res.select {
                self.row_of(sel, false)
            } else if let Some((ref name, up)) = cur {
                self.row_of(name, up)
            } else {
                None
            };
            self.scroll_row = old_scroll;
            let r = target_row.unwrap_or_else(|| old_row.min(self.entries.len().saturating_sub(1)));
            self.set_row(r, visible_rows);
            return None;
        }

        // Full navigation
        if !self.path.as_os_str().is_empty() {
            if let Some(cur) = self.current_entry() {
                if !cur.up {
                    self.positions.insert(self.path.clone(), cur.name.clone());
                }
            }
        }
        if res.add_history && !self.path.as_os_str().is_empty() && self.path != res.path {
            self.back.push(self.path.clone());
            if self.back.len() > 50 {
                let drain = self.back.len() - 50;
                self.back.drain(0..drain);
            }
            self.fwd.clear();
        }
        if self.path != res.path || self.archive_vfs.is_some() {
            self.size_gen = self.size_gen.wrapping_add(1);
            self.size_cancel.store(true, AtomicOrdering::Relaxed);
            self.size_cancel = Arc::new(AtomicBool::new(false));
            self.marked.clear();
            self.filter.clear();
        }
        self.archive_vfs = None;
        self.path = res.path.clone();
        self.vlist_title = res.vlist_title;
        self.all_entries = res.entries;
        self.up_entry = if self.path != Path::new("/") {
            Some(Entry::new(
                "..".into(),
                self.path
                    .parent()
                    .unwrap_or_else(|| Path::new("/"))
                    .to_path_buf(),
                true,
                false,
                0,
                0,
                (false, true, false),
            ))
        } else {
            None
        };
        self.rebuild();
        let row = res
            .select
            .as_deref()
            .and_then(|n| self.row_of(n, false))
            .unwrap_or(0);
        self.scroll_row = 0;
        self.set_row(row, visible_rows);
        if let Some(tab) = self.tabs.get_mut(self.cur_tab) {
            tab.path = self.path.clone();
            tab.archive_vfs = None;
        }
        None
    }

    /// Apply a virtual archive directory listing to this panel.
    pub fn apply_archive_listing(
        &mut self,
        vfs: ArchiveVfs,
        entries: Vec<Entry>,
        select: Option<&str>,
        visible_rows: usize,
    ) {
        self.load_gen = self.load_gen.wrapping_add(1);
        self.loading_path = None;
        self.size_gen = self.size_gen.wrapping_add(1);
        self.size_cancel.store(true, AtomicOrdering::Relaxed);
        self.size_cancel = Arc::new(AtomicBool::new(false));
        self.marked.clear();
        self.filter.clear();
        self.vlist_title = None;

        // Keep `self.path` pointing at the real directory holding the archive so drive/space/fallback ops remain sane.
        if let Some(par) = vfs.archive_path.parent() {
            self.path = par.to_path_buf();
        }
        self.archive_vfs = Some(vfs.clone());
        self.all_entries = entries;
        self.up_entry = Some(Entry::new(
            "..".into(),
            vfs.archive_path.clone(),
            true,
            false,
            0,
            0,
            (false, true, false),
        ));
        self.rebuild();
        let row = select.and_then(|n| self.row_of(n, false)).unwrap_or(0);
        self.scroll_row = 0;
        self.set_row(row, visible_rows);
        if let Some(tab) = self.tabs.get_mut(self.cur_tab) {
            tab.path = self.path.clone();
            tab.archive_vfs = Some(vfs);
        }
    }

    pub fn spawn_dir_size(&mut self, entry_name: &str, tx: mpsc::Sender<DirSizeResult>) {
        let Some(e) = self.all_entries.iter_mut().find(|x| x.is_dir && x.name == entry_name) else {
            return;
        };
        if e.dir_size == -2 {
            return;
        }
        e.dir_size = -2;
        let path = e.path.clone();
        let name = e.name.clone();
        let side = self.side;
        let gen = self.size_gen;
        let dir_path = self.path.clone();
        let cancel = Arc::clone(&self.size_cancel);
        self.rebuild();

        thread::spawn(move || {
            let bytes = tree_size(&path, &cancel);
            if !cancel.load(AtomicOrdering::Relaxed) {
                let _ = tx.send(DirSizeResult {
                    side,
                    gen,
                    dir_path,
                    name,
                    bytes,
                });
                wake_main_loop();
            }
        });
    }

    pub fn apply_dir_size(&mut self, res: DirSizeResult, visible_rows: usize) {
        if res.gen != self.size_gen || res.dir_path != self.path {
            return;
        }
        if let Some(e) = self.all_entries.iter_mut().find(|x| x.name == res.name) {
            e.dir_size = res.bytes as i64;
        }
        let cur = self.current_entry().map(|e| (e.name.clone(), e.up));
        self.rebuild();
        if let Some((name, up)) = cur {
            if let Some(r) = self.row_of(&name, up) {
                self.set_row(r, visible_rows);
            }
        }
    }

    pub fn store_current_tab(&mut self) {
        let cursor = self
            .current_entry()
            .filter(|e| !e.up)
            .map(|e| e.name.clone());
        let path = self.path.clone();
        let vfs = self.archive_vfs.clone();
        let back = self.back.clone();
        let fwd = self.fwd.clone();
        let sort_col = self.sort_col;
        let sort_desc = self.sort_desc;
        if let Some(t) = self.tabs.get_mut(self.cur_tab) {
            t.path = path;
            t.archive_vfs = vfs;
            t.back = back;
            t.fwd = fwd;
            t.sort_col = sort_col;
            t.sort_desc = sort_desc;
            t.cursor = cursor;
        }
    }

    pub fn new_tab(&mut self, path: Option<PathBuf>) -> usize {
        self.store_current_tab();
        let p = path.unwrap_or_else(|| self.path.clone());
        let mut t = FolderTab::new(p, self.sort_col, self.sort_desc);
        t.cursor = self
            .current_entry()
            .filter(|e| !e.up)
            .map(|e| e.name.clone());
        let idx = self.cur_tab + 1;
        self.tabs.insert(idx, t);
        idx
    }

    pub fn close_tab(&mut self, idx: usize) -> Option<usize> {
        if self.tabs.len() < 2 || idx >= self.tabs.len() {
            return None;
        }
        self.tabs.remove(idx);
        if self.cur_tab >= self.tabs.len() {
            self.cur_tab = self.tabs.len() - 1;
        } else if idx < self.cur_tab {
            self.cur_tab -= 1;
        }
        Some(self.cur_tab)
    }

    pub fn close_other_tabs(&mut self) {
        self.store_current_tab();
        let cur = self.tabs[self.cur_tab].clone();
        self.tabs = vec![cur];
        self.cur_tab = 0;
    }

    pub fn switch_tab_state(&mut self, idx: usize) -> Option<(PathBuf, Option<String>)> {
        if idx >= self.tabs.len() || idx == self.cur_tab {
            return None;
        }
        self.store_current_tab();
        self.cur_tab = idx;
        let t = self.tabs[idx].clone();
        self.back = t.back;
        self.fwd = t.fwd;
        self.sort_col = t.sort_col;
        self.sort_desc = t.sort_desc;
        Some((t.path, t.cursor))
    }

    pub fn start_quick_search(&mut self, ch: &str, filter_mode: bool, visible_rows: usize) {
        self.quick.active = true;
        self.quick.filter_mode = filter_mode;
        if filter_mode && ch.is_empty() {
            self.quick.text = self.filter.clone();
        } else {
            self.quick.text = ch.to_string();
        }
        if filter_mode {
            let txt = self.quick.text.clone();
            self.set_filter(&txt, visible_rows);
        } else {
            self.quick_find(false, 1, visible_rows);
        }
    }

    pub fn quick_find(&mut self, from_next: bool, step: isize, visible_rows: usize) {
        if self.quick.text.is_empty() || self.entries.is_empty() {
            return;
        }
        let mut pat = self.quick.text.to_lowercase();
        if !pat.ends_with('*') {
            pat.push('*');
        }
        let n = self.entries.len();
        let cur = self.cursor_row;
        for i in 0..n {
            let r = if from_next {
                ((cur as isize + (i as isize + 1) * step).rem_euclid(n as isize)) as usize
            } else {
                i
            };
            let e = &self.entries[r];
            if !e.up && glob_match(&pat, &e.name) {
                self.set_row(r, visible_rows);
                return;
            }
        }
    }
}

pub fn normalize_path(path: &Path) -> PathBuf {
    let mut comps = Vec::new();
    for c in path.components() {
        match c {
            std::path::Component::RootDir => {
                comps.clear();
                comps.push(std::ffi::OsString::from("/"));
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if comps.len() > 1 {
                    comps.pop();
                }
            }
            std::path::Component::Normal(s) => comps.push(s.to_os_string()),
            std::path::Component::Prefix(p) => comps.push(p.as_os_str().to_os_string()),
        }
    }
    if comps.is_empty() {
        PathBuf::from("/")
    } else {
        let mut out = PathBuf::new();
        for c in comps {
            out.push(c);
        }
        out
    }
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        return PathBuf::from(env::var("HOME").unwrap_or_else(|_| "/".into()));
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        let home = env::var("HOME").unwrap_or_else(|_| "/".into());
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(trimmed)
}

pub fn is_inside(child: &Path, parent: &Path) -> bool {
    let c = fs::canonicalize(child).unwrap_or_else(|_| normalize_path(child));
    let p = fs::canonicalize(parent).unwrap_or_else(|_| normalize_path(parent));
    c == p || c.starts_with(&p)
}

// ---------------------------------------------------------------------------
// Async File Operations (Copy / Move / Trash / Delete)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileOpKind {
    Copy,
    Move,
    Trash,
    Delete,
}

impl FileOpKind {
    pub fn title(self) -> &'static str {
        match self {
            FileOpKind::Copy => i18n::tr("Copying"),
            FileOpKind::Move => i18n::tr("Moving"),
            FileOpKind::Trash => i18n::tr("Moving to Trash"),
            FileOpKind::Delete => i18n::tr("Deleting"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ConflictPrompt {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub src_size: u64,
    pub src_mtime: i64,
    pub dst_size: u64,
    pub dst_mtime: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictResolution {
    Overwrite,
    OverwriteAll,
    Skip,
    SkipAll,
    OverwriteOlderAll,
    AutoRename,
    AutoRenameAll,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConflictPolicy {
    Ask,
    OverwriteAll,
    SkipAll,
    OverwriteOlderAll,
    AutoRenameAll,
}

#[derive(Debug)]
pub struct FileOpProgress {
    pub kind: FileOpKind,
    pub bytes_done: AtomicU64,
    pub bytes_total: AtomicU64,
    pub files_done: AtomicU64,
    pub files_total: AtomicU64,
    pub cancelled: AtomicBool,
    pub done: AtomicBool,
    pub backgrounded: AtomicBool,
    pub current: Mutex<String>,
    pub current_dst: Mutex<String>,
    pub errors: Mutex<Vec<String>>,
    pub done_sources: Mutex<Vec<PathBuf>>,
    pub pending_conflict: Mutex<Option<(ConflictPrompt, mpsc::Sender<ConflictResolution>)>>,
    pub started: Instant,
}

impl FileOpProgress {
    pub fn new(kind: FileOpKind) -> Arc<Self> {
        Arc::new(Self {
            kind,
            bytes_done: AtomicU64::new(0),
            bytes_total: AtomicU64::new(0),
            files_done: AtomicU64::new(0),
            files_total: AtomicU64::new(0),
            cancelled: AtomicBool::new(false),
            done: AtomicBool::new(false),
            backgrounded: AtomicBool::new(false),
            current: Mutex::new(String::new()),
            current_dst: Mutex::new(String::new()),
            errors: Mutex::new(Vec::new()),
            done_sources: Mutex::new(Vec::new()),
            pending_conflict: Mutex::new(None),
            started: Instant::now(),
        })
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, AtomicOrdering::Release);
        if let Ok(mut slot) = self.pending_conflict.lock() {
            if let Some((_, tx)) = slot.take() {
                let _ = tx.send(ConflictResolution::Cancel);
            }
        }
    }

    pub fn take_pending_conflict(&self) -> Option<(ConflictPrompt, mpsc::Sender<ConflictResolution>)> {
        self.pending_conflict.lock().ok()?.take()
    }

    pub fn fraction(&self) -> f32 {
        let bt = self.bytes_total.load(AtomicOrdering::Relaxed);
        if bt > 0 {
            (self.bytes_done.load(AtomicOrdering::Relaxed) as f64 / bt as f64).clamp(0.0, 1.0)
                as f32
        } else {
            let ft = self.files_total.load(AtomicOrdering::Relaxed);
            if ft > 0 {
                (self.files_done.load(AtomicOrdering::Relaxed) as f64 / ft as f64).clamp(0.0, 1.0)
                    as f32
            } else if self.done.load(AtomicOrdering::Relaxed) {
                1.0
            } else {
                0.0
            }
        }
    }
}

/// Resolve a file conflict between `src` and an existing `dst`.
/// Returns `Ok(Some(effective_dst))` to proceed writing to `effective_dst`,
/// `Ok(None)` to skip this file cleanly, or `Err(Interrupted)` if cancelled.
fn resolve_file_conflict(
    src: &Path,
    dst: &Path,
    prog: &FileOpProgress,
    policy: &mut ConflictPolicy,
) -> io::Result<Option<PathBuf>> {
    let Ok(dst_md) = fs::symlink_metadata(dst) else {
        return Ok(Some(dst.to_path_buf()));
    };
    if dst_md.is_dir() && !dst_md.file_type().is_symlink() {
        // Merging directory into existing directory doesn't conflict on the dir itself;
        // conflicts are checked per child file inside.
        return Ok(Some(dst.to_path_buf()));
    }
    let src_md = fs::symlink_metadata(src)?;
    let src_size = if src_md.is_dir() { 0 } else { src_md.len() };
    let dst_size = dst_md.len();
    let src_mtime = src_md.mtime();
    let dst_mtime = dst_md.mtime();

    match *policy {
        ConflictPolicy::OverwriteAll => return Ok(Some(dst.to_path_buf())),
        ConflictPolicy::SkipAll => {
            prog.bytes_done.fetch_add(src_size, AtomicOrdering::Relaxed);
            prog.files_done.fetch_add(1, AtomicOrdering::Relaxed);
            return Ok(None);
        }
        ConflictPolicy::OverwriteOlderAll => {
            if src_mtime > dst_mtime + 2 {
                return Ok(Some(dst.to_path_buf()));
            }
            prog.bytes_done.fetch_add(src_size, AtomicOrdering::Relaxed);
            prog.files_done.fetch_add(1, AtomicOrdering::Relaxed);
            return Ok(None);
        }
        ConflictPolicy::AutoRenameAll => return Ok(Some(unique_name(dst))),
        ConflictPolicy::Ask => {}
    }

    let (tx, rx) = mpsc::channel();
    let prompt = ConflictPrompt {
        src: src.to_path_buf(),
        dst: dst.to_path_buf(),
        src_size,
        src_mtime,
        dst_size,
        dst_mtime,
    };
    if let Ok(mut slot) = prog.pending_conflict.lock() {
        *slot = Some((prompt, tx));
    }
    wake_main_loop();
    let choice = loop {
        if prog.cancelled.load(AtomicOrdering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(c) => break c,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break ConflictResolution::Cancel,
        }
    };

    match choice {
        ConflictResolution::Overwrite => Ok(Some(dst.to_path_buf())),
        ConflictResolution::OverwriteAll => {
            *policy = ConflictPolicy::OverwriteAll;
            Ok(Some(dst.to_path_buf()))
        }
        ConflictResolution::Skip => {
            prog.bytes_done.fetch_add(src_size, AtomicOrdering::Relaxed);
            prog.files_done.fetch_add(1, AtomicOrdering::Relaxed);
            Ok(None)
        }
        ConflictResolution::SkipAll => {
            *policy = ConflictPolicy::SkipAll;
            prog.bytes_done.fetch_add(src_size, AtomicOrdering::Relaxed);
            prog.files_done.fetch_add(1, AtomicOrdering::Relaxed);
            Ok(None)
        }
        ConflictResolution::OverwriteOlderAll => {
            *policy = ConflictPolicy::OverwriteOlderAll;
            if src_mtime > dst_mtime + 2 {
                Ok(Some(dst.to_path_buf()))
            } else {
                prog.bytes_done.fetch_add(src_size, AtomicOrdering::Relaxed);
                prog.files_done.fetch_add(1, AtomicOrdering::Relaxed);
                Ok(None)
            }
        }
        ConflictResolution::AutoRename => Ok(Some(unique_name(dst))),
        ConflictResolution::AutoRenameAll => {
            *policy = ConflictPolicy::AutoRenameAll;
            Ok(Some(unique_name(dst)))
        }
        ConflictResolution::Cancel => {
            prog.cancelled.store(true, AtomicOrdering::Release);
            Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"))
        }
    }
}

pub fn unique_name(path: &Path) -> PathBuf {
    if !path.exists() && fs::symlink_metadata(path).is_err() {
        return path.to_path_buf();
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("/"));
    let fname = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let (stem, ext) = match fname.rsplit_once('.') {
        Some((b, e)) if !b.is_empty() => (b.to_string(), format!(".{e}")),
        _ => (fname, String::new()),
    };
    for n in 2..10_000 {
        let cand = parent.join(format!("{stem} ({n}){ext}"));
        if fs::symlink_metadata(&cand).is_err() {
            return cand;
        }
    }
    parent.join(format!("{stem} (copy){ext}"))
}

fn copy_file_chunked(src: &Path, dst: &Path, prog: &FileOpProgress) -> io::Result<()> {
    let mut inf = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(src)?;
    let md = inf.metadata()?;
    if !md.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to copy non-regular file (FIFO, device, or socket)",
        ));
    }
    if let Ok(dmd) = fs::symlink_metadata(dst) {
        if dmd.file_type().is_symlink() {
            fs::remove_file(dst)?;
        }
    }
    let mut outf = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dst)?;
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        if prog.cancelled.load(AtomicOrdering::Relaxed) {
            let _ = fs::remove_file(dst);
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let n = inf.read(&mut buf)?;
        if n == 0 {
            break;
        }
        outf.write_all(&buf[..n])?;
        prog.bytes_done
            .fetch_add(n as u64, AtomicOrdering::Relaxed);
    }
    let _ = outf.set_permissions(md.permissions());
    Ok(())
}

fn set_dir_permissions_no_symlink(dir: &Path, perms: fs::Permissions) -> io::Result<()> {
    let md = fs::symlink_metadata(dir)?;
    if md.file_type().is_symlink() || !md.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to set permissions through symlink",
        ));
    }
    let cpath = CString::new(dir.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid directory path"))?;
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let rc = unsafe { libc::fchmod(fd, (perms.mode() & 0o7777) as libc::mode_t) };
    let err = io::Error::last_os_error();
    unsafe { libc::close(fd) };
    if rc != 0 {
        return Err(err);
    }
    Ok(())
}

fn copy_recursive(
    src: &Path,
    dst: &Path,
    prog: &FileOpProgress,
    policy: &mut ConflictPolicy,
) -> io::Result<bool> {
    if prog.cancelled.load(AtomicOrdering::Relaxed) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
    }
    if let Ok(mut cur) = prog.current.lock() {
        *cur = src
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| src.display().to_string());
    }
    if let Ok(mut cdst) = prog.current_dst.lock() {
        *cdst = dst.display().to_string();
    }
    let md = fs::symlink_metadata(src)?;
    if md.file_type().is_symlink() {
        let Some(target_dst) = resolve_file_conflict(src, dst, prog, policy)? else {
            return Ok(false);
        };
        let target = fs::read_link(src)?;
        if fs::symlink_metadata(&target_dst).is_ok() {
            let _ = fs::remove_file(&target_dst);
        }
        std::os::unix::fs::symlink(target, &target_dst)?;
        prog.files_done.fetch_add(1, AtomicOrdering::Relaxed);
        return Ok(true);
    }
    if md.is_dir() {
        if let Ok(dmd) = fs::symlink_metadata(dst) {
            if dmd.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing to copy directory through existing symlink",
                ));
            }
        }
        fs::create_dir_all(dst)?;
        let mut all_copied = true;
        for ent in fs::read_dir(src)? {
            let ent = ent?;
            let child_src = ent.path();
            let child_dst = dst.join(ent.file_name());
            if !copy_recursive(&child_src, &child_dst, prog, policy)? {
                all_copied = false;
            }
        }
        let _ = set_dir_permissions_no_symlink(dst, md.permissions());
        prog.files_done.fetch_add(1, AtomicOrdering::Relaxed);
        Ok(all_copied)
    } else {
        if !md.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to copy non-regular file (FIFO, device, or socket)",
            ));
        }
        let Some(target_dst) = resolve_file_conflict(src, dst, prog, policy)? else {
            return Ok(false);
        };
        copy_file_chunked(src, &target_dst, prog)?;
        prog.files_done.fetch_add(1, AtomicOrdering::Relaxed);
        Ok(true)
    }
}

fn move_to_trash(path: &Path) -> io::Result<()> {
    let data_home = paths::xdg_base(XdgKind::Data);
    let trash_files = data_home.join("Trash").join("files");
    let trash_info = data_home.join("Trash").join("info");
    fs::create_dir_all(&trash_files)?;
    fs::create_dir_all(&trash_info)?;

    let base = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "item".into());
    let dest = unique_name(&trash_files.join(&base));
    let dest_name = dest
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or(base);
    let info_path = trash_info.join(format!("{dest_name}.trashinfo"));

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let t = now as libc::time_t;
    unsafe {
        libc::localtime_r(&t, &mut tm);
    }
    let stamp = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    );
    let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let enc_path = percent_encode_path(&abs.to_string_lossy());
    let info_body = format!("[Trash Info]\nPath={enc_path}\nDeletionDate={stamp}\n");
    fs::write(&info_path, info_body)?;

    if fs::rename(path, &dest).is_err() {
        // Cross-device trash: copy + remove
        let dummy = FileOpProgress::new(FileOpKind::Copy);
        let mut pol = ConflictPolicy::OverwriteAll;
        if let Err(e) = copy_recursive(path, &dest, &dummy, &mut pol) {
            let _ = fs::remove_file(&info_path);
            return Err(e);
        }
        let md = fs::symlink_metadata(path)?;
        if md.is_dir() && !md.file_type().is_symlink() {
            fs::remove_dir_all(path)?;
        } else {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

fn percent_encode_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        let ok = b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~');
        if ok {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// Spawn a non-blocking background file operation (Copy, Move, Trash, or Delete)
/// with default overwrite policy (used by non-interactive tests / quick callers).
pub fn spawn_file_op(
    kind: FileOpKind,
    sources: Vec<PathBuf>,
    dest_dir: Option<PathBuf>,
    rename_to: Option<String>,
    duplicate_on_same_dir: bool,
) -> Arc<FileOpProgress> {
    spawn_file_op_inner(
        kind,
        sources,
        dest_dir,
        rename_to,
        duplicate_on_same_dir,
        ConflictPolicy::OverwriteAll,
        None,
    )
}

/// Spawn a non-blocking background file operation with interactive conflict prompts
/// (`ConflictDialog`) whenever a destination file already exists.
pub fn spawn_file_op_interactive(
    kind: FileOpKind,
    sources: Vec<PathBuf>,
    dest_dir: Option<PathBuf>,
    rename_to: Option<String>,
    duplicate_on_same_dir: bool,
    cleanup_temp_dir: Option<PathBuf>,
) -> Arc<FileOpProgress> {
    spawn_file_op_inner(
        kind,
        sources,
        dest_dir,
        rename_to,
        duplicate_on_same_dir,
        ConflictPolicy::Ask,
        cleanup_temp_dir,
    )
}

fn spawn_file_op_inner(
    kind: FileOpKind,
    sources: Vec<PathBuf>,
    dest_dir: Option<PathBuf>,
    rename_to: Option<String>,
    duplicate_on_same_dir: bool,
    initial_policy: ConflictPolicy,
    cleanup_temp_dir: Option<PathBuf>,
) -> Arc<FileOpProgress> {
    let prog = FileOpProgress::new(kind);
    let p = Arc::clone(&prog);
    thread::spawn(move || {
        let mut policy = initial_policy;
        // Pre-scan totals for accurate progress bar
        let mut total_bytes = 0u64;
        let mut total_files = 0u64;
        for src in &sources {
            if p.cancelled.load(AtomicOrdering::Relaxed) {
                break;
            }
            if matches!(kind, FileOpKind::Copy | FileOpKind::Move) {
                total_bytes = total_bytes.saturating_add(tree_size(src, &p.cancelled));
            }
            total_files += 1;
        }
        p.bytes_total.store(total_bytes, AtomicOrdering::Relaxed);
        p.files_total.store(total_files, AtomicOrdering::Relaxed);

        for src in sources {
            if p.cancelled.load(AtomicOrdering::Relaxed) {
                break;
            }
            if let Ok(mut cur) = p.current.lock() {
                *cur = src
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| src.display().to_string());
            }
            let res: io::Result<()> = match kind {
                FileOpKind::Copy => {
                    let Some(ref ddir) = dest_dir else {
                        break;
                    };
                    let name = rename_to.clone().unwrap_or_else(|| {
                        src.file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "file".into())
                    });
                    let mut dst = ddir.join(name);
                    if duplicate_on_same_dir && dst == src {
                        dst = unique_name(&dst);
                    }
                    if let Ok(mut cdst) = p.current_dst.lock() {
                        *cdst = dst.display().to_string();
                    }
                    if dst == src {
                        Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            "source and destination are identical",
                        ))
                    } else if src.is_dir() && is_inside(&dst, &src) {
                        Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "cannot copy directory into itself",
                        ))
                    } else {
                        copy_recursive(&src, &dst, &p, &mut policy).map(|_| ())
                    }
                }
                FileOpKind::Move => {
                    let Some(ref ddir) = dest_dir else {
                        break;
                    };
                    let name = rename_to.clone().unwrap_or_else(|| {
                        src.file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "file".into())
                    });
                    let dst = ddir.join(name);
                    if let Ok(mut cdst) = p.current_dst.lock() {
                        *cdst = dst.display().to_string();
                    }
                    if dst == src {
                        Ok(())
                    } else if src.is_dir() && is_inside(&dst, &src) {
                        Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "cannot move directory into itself",
                        ))
                    } else {
                        // Check conflict before rename so existing files are NEVER blindly overwritten!
                        let src_is_dir = fs::symlink_metadata(&src)
                            .map(|m| m.is_dir() && !m.file_type().is_symlink())
                            .unwrap_or(false);
                        let dst_exists = fs::symlink_metadata(&dst).is_ok();
                        if !src_is_dir && dst_exists {
                            match resolve_file_conflict(&src, &dst, &p, &mut policy) {
                                Ok(None) => Ok(()), // skipped cleanly
                                Err(e) => Err(e),
                                Ok(Some(eff_dst)) => {
                                    if fs::rename(&src, &eff_dst).is_ok() {
                                        let sz = tree_size(&eff_dst, &p.cancelled);
                                        p.bytes_done.fetch_add(sz, AtomicOrdering::Relaxed);
                                        p.files_done.fetch_add(1, AtomicOrdering::Relaxed);
                                        Ok(())
                                    } else {
                                        match fs::symlink_metadata(&src) {
                                            Ok(smd) if smd.file_type().is_symlink() => {
                                                fs::read_link(&src).and_then(|target| {
                                                    if fs::symlink_metadata(&eff_dst).is_ok() {
                                                        let _ = fs::remove_file(&eff_dst);
                                                    }
                                                    std::os::unix::fs::symlink(target, &eff_dst)
                                                })
                                                .and_then(|_| fs::remove_file(&src))
                                                .map(|_| {
                                                    p.files_done.fetch_add(1, AtomicOrdering::Relaxed);
                                                })
                                            }
                                            Ok(_) => copy_file_chunked(&src, &eff_dst, &p)
                                                .and_then(|_| fs::remove_file(&src))
                                                .map(|_| {
                                                    p.files_done.fetch_add(1, AtomicOrdering::Relaxed);
                                                }),
                                            Err(e) => Err(e),
                                        }
                                    }
                                }
                            }
                        } else if !dst_exists && fs::rename(&src, &dst).is_ok() {
                            let sz = tree_size(&dst, &p.cancelled);
                            p.bytes_done.fetch_add(sz, AtomicOrdering::Relaxed);
                            p.files_done.fetch_add(1, AtomicOrdering::Relaxed);
                            Ok(())
                        } else {
                            copy_recursive(&src, &dst, &p, &mut policy).and_then(|all_copied| {
                                if !all_copied {
                                    return Ok(());
                                }
                                let md = fs::symlink_metadata(&src)?;
                                if md.is_dir() && !md.file_type().is_symlink() {
                                    fs::remove_dir_all(&src)
                                } else {
                                    fs::remove_file(&src)
                                }
                            })
                        }
                    }
                }
                FileOpKind::Trash => move_to_trash(&src).map(|_| {
                    p.files_done.fetch_add(1, AtomicOrdering::Relaxed);
                }),
                FileOpKind::Delete => {
                    let md = fs::symlink_metadata(&src);
                    let r = match md {
                        Ok(m) if m.is_dir() && !m.file_type().is_symlink() => {
                            fs::remove_dir_all(&src)
                        }
                        Ok(_) => fs::remove_file(&src),
                        Err(e) => Err(e),
                    };
                    if r.is_ok() {
                        p.files_done.fetch_add(1, AtomicOrdering::Relaxed);
                    }
                    r
                }
            };
            match res {
                Ok(()) => {
                    if let Ok(mut done) = p.done_sources.lock() {
                        done.push(src);
                    }
                }
                Err(e) => {
                    if !p.cancelled.load(AtomicOrdering::Relaxed) {
                        if let Ok(mut errs) = p.errors.lock() {
                            errs.push(format!("{}: {e}", src.display()));
                        }
                    }
                }
            }
        }
        if let Some(tmp) = cleanup_temp_dir {
            let _ = fs::remove_dir_all(tmp);
        }
        p.done.store(true, AtomicOrdering::Release);
        wake_main_loop();
    });
    prog
}

pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b':' | b'+' | b'=')
        })
    {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\"'\"'");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

pub fn split_shell_words(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escape = false;
    for ch in cmd.chars() {
        if escape {
            cur.push(ch);
            escape = false;
            continue;
        }
        if ch == '\\' && !in_single {
            escape = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if ch.is_whitespace() && !in_single && !in_double {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            continue;
        }
        cur.push(ch);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

#[cfg(test)]
mod inline_rename_tests {
    use super::*;

    fn ed(name: &str, is_dir: bool) -> InlineEdit {
        InlineEdit::new(name, is_dir, PathBuf::from("/x").join(name))
    }

    #[test]
    fn stem_excludes_extension() {
        assert_eq!(rename_stem_len("file_07.txt", false), 7);
        assert_eq!(rename_stem_len("archive.tar.gz", false), 11);
        assert_eq!(rename_stem_len("Нотатки.txt", false), 7);
        assert_eq!(rename_stem_len(".bashrc", false), 7);
        assert_eq!(rename_stem_len("noext", false), 5);
        assert_eq!(rename_stem_len("folder.d", true), 8);
    }

    #[test]
    fn typing_replaces_name_and_keeps_extension() {
        let mut e = ed("file_07.txt", false);
        assert_eq!(e.selection(), Some((0, 7)));
        for c in "звіт".chars() {
            e.insert_char(c);
        }
        assert_eq!(e.text, "звіт.txt");
        assert_eq!(e.cursor, 4);
    }

    #[test]
    fn folder_typing_replaces_whole_name() {
        let mut e = ed("beta.old", true);
        e.insert_char('x');
        assert_eq!(e.text, "x");
    }

    #[test]
    fn editing_keys() {
        let mut e = ed("abc.txt", false);
        e.right(); // collapse selection to its end
        assert_eq!((e.cursor, e.sel_all), (3, false));
        e.backspace();
        assert_eq!(e.text, "ab.txt");
        e.home();
        e.delete();
        assert_eq!(e.text, "b.txt");
        e.end();
        e.insert_char('!');
        assert_eq!(e.text, "b.txt!");
        let mut e = ed("abc.txt", false);
        e.left();
        assert_eq!(e.cursor, 0);
        let mut e = ed("abc.txt", false);
        e.backspace();
        assert_eq!((e.text.as_str(), e.cursor), (".txt", 0));
    }

    fn scratch(tag: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let d = env::temp_dir().join(format!("nfua-cmd-rename-{tag}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn rename_onto_existing_entry_is_detected() {
        let d = scratch("exists");
        let a = d.join("a.txt");
        let b = d.join("b.txt");
        fs::write(&a, "A").unwrap();
        fs::write(&b, "B").unwrap();
        assert!(rename_would_replace(&a, &b));
        assert!(!rename_would_replace(&a, &d.join("c.txt")));
        fs::create_dir(d.join("sub")).unwrap();
        assert!(rename_would_replace(&a, &d.join("sub")));
        // a hard link to the same file is not "another" entry
        fs::hard_link(&a, d.join("a-link.txt")).unwrap();
        assert!(!rename_would_replace(&a, &d.join("a-link.txt")));
        assert_eq!(fs::read_to_string(&b).unwrap(), "B");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn copy_never_follows_dst_symlinks_and_refuses_fifo() {
        let d = scratch("copysec");
        let victim = d.join("victim.txt");
        fs::write(&victim, "keep-me").unwrap();
        let src = d.join("src.txt");
        fs::write(&src, "overwrite").unwrap();
        let dst_link = d.join("dst_link.txt");
        std::os::unix::fs::symlink(&victim, &dst_link).unwrap();

        let prog = FileOpProgress::new(FileOpKind::Copy);
        copy_file_chunked(&src, &dst_link, &prog).unwrap();
        // Victim target must stay intact; dst_link is now a regular file replacing the symlink.
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep-me");
        assert!(!fs::symlink_metadata(&dst_link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&dst_link).unwrap(), "overwrite");

        // Directory copy through destination symlink must be refused.
        let src_dir = d.join("srcdir");
        let target_dir = d.join("targetdir");
        fs::create_dir(&src_dir).unwrap();
        fs::create_dir(&target_dir).unwrap();
        fs::write(src_dir.join("x"), "1").unwrap();
        let dst_dir_link = d.join("dstdir_link");
        std::os::unix::fs::symlink(&target_dir, &dst_dir_link).unwrap();
        let mut pol = ConflictPolicy::OverwriteAll;
        assert!(copy_recursive(&src_dir, &dst_dir_link, &prog, &mut pol).is_err());
        assert!(!target_dir.join("x").exists());

        // Copy of a FIFO must fail immediately without blocking.
        let fifo = d.join("pipe");
        let cfifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(cfifo.as_ptr(), 0o600) }, 0);
        assert!(copy_file_chunked(&fifo, &d.join("out.txt"), &prog).is_err());

        fs::remove_dir_all(&d).unwrap();
    }
}
