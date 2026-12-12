//! Compact in-memory search index + fast resilient directory walker + incremental updates.
//!
//! Design goals:
//! - Tiny memory footprint: one flat 40-byte `Entry` per file/folder (parent + intrusive
//!   first-child / next-sibling links, no per-directory `Vec`s), every name stored once in a
//!   contiguous `names_arena` (full paths rebuilt on demand from the parent chain), and compact
//!   [`TokenIndex`] inverted indexes (sorted token arena + varint-gap postings, no per-token heap
//!   allocation), plus post-build `shrink_to_fit()` and `malloc_trim(0)`.
//! - Sub-millisecond prefix & multi-word queries via binary-searched sorted-token range scans
//!   seeded from the rarest query word.
//! - Mount-boundary (`st_dev`), symlink-loop, bind-mount-loop (`(dev, ino)`), `EACCES`,
//!   non-UTF-8 filename, and FIFO (`O_NONBLOCK | O_NOFOLLOW | O_NOATIME`) safety with zero panics.

use crate::config::{
    classify_kind, is_binary_ext, is_secret_name, scrub_content, strip_markup, Excluder,
    SearchConfig, C_DONE, C_NONE, C_SECRET, C_TOOBIG, F_DIR, F_HIDDEN, F_LINK,
    F_PRIVATE, F_SECRET, F_SKIPPED, K_ARCHIVE, K_FOLDER, K_MUSIC, K_PICTURE, K_VIDEO,
};
use crate::textutil::{fold, name_tokens};
use crate::tokidx::TokenIndex;
use nfua_common_rs::paths;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::io::FromRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static INDEX_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

const MAX_WALK_DEPTH: usize = 128;
const INDEX_SNAP_MAGIC: &[u8; 8] = b"NFUAIDX1";
/// Strict bounds so indexing 200k+ files + 70k+ content docs stays < 50 MB RAM (never 1.5 GB!).
const MAX_CONTENT_TOKENS_PER_FILE: usize = 120;
const MAX_CONTENT_VOCAB: usize = 30_000;
const MAX_POSTING_IDS_PER_TOKEN: usize = 256;
/// Skip full-content indexing on any single flat folder with more than 2.5k entries.
pub const MAX_FLAT_FOLDER_CONTENT_FILES: usize = 2_500;
/// Hard anti-inode-bomb cap on a single flat folder: any directory exceeding 15k direct
/// entries (e.g. a 1M-file benchmark dump or file-flood bomb) is auto-skipped (`F_SKIPPED`)
/// immediately without `lstat()`ing its children or wasting RAM/inotify watches.
pub const MAX_FLAT_FOLDER_ENTRIES: usize = 15_000;
/// Global safety cap on total indexed entries across all roots (defeats nested inode bombs).
pub const MAX_TOTAL_ENTRIES: usize = 1_500_000;
/// Tighter global entry cap when Low-RAM memory cap mode is active.
pub const MAX_TOTAL_ENTRIES_LOW_RAM: usize = 750_000;
/// Smallest possible on-disk entry record: parent u32 + root u16 + 3 flag bytes + size u64 +
/// mtime i64 + name length u32 (an empty name). Used to reject forged entry counts.
const MIN_SNAP_ENTRY_BYTES: u64 = 4 + 2 + 3 + 8 + 8 + 4;
/// Smallest possible on-disk posting record: token length u32 + ID count u32.
const MIN_SNAP_POSTING_BYTES: u64 = 4 + 4;

/// Hard ceilings for one index: total entries and estimated heap bytes. The byte budget is
/// shared with anything else alive at the same time (see [`SearchIndex::set_reserved_bytes`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexLimits {
    pub bytes: usize,
    pub entries: usize,
}

impl Default for IndexLimits {
    fn default() -> Self {
        Self {
            bytes: usize::MAX,
            entries: MAX_TOTAL_ENTRIES,
        }
    }
}

impl IndexLimits {
    pub fn from_config(cfg: &SearchConfig) -> Self {
        Self {
            bytes: cfg.index_byte_budget(),
            entries: SearchIndex::entry_budget(cfg),
        }
    }
}

/// Why a build or live insert stopped early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetStop {
    Entries,
    Bytes,
}

/// Room left under the budget for one prepared (lock-free) live insert.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Room {
    pub entries: usize,
    pub bytes: usize,
}

impl Room {
    #[cfg(test)]
    pub const UNBOUNDED: Room = Room {
        entries: usize::MAX,
        bytes: usize::MAX,
    };

    pub fn take(&mut self, entries: usize, bytes: usize) {
        self.entries = self.entries.saturating_sub(entries);
        self.bytes = self.bytes.saturating_sub(bytes);
    }
}

/// Reject noisy high-cardinality tokens (pure numbers, hex hashes, UUID fragments, >28 byte blobs)
/// that bloat inverted indexes without helping real human document searches.
fn is_indexable_content_token(w: &str) -> bool {
    let char_count = w.chars().count();
    if char_count < 3 || w.len() > 28 {
        return false;
    }
    let mut has_alpha = false;
    let mut digits = 0usize;
    let mut all_hex = true;
    for ch in w.chars() {
        if ch.is_alphabetic() {
            has_alpha = true;
        }
        if ch.is_ascii_digit() {
            digits += 1;
        }
        if !ch.is_ascii_hexdigit() {
            all_hex = false;
        }
    }
    if !has_alpha {
        return false;
    }
    // Reject hex hashes/IDs (e.g. "a1b2c3d4", "deadbeef01", git SHAs, UUID chunks)
    if all_hex && digits > 0 && w.len() >= 7 {
        return false;
    }
    // Reject log/build artifact tokens packed with digits (e.g. "tmp202612021850")
    if digits >= 5 {
        return false;
    }
    true
}

/// Tune glibc malloc for a long-lived daemon: at most 2 arenas (no per-thread 64 MB arenas that
/// keep freed scan memory resident) and a fixed 128 KiB mmap threshold so big index arrays live
/// in their own mappings and go straight back to the OS when a rebuilt index replaces them.
pub fn tune_allocator() {
    #[cfg(target_env = "gnu")]
    // SAFETY: `mallopt` only adjusts allocator parameters; called at daemon start-up.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
        libc::mallopt(libc::M_MMAP_THRESHOLD, 128 * 1024);
        libc::mallopt(libc::M_TRIM_THRESHOLD, 256 * 1024);
    }
}

/// Release unused glibc arena pages back to the OS (mirrors Python searchd's `_trim()`).
pub fn trim_heap() {
    #[cfg(target_env = "gnu")]
    // SAFETY: `malloc_trim(0)` is safe to invoke on glibc.
    unsafe {
        libc::malloc_trim(0);
    }
}

/// Open a regular file strictly read-only without following symlinks, without blocking on FIFOs,
/// and without modifying `atime` (`O_NOATIME` with fallback on `EPERM`).
pub fn open_ro(path: &Path) -> std::io::Result<File> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "nul in path"))?;
    let base_flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: `c_path` is a valid NUL-terminated C string.
    let mut fd = unsafe { libc::open(c_path.as_ptr(), base_flags | libc::O_NOATIME) };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EPERM) {
            // SAFETY: `c_path` is a valid NUL-terminated C string.
            fd = unsafe { libc::open(c_path.as_ptr(), base_flags) };
        }
    }
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` is a newly opened valid file descriptor.
    let file = unsafe { File::from_raw_fd(fd) };
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(file)
}

/// Decode raw file bytes as UTF-8 text (rejecting binary files with NULs or high control-char ratio).
pub fn decode_text_bytes(data: &[u8]) -> Option<String> {
    if data.is_empty() {
        return Some(String::new());
    }
    let slice = data.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(data);
    let head = &slice[..slice.len().min(8192)];
    if head.contains(&0) {
        return None;
    }
    if let Ok(s) = std::str::from_utf8(slice) {
        return Some(s.to_string());
    }
    let ctrl = head
        .iter()
        .filter(|&&b| b < 9 || (b > 13 && b < 32))
        .count();
    if ctrl > head.len() / 50 {
        return None;
    }
    Some(String::from_utf8_lossy(slice).into_owned())
}

/// Run an external read-only extractor command with sanitized environment, resource caps
/// (`RLIMIT_AS`, `RLIMIT_CORE=0`, `RLIMIT_CPU`), strict wall-clock timeout, and stdout byte cap.
fn run_tool_bounded(
    program: &str,
    args: &[&std::ffi::OsStr],
    timeout_s: u64,
    byte_cap: usize,
) -> Option<Vec<u8>> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| std::ffi::OsString::from("/usr/bin:/bin")),
        )
        .env("LC_ALL", "C.UTF-8")
        .env("LANG", "C.UTF-8")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let cpu_s = timeout_s.clamp(1, 30).saturating_add(2);
    // SAFETY: `setrlimit` with stack-local structs is async-signal-safe between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            let mem_lim = libc::rlimit {
                rlim_cur: 512 * 1024 * 1024,
                rlim_max: 512 * 1024 * 1024,
            };
            let _ = libc::setrlimit(libc::RLIMIT_AS, &mem_lim);
            let core_lim = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            let _ = libc::setrlimit(libc::RLIMIT_CORE, &core_lim);
            let cpu_lim = libc::rlimit {
                rlim_cur: cpu_s,
                rlim_max: cpu_s,
            };
            let _ = libc::setrlimit(libc::RLIMIT_CPU, &cpu_lim);
            Ok(())
        });
    }
    let mut child = cmd.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let cap = byte_cap.max(4096);
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::with_capacity(cap.min(65536));
        let _ = stdout.by_ref().take(cap as u64).read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + Duration::from_secs(timeout_s.clamp(1, 30));
    loop {
        match child.try_wait() {
            Ok(Some(_status)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
        }
    }
    reader.join().ok()
}

/// Extract text from a PDF using `pdftotext -q -nopgbrk FILE -` with timeout & byte cap.
pub fn extract_pdf(path: &Path, timeout_s: u64, byte_cap: usize) -> Option<String> {
    drop(open_ro(path).ok()?);
    let safe_arg = if path.as_os_str().as_bytes().starts_with(b"-") {
        PathBuf::from(".").join(path)
    } else {
        path.to_path_buf()
    };
    let raw = run_tool_bounded(
        "pdftotext",
        &[
            std::ffi::OsStr::new("-q"),
            std::ffi::OsStr::new("-nopgbrk"),
            safe_arg.as_os_str(),
            std::ffi::OsStr::new("-"),
        ],
        timeout_s,
        byte_cap.saturating_mul(2),
    )?;
    if raw.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&raw).into_owned())
}

fn zip_member_wanted(ext: &str, member: &str) -> bool {
    match ext {
        "docx" | "docm" | "dotx" => {
            member == "word/document.xml"
                || member.starts_with("word/footnotes")
                || member.starts_with("word/endnotes")
                || member.starts_with("word/header")
                || member.starts_with("word/footer")
        }
        "xlsx" | "xlsm" => {
            member == "xl/sharedStrings.xml"
                || (member.starts_with("xl/worksheets/sheet") && member.ends_with(".xml"))
        }
        "pptx" | "ppsx" => {
            (member.starts_with("ppt/slides/slide") && member.ends_with(".xml"))
                || (member.starts_with("ppt/notesSlides/") && member.ends_with(".xml"))
        }
        "odt" | "ott" | "ods" | "odp" | "odg" => member == "content.xml",
        "epub" => {
            let low = member.to_ascii_lowercase();
            low.ends_with(".xhtml") || low.ends_with(".html") || low.ends_with(".htm")
        }
        _ => false,
    }
}

/// Pure-Rust fallback extractor for uncompressed (stored, method=0) ZIP local entries.
fn extract_zip_stored_fallback(path: &Path, ext: &str, byte_cap: usize) -> Option<String> {
    let file = open_ro(path).ok()?;
    let mut data = Vec::new();
    let max_read = (byte_cap.saturating_mul(8)).min(16 * 1024 * 1024) as u64;
    file.take(max_read).read_to_end(&mut data).ok()?;
    let mut pos = 0usize;
    let mut out = String::new();
    while pos + 30 <= data.len() {
        if &data[pos..pos + 4] != b"PK\x03\x04" {
            break;
        }
        let flags = u16::from_le_bytes([data[pos + 6], data[pos + 7]]);
        let method = u16::from_le_bytes([data[pos + 8], data[pos + 9]]);
        let comp_sz = u32::from_le_bytes([
            data[pos + 18],
            data[pos + 19],
            data[pos + 20],
            data[pos + 21],
        ]) as usize;
        let name_len = u16::from_le_bytes([data[pos + 26], data[pos + 27]]) as usize;
        let extra_len = u16::from_le_bytes([data[pos + 28], data[pos + 29]]) as usize;
        let name_start = pos + 30;
        let data_start = name_start.saturating_add(name_len).saturating_add(extra_len);
        let data_end = data_start.saturating_add(comp_sz);
        if data_end > data.len() {
            break;
        }
        if (flags & 1) == 0 && method == 0 && comp_sz > 0 {
            if let Ok(name) = std::str::from_utf8(&data[name_start..name_start + name_len]) {
                if zip_member_wanted(ext, name) {
                    let text = strip_markup(&String::from_utf8_lossy(&data[data_start..data_end]));
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(&text);
                    if out.len() >= byte_cap {
                        break;
                    }
                }
            }
        }
        pos = data_end;
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Extract text from ZIP-based Office/ODF/EPUB documents (`.docx`, `.xlsx`, `.pptx`, `.odt`,
/// `.ods`, `.odp`, `.epub`) by reading XML/HTML entries and stripping markup.
pub fn extract_zip_doc(path: &Path, ext: &str, timeout_s: u64, byte_cap: usize) -> Option<String> {
    drop(open_ro(path).ok()?);
    let safe_arg = if path.as_os_str().as_bytes().starts_with(b"-") {
        PathBuf::from(".").join(path)
    } else {
        path.to_path_buf()
    };
    let list_raw = run_tool_bounded(
        "unzip",
        &[std::ffi::OsStr::new("-Z1"), safe_arg.as_os_str()],
        timeout_s,
        256 * 1024,
    );
    let Some(list_bytes) = list_raw else {
        return extract_zip_stored_fallback(path, ext, byte_cap);
    };
    let list_str = String::from_utf8_lossy(&list_bytes);
    let mut members: Vec<&str> = list_str
        .lines()
        .map(str::trim)
        .filter(|m| !m.is_empty() && zip_member_wanted(ext, m))
        .take(64)
        .collect();
    if members.is_empty() {
        return extract_zip_stored_fallback(path, ext, byte_cap);
    }
    members.sort_unstable();

    let mut args: Vec<&std::ffi::OsStr> = Vec::with_capacity(members.len() + 2);
    args.push(std::ffi::OsStr::new("-p"));
    args.push(safe_arg.as_os_str());
    for m in &members {
        args.push(std::ffi::OsStr::new(m));
    }
    let xml_bytes = run_tool_bounded("unzip", &args, timeout_s, byte_cap.saturating_mul(4))?;
    if xml_bytes.is_empty() {
        return None;
    }
    let text = strip_markup(&String::from_utf8_lossy(&xml_bytes));
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Cleanly strip RTF control words, header groups (`fonttbl`, `colortbl`, `stylesheet`, `info`,
/// `pict`, `\*`), and decode `\uN?` / `\'hh` escapes into readable plain text.
pub fn extract_rtf(data: &[u8]) -> String {
    let bytes = data;
    let len = bytes.len();
    let mut i = 0usize;
    let mut out = String::with_capacity(len / 2);
    let mut skip_depths: Vec<bool> = Vec::new();
    let mut skipping = false;

    while i < len {
        let b = bytes[i];
        match b {
            b'{' => {
                skip_depths.push(skipping);
                i += 1;
                // Detect destination groups to skip: {\fonttbl ...}, {\* ...}, etc.
                if !skipping && i < len && bytes[i] == b'\\' {
                    let rest = &bytes[i + 1..];
                    let is_skip_dest = rest.starts_with(b"*")
                        || rest.starts_with(b"fonttbl")
                        || rest.starts_with(b"colortbl")
                        || rest.starts_with(b"stylesheet")
                        || rest.starts_with(b"info")
                        || rest.starts_with(b"pict")
                        || rest.starts_with(b"object")
                        || rest.starts_with(b"themedata")
                        || rest.starts_with(b"colorschememapping")
                        || rest.starts_with(b"datastore")
                        || rest.starts_with(b"latentstyles");
                    if is_skip_dest {
                        skipping = true;
                    }
                }
            }
            b'}' => {
                skipping = skip_depths.pop().unwrap_or(false);
                i += 1;
            }
            b'\\' => {
                i += 1;
                if i >= len {
                    break;
                }
                let next = bytes[i];
                if next == b'\\' || next == b'{' || next == b'}' {
                    if !skipping {
                        out.push(next as char);
                    }
                    i += 1;
                } else if next == b'~' {
                    if !skipping {
                        out.push(' ');
                    }
                    i += 1;
                } else if next == b'\'' {
                    // Hex escape \'hh
                    i += 1;
                    if i + 2 <= len {
                        if let Ok(hex) = std::str::from_utf8(&bytes[i..i + 2]) {
                            if let Ok(val) = u8::from_str_radix(hex, 16) {
                                if !skipping {
                                    out.push(val as char);
                                }
                            }
                        }
                        i += 2;
                    }
                } else if next.is_ascii_alphabetic() {
                    let start = i;
                    while i < len && bytes[i].is_ascii_alphabetic() {
                        i += 1;
                    }
                    let word = std::str::from_utf8(&bytes[start..i]).unwrap_or("");
                    // Optional signed numeric parameter
                    let num_start = i;
                    if i < len && bytes[i] == b'-' {
                        i += 1;
                    }
                    while i < len && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                    let num_str = std::str::from_utf8(&bytes[num_start..i]).unwrap_or("");
                    // Single trailing space delimiter is part of the control word
                    if i < len && bytes[i] == b' ' {
                        i += 1;
                    }
                    if !skipping {
                        match word {
                            "par" | "line" => out.push('\n'),
                            "tab" => out.push(' '),
                            "u" => {
                                if let Ok(n) = num_str.parse::<i32>() {
                                    let code = n.rem_euclid(65536) as u32;
                                    if let Some(ch) = char::from_u32(code) {
                                        out.push(ch);
                                    }
                                    // Skip single replacement char (commonly '?')
                                    if i < len && bytes[i] == b'?' {
                                        i += 1;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                } else {
                    i += 1;
                }
            }
            b'\r' | b'\n' => {
                i += 1;
            }
            _ => {
                if !skipping {
                    out.push(b as char);
                }
                i += 1;
            }
        }
    }
    out
}

/// Adaptive CPU load, `/proc/stat` busy-percent, fullscreen/Game Mode & battery discharging
/// monitor (`sysmon.py` parity) for gentle indexer backoff and automatic yielding.
#[derive(Debug, Clone)]
pub struct SysThrottle {
    sysroot: PathBuf,
    runtime_dir: PathBuf,
    cpus: f64,
    last_check: Option<Instant>,
    prev_cpu: Option<(u64, u64)>,
    pub on_battery: bool,
    pub load1: f64,
    pub high_load: bool,
    pub cpu_percent: u8,
    pub fullscreen_active: bool,
    pub pause_fullscreen: bool,
    pub pause_cpu_percent: u8,
    pub auto_pause_reason: &'static str,
    /// Shared manual pause switch (set straight from IPC so a running crawl sees it at once).
    pub manual: Arc<AtomicBool>,
}

impl SysThrottle {
    pub fn new() -> Self {
        let sysroot = std::env::var("NFUA_SYSROOT")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"));
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get() as f64)
            .unwrap_or(4.0)
            .max(1.0);
        Self::with_sysroot(sysroot, cpus).with_runtime_dir(paths::runtime_dir())
    }

    pub fn with_sysroot(sysroot: PathBuf, cpus: f64) -> Self {
        let runtime_dir = sysroot.join("run");
        Self {
            sysroot,
            runtime_dir,
            cpus: cpus.max(1.0),
            last_check: None,
            prev_cpu: None,
            on_battery: false,
            load1: 0.0,
            high_load: false,
            cpu_percent: 0,
            fullscreen_active: false,
            pause_fullscreen: true,
            pause_cpu_percent: 50,
            auto_pause_reason: "",
            manual: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn with_manual_flag(mut self, manual: Arc<AtomicBool>) -> Self {
        self.manual = manual;
        self
    }

    /// Hard pause: manual pause, or Game Mode while `pause.fullscreen` is on. Work stops
    /// completely (not just slows down) until it ends. Uses the last sample.
    pub fn hard_paused(&self) -> bool {
        self.manual.load(Ordering::Relaxed) || (self.pause_fullscreen && self.fullscreen_active)
    }

    /// Block a crawl while hard-paused (one cheap check per second; returns at once on stop).
    pub fn wait_while_paused(&mut self, stop: Option<&AtomicBool>) {
        while self.hard_paused() && !stop.is_some_and(|s| s.load(Ordering::Relaxed)) {
            std::thread::sleep(Duration::from_secs(1));
            self.last_check = None;
            let _ = self.sample_delay();
        }
    }

    pub fn with_runtime_dir(mut self, runtime_dir: PathBuf) -> Self {
        self.runtime_dir = runtime_dir;
        self
    }

    pub fn set_pause_policy(&mut self, pause_fullscreen: bool, pause_cpu_percent: u8) {
        self.pause_fullscreen = pause_fullscreen;
        self.pause_cpu_percent = pause_cpu_percent.min(100);
        self.recompute_auto_pause_reason();
    }

    #[cfg(test)]
    pub fn reset_poll_timer(&mut self) {
        self.last_check = None;
    }

    fn recompute_auto_pause_reason(&mut self) {
        self.auto_pause_reason = if self.pause_fullscreen && self.fullscreen_active {
            "fullscreen"
        } else if self.pause_cpu_percent > 0 && self.cpu_percent >= self.pause_cpu_percent {
            "cpu"
        } else {
            ""
        };
    }

    pub fn read_loadavg(sysroot: &Path) -> f64 {
        let p = sysroot.join("proc/loadavg");
        fs::read_to_string(p)
            .ok()
            .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
            .unwrap_or(0.0)
    }

    /// Parse the aggregate `cpu ` line from `<sysroot>/proc/stat`, returning `(total, idle_all)`.
    pub fn parse_proc_stat_totals(text: &str) -> Option<(u64, u64)> {
        let line = text.lines().find(|l| l.starts_with("cpu "))?;
        let mut nums = line
            .split_whitespace()
            .skip(1)
            .filter_map(|t| t.parse::<u64>().ok());
        let user = nums.next()?;
        let nice = nums.next()?;
        let system = nums.next()?;
        let idle = nums.next()?;
        let iowait = nums.next().unwrap_or(0);
        let irq = nums.next().unwrap_or(0);
        let softirq = nums.next().unwrap_or(0);
        let steal = nums.next().unwrap_or(0);
        let total = user
            .saturating_add(nice)
            .saturating_add(system)
            .saturating_add(idle)
            .saturating_add(iowait)
            .saturating_add(irq)
            .saturating_add(softirq)
            .saturating_add(steal);
        Some((total, idle.saturating_add(iowait)))
    }

    pub fn read_proc_stat_totals(sysroot: &Path) -> Option<(u64, u64)> {
        let text = fs::read_to_string(sysroot.join("proc/stat")).ok()?;
        Self::parse_proc_stat_totals(&text)
    }

    pub fn cpu_busy_percent(prev: (u64, u64), cur: (u64, u64)) -> u8 {
        let dt = cur.0.saturating_sub(prev.0);
        if dt == 0 {
            return 0;
        }
        let di = cur.1.saturating_sub(prev.1).min(dt);
        let busy = dt - di;
        ((busy as f64) * 100.0 / (dt as f64))
            .round()
            .clamp(0.0, 100.0) as u8
    }

    /// Non-blocking, symlink-safe Game Mode / fullscreen gaming check reading
    /// `<runtime_dir>/nfua/gamemode/sched.json` (<= 4 KiB) with fallback to `state.json` (<= 64 KiB).
    pub fn read_gamemode_active(runtime_dir: &Path) -> bool {
        const MAX_SCHED_BYTES: u64 = 4 * 1024;
        const MAX_STATE_BYTES: u64 = 64 * 1024;
        let read_checked = |path: &Path, max_bytes: u64| -> Result<Option<bool>, io::ErrorKind> {
            let meta = match fs::symlink_metadata(path) {
                Ok(m) => m,
                Err(e) => return Err(e.kind()),
            };
            if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > max_bytes {
                return Ok(None);
            }
            let Ok(text) = fs::read_to_string(path) else {
                return Ok(None);
            };
            let on = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v.get("on").and_then(Value::as_bool))
                .unwrap_or(false);
            Ok(Some(on))
        };

        let gm_dir = runtime_dir.join("nfua").join("gamemode");
        match read_checked(&gm_dir.join("sched.json"), MAX_SCHED_BYTES) {
            Ok(Some(on)) => return on,
            Ok(None) => return false,
            Err(io::ErrorKind::NotFound) => {}
            Err(_) => return false,
        }
        match read_checked(&gm_dir.join("state.json"), MAX_STATE_BYTES) {
            Ok(Some(on)) => return on,
            Ok(None) => return false,
            Err(io::ErrorKind::NotFound) => {}
            Err(_) => return false,
        }
        matches!(
            read_checked(
                &runtime_dir.join("nfua-gamemode").join("state.json"),
                MAX_STATE_BYTES
            ),
            Ok(Some(true))
        )
    }

    pub fn read_on_battery(sysroot: &Path) -> bool {
        let ps_dir = sysroot.join("sys/class/power_supply");
        let Ok(rd) = fs::read_dir(&ps_dir) else {
            return false;
        };
        let mut any_discharging = false;
        let mut mains_online = false;
        for dent in rd.flatten() {
            let p = dent.path();
            let ptype = fs::read_to_string(p.join("type"))
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            if ptype == "mains" {
                let online = fs::read_to_string(p.join("online"))
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                if online == "1" {
                    mains_online = true;
                }
            } else {
                let status = fs::read_to_string(p.join("status"))
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase();
                if status == "discharging" {
                    any_discharging = true;
                }
            }
        }
        any_discharging && !mains_online
    }

    /// Sample `/proc/loadavg`, `/proc/stat`, Game Mode runtime state, and battery status
    /// (rate-limited to every 500ms) and return the backoff delay for the background indexer loop.
    pub fn sample_delay(&mut self) -> Duration {
        let should_poll = self
            .last_check
            .map(|t| t.elapsed() >= Duration::from_millis(500))
            .unwrap_or(true);
        if should_poll {
            self.last_check = Some(Instant::now());
            self.load1 = Self::read_loadavg(&self.sysroot);
            self.on_battery = Self::read_on_battery(&self.sysroot);
            self.high_load = self.load1 >= self.cpus * 0.85;
            if let Some(cur) = Self::read_proc_stat_totals(&self.sysroot) {
                if let Some(prev) = self.prev_cpu {
                    self.cpu_percent = Self::cpu_busy_percent(prev, cur);
                }
                self.prev_cpu = Some(cur);
            } else {
                self.cpu_percent = 0;
            }
            self.fullscreen_active = if self.pause_fullscreen {
                Self::read_gamemode_active(&self.runtime_dir)
            } else {
                false
            };
            self.recompute_auto_pause_reason();
        }
        if !self.auto_pause_reason.is_empty() {
            return Duration::from_millis(250);
        }
        match (self.high_load, self.on_battery) {
            (true, true) => Duration::from_millis(100),
            (true, false) => Duration::from_millis(60),
            (false, true) => Duration::from_millis(20),
            (false, false) => Duration::ZERO,
        }
    }
}

impl Default for SysThrottle {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct RootRecord {
    pub path: String,
    pub eid: u32,
    pub dev: u64,
    pub fstype: String,
    pub network: bool,
    pub state: &'static str, // "new" | "scanning" | "complete"
    pub online: bool,
    pub content: bool,
    pub last_full: f64,
    pub last_quick: f64,
    pub scan_s: f64,
}

impl RootRecord {
    pub fn to_json(&self) -> Value {
        json!({
            "path": self.path,
            "online": self.online,
            "network": self.network,
            "fstype": self.fstype,
            "state": self.state,
            "content": self.content,
            "last_full": self.last_full,
            "last_quick": self.last_quick,
        })
    }
}

/// One indexed file or folder (40 bytes). Children of a directory form an intrusive singly
/// linked list (`first_child` -> `next_sibling` ...), newest child first.
#[derive(Debug, Clone, Copy)]
pub struct Entry {
    pub parent: u32, // 0 for root
    pub name_off: u32,
    pub first_child: u32,
    pub next_sibling: u32,
    pub name_len: u16,
    pub root_idx: u16,
    pub flags: u8,
    pub kind: u8,
    pub cstate: u8,
    pub alive: bool,
    pub size: u64,
    pub mtime: i64,
}

/// Complete live index state protected by an `RwLock` (concurrent lock-free readers,
/// microsecond incremental writes).
#[derive(Debug)]
pub struct SearchIndex {
    pub roots: Vec<RootRecord>,
    pub entries: Vec<Entry>,
    pub names_arena: String,
    /// Folded name token -> entry IDs (sorted, binary-searched prefix range scans).
    pub name_postings: TokenIndex,
    /// Folded document content token -> entry IDs (capped vocabulary / list length).
    pub content_postings: TokenIndex,
    pub live_entries: usize,
    pub content_docs: usize,
    pub secret_files: usize,
    pub reused_content_files: usize,
    /// Entry and byte ceilings (kept across [`clear`](Self::clear)).
    pub limits: IndexLimits,
    /// Bytes held elsewhere while this index is built (old published copy, reuse tables).
    reserved_bytes: usize,
    /// The budget stopped a build or refused a live insert: results may be incomplete.
    pub truncated: bool,
    pub budget_stop: Option<BudgetStop>,
    /// Configured locations left out of the last build (path, reason). Not persisted.
    pub skipped_roots: Vec<(String, &'static str)>,
}

fn now_epoch_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[derive(Default)]
struct DirMarkerTracker {
    marked: bool,
    drive_c: bool,
    wine_reg: bool,
    store: bool,
    prefs: bool,
    local_state: bool,
    chromium_dir: bool,
    cookies_sqlite: bool,
    prefs_js: bool,
    places_sqlite: bool,
}

impl DirMarkerTracker {
    fn observe(&mut self, name: &str, cfg: &SearchConfig) {
        if self.marked {
            return;
        }
        if cfg.skip_marked && matches!(name, "CACHEDIR.TAG" | ".nosearch" | ".noindex") {
            self.marked = true;
            return;
        }
        if cfg.skip_wine_prefixes {
            if name == "drive_c" {
                self.drive_c = true;
            } else if matches!(name, "system.reg" | "user.reg") {
                self.wine_reg = true;
            }
            if self.drive_c && self.wine_reg {
                self.marked = true;
                return;
            }
        }
        if cfg.skip_browser_profiles {
            if matches!(name, "Cookies" | "Network" | "Local Storage" | "Login Data") {
                self.store = true;
            }
            if matches!(name, "Preferences" | "Local State" | "Session Storage") {
                self.prefs = true;
            }
            if name == "Local State" {
                self.local_state = true;
            }
            if matches!(name, "Default" | "First Run" | "Last Version") {
                self.chromium_dir = true;
            }
            if name == "cookies.sqlite" {
                self.cookies_sqlite = true;
            } else if name == "prefs.js" {
                self.prefs_js = true;
            } else if name == "places.sqlite" {
                self.places_sqlite = true;
            }
            if (self.store && self.prefs)
                || (self.local_state && self.chromium_dir)
                || self.cookies_sqlite
                || (self.prefs_js && self.places_sqlite)
            {
                self.marked = true;
            }
        }
    }
}

struct ReadDirResult {
    marked: bool,
    skip_content: bool,
    entries: Vec<(String, PathBuf)>,
}

fn read_dir_bounded(
    dir_path: &Path,
    cfg: &SearchConfig,
    content_file_cap: usize,
    entry_cap: usize,
) -> Option<ReadDirResult> {
    let rd = fs::read_dir(dir_path).ok()?;
    let mut tracker = DirMarkerTracker::default();
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    let mut total_seen: usize = 0;

    for dent in rd.flatten() {
        let fname_os = dent.file_name();
        let Some(name) = fname_os.to_str() else {
            continue;
        };
        total_seen = total_seen.saturating_add(1);
        tracker.observe(name, cfg);
        if tracker.marked {
            return Some(ReadDirResult {
                marked: true,
                skip_content: true,
                entries: Vec::new(),
            });
        }
        if entries.len() < entry_cap {
            entries.push((name.to_string(), dent.path()));
        } else {
            // Runaway flat folder / inode bomb (e.g. 100k–2M synthetic dump): stop `readdir`
            // immediately, discard collected children so we never `lstat()` or bloat RAM with
            // garbage filenames, and mark the folder skipped (`F_SKIPPED`). The folder itself
            // remains indexed in its parent directory.
            return Some(ReadDirResult {
                marked: true,
                skip_content: true,
                entries: Vec::new(),
            });
        }
    }

    Some(ReadDirResult {
        marked: false,
        skip_content: total_seen > content_file_cap,
        entries,
    })
}

impl Default for SearchIndex {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            entries: Vec::new(),
            names_arena: String::new(),
            name_postings: TokenIndex::with_caps(usize::MAX, usize::MAX),
            content_postings: TokenIndex::with_caps(MAX_CONTENT_VOCAB, MAX_POSTING_IDS_PER_TOKEN),
            live_entries: 0,
            content_docs: 0,
            secret_files: 0,
            reused_content_files: 0,
            limits: IndexLimits::default(),
            reserved_bytes: 0,
            truncated: false,
            budget_stop: None,
            skipped_roots: Vec::new(),
        }
    }
}

/// Raw child-list walk (newest child first, includes nothing but linked entries).
pub struct ChildIter<'a> {
    entries: &'a [Entry],
    cur: u32,
}

impl Iterator for ChildIter<'_> {
    type Item = u32;

    #[inline]
    fn next(&mut self) -> Option<u32> {
        let cur = self.cur;
        let e = self.entries.get((cur as usize).checked_sub(1)?)?;
        self.cur = e.next_sibling;
        Some(cur)
    }
}

impl SearchIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_limits(limits: IndexLimits) -> Self {
        Self {
            limits,
            ..Self::default()
        }
    }

    /// Drop all content; budget settings (limits, reserved bytes) stay.
    pub fn clear(&mut self) {
        let limits = self.limits;
        let reserved = self.reserved_bytes;
        *self = Self::default();
        self.limits = limits;
        self.reserved_bytes = reserved;
    }

    /// Count `bytes` held by other structures against this index's byte budget.
    pub fn set_reserved_bytes(&mut self, bytes: usize) {
        self.reserved_bytes = bytes;
    }

    /// O(1) estimate of the heap held right now (capacities, so growth spikes count).
    pub fn est_bytes(&self) -> usize {
        self.entries.capacity() * std::mem::size_of::<Entry>()
            + self.names_arena.capacity()
            + self.name_postings.fast_heap_bytes()
            + self.content_postings.fast_heap_bytes()
    }

    /// Check the budget before adding one more entry; records why it stopped.
    fn over_budget(&mut self) -> bool {
        let stop = if self.entries.len() >= self.limits.entries {
            Some(BudgetStop::Entries)
        } else if self.reserved_bytes.saturating_add(self.est_bytes()) >= self.limits.bytes {
            Some(BudgetStop::Bytes)
        } else {
            None
        };
        if let Some(why) = stop {
            self.truncated = true;
            self.budget_stop = Some(why);
            true
        } else {
            false
        }
    }

    /// Room left for a prepared live insert (entries and bytes).
    pub fn room(&self) -> Room {
        Room {
            entries: self.limits.entries.saturating_sub(self.entries.len()),
            bytes: self
                .limits
                .bytes
                .saturating_sub(self.reserved_bytes.saturating_add(self.est_bytes())),
        }
    }

    /// Tombstoned slots (removed files whose IDs are only reclaimed by a full reconcile).
    pub fn dead_entries(&self) -> usize {
        self.entries.len().saturating_sub(self.live_entries)
    }

    /// Reclaim over-allocated vector capacity after a bulk build.
    pub fn shrink_to_fit(&mut self) {
        self.entries.shrink_to_fit();
        self.names_arena.shrink_to_fit();
        self.name_postings.shrink_to_fit();
        self.content_postings.shrink_to_fit();
    }

    /// Switch both token indexes to bulk mode (full crawl / snapshot load / subtree rescan).
    fn begin_bulk(&mut self) {
        self.name_postings.begin_bulk();
        self.content_postings.begin_bulk();
    }

    /// Freeze bulk-collected tokens into the compact indexes, dropping tombstoned IDs.
    fn finish_bulk(&mut self) {
        let entries = &self.entries;
        let alive = |eid: u32| {
            (eid as usize)
                .checked_sub(1)
                .and_then(|i| entries.get(i))
                .map(|e| e.alive)
                .unwrap_or(false)
        };
        self.name_postings.finish_bulk(alive);
        self.content_postings.finish_bulk(alive);
    }

    /// Merge the live token deltas into the compact base once they have grown.
    fn maybe_compact(&mut self) {
        let entries = &self.entries;
        let alive = |eid: u32| {
            (eid as usize)
                .checked_sub(1)
                .and_then(|i| entries.get(i))
                .map(|e| e.alive)
                .unwrap_or(false)
        };
        self.name_postings.maybe_compact(alive);
        self.content_postings.maybe_compact(alive);
    }

    /// Raw child IDs of directory `eid` (newest first; callers filter with [`get`](Self::get)).
    #[inline]
    pub fn child_iter(&self, eid: u32) -> ChildIter<'_> {
        let first = (eid as usize)
            .checked_sub(1)
            .and_then(|i| self.entries.get(i))
            .map(|e| e.first_child)
            .unwrap_or(0);
        ChildIter {
            entries: &self.entries,
            cur: first,
        }
    }

    /// Child IDs of directory `eid` in insertion (crawl) order.
    pub fn children_of(&self, eid: u32) -> Vec<u32> {
        let mut v: Vec<u32> = self.child_iter(eid).collect();
        v.reverse();
        v
    }

    /// Unlink `eid` from its parent's child list.
    fn unlink_child(&mut self, parent: u32, eid: u32) {
        let Some(pslot) = (parent as usize).checked_sub(1) else {
            return;
        };
        let Some(next) = (eid as usize)
            .checked_sub(1)
            .and_then(|i| self.entries.get(i))
            .map(|e| e.next_sibling)
        else {
            return;
        };
        let Some(first) = self.entries.get(pslot).map(|p| p.first_child) else {
            return;
        };
        if first == eid {
            self.entries[pslot].first_child = next;
            return;
        }
        let mut cur = first;
        let mut hops = 0usize;
        while cur != 0 && hops <= self.entries.len() {
            let slot = (cur - 1) as usize;
            let Some(sib) = self.entries.get(slot).map(|e| e.next_sibling) else {
                return;
            };
            if sib == eid {
                self.entries[slot].next_sibling = next;
                return;
            }
            cur = sib;
            hops += 1;
        }
    }

    /// Tombstone `eid` and its whole subtree, clearing their child lists.
    fn kill_subtree(&mut self, eid: u32) {
        let mut stack = vec![eid];
        while let Some(cur) = stack.pop() {
            self.mark_dead(cur);
            stack.extend(self.child_iter(cur));
            if let Some(e) = (cur as usize)
                .checked_sub(1)
                .and_then(|i| self.entries.get_mut(i))
            {
                e.first_child = 0;
            }
        }
    }

    #[inline]
    pub fn get(&self, eid: u32) -> Option<&Entry> {
        if eid == 0 {
            return None;
        }
        self.entries.get((eid - 1) as usize).filter(|e| e.alive)
    }

    #[inline]
    pub fn entry_name(&self, e: &Entry) -> &str {
        let start = e.name_off as usize;
        let end = start.saturating_add(usize::from(e.name_len));
        self.names_arena.get(start..end).unwrap_or("")
    }

    /// Reconstruct the full filesystem path for `eid` by walking its parent chain.
    pub fn entry_path(&self, eid: u32) -> Option<String> {
        let mut parts: Vec<&str> = Vec::with_capacity(8);
        let mut cur = eid;
        let mut hops = 0;
        while cur != 0 && hops < MAX_WALK_DEPTH {
            let e = self.get(cur)?;
            if e.parent == 0 {
                let root = self.roots.get(usize::from(e.root_idx))?;
                let mut full = String::with_capacity(root.path.len() + 64);
                full.push_str(root.path.trim_end_matches('/'));
                for p in parts.iter().rev() {
                    full.push('/');
                    full.push_str(p);
                }
                if full.is_empty() {
                    full.push('/');
                }
                return Some(full);
            }
            parts.push(self.entry_name(e));
            cur = e.parent;
            hops += 1;
        }
        None
    }

    /// Return `(full_path, parent_dir_path)` for `eid`.
    pub fn entry_path_and_dir(&self, eid: u32) -> Option<(String, String)> {
        let e = self.get(eid)?;
        if e.parent == 0 {
            let p = self.entry_path(eid)?;
            let dir = Path::new(&p)
                .parent()
                .map(|d| d.to_string_lossy().into_owned())
                .unwrap_or_else(|| "/".into());
            return Some((p, dir));
        }
        let dir = self.entry_path(e.parent)?;
        let name = self.entry_name(e);
        let full = if dir == "/" {
            format!("/{name}")
        } else {
            format!("{dir}/{name}")
        };
        Some((full, dir))
    }

    /// Resolve a filesystem path to its `eid` (and `root_idx`) via the directory tree.
    pub fn lookup_path(&self, path: &str) -> Option<(u32, usize)> {
        let norm = path.trim_end_matches('/');
        let norm = if norm.is_empty() { "/" } else { norm };
        let mut best: Option<(usize, &RootRecord)> = None;
        for (idx, r) in self.roots.iter().enumerate() {
            let rp = r.path.trim_end_matches('/');
            if (norm == rp || norm.starts_with(&format!("{rp}/")))
                && best.map(|(_, b)| rp.len() > b.path.len()).unwrap_or(true)
            {
                best = Some((idx, r));
            }
        }
        let (ridx, root) = best?;
        let rel = norm
            .strip_prefix(root.path.trim_end_matches('/'))
            .unwrap_or("")
            .trim_start_matches('/');
        if rel.is_empty() {
            return Some((root.eid, ridx));
        }
        let mut cur = root.eid;
        for seg in rel.split('/') {
            let found = self.child_iter(cur).find(|&cid| {
                self.get(cid)
                    .map(|e| self.entry_name(e) == seg)
                    .unwrap_or(false)
            })?;
            cur = found;
        }
        Some((cur, ridx))
    }

    fn alloc_name(&mut self, name: &str) -> (u32, u16) {
        let off = self.names_arena.len() as u32;
        let max_len = u16::MAX as usize;
        let truncated = if name.len() > max_len {
            let boundary = name.floor_char_boundary(max_len);
            &name[..boundary]
        } else {
            name
        };
        self.names_arena.push_str(truncated);
        (off, truncated.len() as u16)
    }

    fn add_entry(&mut self, mut entry: Entry, name: &str, index_name: bool) -> u32 {
        let (off, len) = self.alloc_name(name);
        entry.name_off = off;
        entry.name_len = len;
        let eid = (self.entries.len() + 1) as u32;
        entry.first_child = 0;
        entry.next_sibling = 0;
        if let Some(p) = (entry.parent as usize)
            .checked_sub(1)
            .and_then(|i| self.entries.get_mut(i))
        {
            entry.next_sibling = p.first_child;
            p.first_child = eid;
        }
        self.entries.push(entry);
        self.live_entries += 1;
        if index_name && !name.is_empty() {
            let mut toks = name_tokens(name);
            toks.sort_unstable();
            toks.dedup();
            for tok in &toks {
                self.name_postings.push(tok, eid);
            }
        }
        eid
    }

    fn mark_dead(&mut self, eid: u32) {
        let Some(slot) = (eid as usize).checked_sub(1) else {
            return;
        };
        if let Some(e) = self.entries.get_mut(slot) {
            if e.alive {
                e.alive = false;
                self.live_entries = self.live_entries.saturating_sub(1);
                if e.cstate == C_DONE {
                    self.content_docs = self.content_docs.saturating_sub(1);
                } else if e.cstate == C_SECRET {
                    self.secret_files = self.secret_files.saturating_sub(1);
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum PreparedContent {
    None,
    Secret,
    TooBig,
    Words(Vec<String>),
}

/// Extract & scrub indexable content tokens from a regular file WITHOUT borrowing [`SearchIndex`].
#[allow(clippy::too_many_arguments)]
pub fn prepare_file_content(
    full_path: &Path,
    name: &str,
    flags: u8,
    kind: u8,
    size: u64,
    root_content: bool,
    cfg: &SearchConfig,
) -> PreparedContent {
    if !cfg.content_enabled || !root_content {
        return PreparedContent::None;
    }
    if flags & F_SECRET != 0 {
        return PreparedContent::Secret;
    }
    if cfg.content_skip_private && (flags & F_PRIVATE != 0) {
        return PreparedContent::None;
    }
    if size == 0 {
        return PreparedContent::None;
    }
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    let is_pdf = ext == "pdf";
    let is_zip_doc = matches!(
        ext.as_str(),
        "docx" | "docm" | "dotx" | "xlsx" | "xlsm" | "pptx" | "ppsx" | "odt" | "ott"
            | "ods" | "odp" | "odg" | "epub"
    );
    let is_rtf = ext == "rtf";
    let is_html = matches!(ext.as_str(), "html" | "htm" | "xhtml" | "mht" | "mhtml");
    let is_known_text = !ext.is_empty() && cfg.text_ext.contains(&ext);

    let raw_text = if is_pdf || is_zip_doc || is_rtf {
        if size > cfg.content_max_doc_bytes {
            return PreparedContent::TooBig;
        }
        let Ok(file) = open_ro(full_path) else {
            return PreparedContent::None;
        };
        let cap = cfg.content_max_words_bytes;
        if is_rtf {
            let mut buf = Vec::with_capacity((size as usize).min(65536));
            if file
                .take(cfg.content_max_doc_bytes.min(4 * 1024 * 1024))
                .read_to_end(&mut buf)
                .is_err()
            {
                return PreparedContent::None;
            }
            let mut s = extract_rtf(&buf);
            if s.len() > cap {
                let b = s.floor_char_boundary(cap);
                s.truncate(b);
            }
            s
        } else {
            drop(file);
            let Some(mut s) = (if is_pdf {
                extract_pdf(full_path, cfg.content_timeout_s, cap)
            } else {
                extract_zip_doc(full_path, &ext, cfg.content_timeout_s, cap)
            }) else {
                return PreparedContent::None;
            };
            if s.len() > cap {
                let b = s.floor_char_boundary(cap);
                s.truncate(b);
            }
            s
        }
    } else {
        let is_sniff = if !is_known_text && !is_html {
            if matches!(kind, K_PICTURE | K_VIDEO | K_MUSIC | K_ARCHIVE) || is_binary_ext(&ext) {
                return PreparedContent::None;
            }
            if size > cfg.content_sniff_unknown_bytes {
                return PreparedContent::None;
            }
            true
        } else {
            if size > cfg.content_max_text_bytes {
                return PreparedContent::TooBig;
            }
            false
        };

        let Ok(file) = open_ro(full_path) else {
            return PreparedContent::None;
        };
        let cap = (size as usize).min(cfg.content_max_words_bytes);
        let mut buf = Vec::with_capacity(cap.min(65536));
        if file.take(cap as u64).read_to_end(&mut buf).is_err() {
            return PreparedContent::None;
        }
        let Some(mut text) = decode_text_bytes(&buf) else {
            return PreparedContent::None;
        };
        if is_html || (is_sniff && text.trim_start().starts_with('<') && text.contains("</")) {
            text = strip_markup(&text);
        }
        text
    };

    let Some(clean) = scrub_content(&raw_text) else {
        return PreparedContent::Secret;
    };

    let mut seen = HashSet::new();
    let mut words = Vec::new();
    let mut cur = String::new();
    for ch in clean.chars() {
        if ch.is_alphanumeric() {
            cur.push(ch);
        } else if !cur.is_empty() {
            let fword = fold(&cur);
            if is_indexable_content_token(&fword) && seen.insert(fword.clone()) {
                words.push(fword);
            }
            cur.clear();
            if words.len() >= MAX_CONTENT_TOKENS_PER_FILE {
                break;
            }
        }
    }
    if !cur.is_empty() && words.len() < MAX_CONTENT_TOKENS_PER_FILE {
        let fword = fold(&cur);
        if is_indexable_content_token(&fword) && seen.insert(fword.clone()) {
            words.push(fword);
        }
    }
    if words.is_empty() {
        PreparedContent::None
    } else {
        PreparedContent::Words(words)
    }
}

/// Prepared directory walk entry built without holding any lock on [`SearchIndex`].
#[derive(Debug, Clone)]
pub struct PreparedNode {
    pub parent_rel: Option<usize>,
    pub name: String,
    pub flags: u8,
    pub kind: u8,
    pub size: u64,
    pub mtime: i64,
    pub content: PreparedContent,
}

impl PreparedNode {
    /// Transient heap held by this node until it is committed.
    pub fn approx_bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.name.len() + self.content.approx_bytes()
    }
}

impl PreparedContent {
    pub fn approx_bytes(&self) -> usize {
        match self {
            PreparedContent::Words(w) => w.iter().map(|x| x.len() + 24).sum::<usize>(),
            _ => 0,
        }
    }
}

/// Result of a lock-free subtree walk.
pub struct PreparedWalk {
    pub start_marked: bool,
    pub nodes: Vec<PreparedNode>,
    pub watched_dirs: Vec<PathBuf>,
    /// The walk stopped at the room limit (the rest of the subtree is left out).
    pub truncated: bool,
}

/// Lock-free walk of `start_path` honoring `MAX_WALK_DEPTH`, `(dev, ino)` cycle guard,
/// `.nosearch` / `.noindex` / `CACHEDIR.TAG` / wine / browser exclusions, and `Excluder`.
/// Stops once the prepared nodes would pass `room` (entries or transient bytes), so a huge
/// new folder (an unpacked archive, a build tree) can never balloon memory before commit.
#[allow(clippy::too_many_arguments)]
pub fn walk_prepared_subtree(
    start_path: &Path,
    start_depth: usize,
    start_private: bool,
    root_str: &str,
    root_dev: u64,
    root_content: bool,
    cfg: &SearchConfig,
    excluder: &Excluder,
    room: Room,
) -> PreparedWalk {
    let mut visited_dirs: HashSet<(u64, u64)> = HashSet::new();
    if let Ok(m) = fs::symlink_metadata(start_path) {
        visited_dirs.insert((m.dev(), m.ino()));
    }
    let mut start_marked = false;
    let mut truncated = false;
    let mut nodes: Vec<PreparedNode> = Vec::new();
    let mut node_bytes = 0usize;
    let mut watched_dirs: Vec<PathBuf> = Vec::new();
    let mut queue: Vec<(Option<usize>, PathBuf, bool, usize)> =
        vec![(None, start_path.to_path_buf(), start_private, start_depth)];

    'walk: while let Some((parent_rel, dir_path, parent_private, depth)) = queue.pop() {
        if depth >= MAX_WALK_DEPTH {
            continue;
        }
        let Some(dir_res) = read_dir_bounded(
            &dir_path,
            cfg,
            MAX_FLAT_FOLDER_CONTENT_FILES,
            MAX_FLAT_FOLDER_ENTRIES,
        ) else {
            continue;
        };
        if dir_res.marked {
            match parent_rel {
                None => start_marked = true,
                Some(idx) => {
                    if let Some(node) = nodes.get_mut(idx) {
                        node.flags |= F_SKIPPED;
                    }
                }
            }
            continue;
        }
        let dir_content = root_content && !dir_res.skip_content;

        for (name, full_path) in dir_res.entries {
            let is_hidden = name.starts_with('.');
            if is_hidden && !cfg.index_hidden {
                continue;
            }
            if excluder.is_blocked_mount(&full_path) {
                continue;
            }
            if nodes.len() >= room.entries || node_bytes >= room.bytes {
                truncated = true;
                break 'walk;
            }
            let Ok(meta) = fs::symlink_metadata(&full_path) else {
                continue;
            };
            let ftype = meta.file_type();
            let is_link = ftype.is_symlink();
            let is_dir = !is_link && ftype.is_dir();

            if excluder.skip_name(&name, is_dir) {
                continue;
            }
            let full_str = full_path.to_string_lossy();
            if excluder.skip_path(&full_str, root_str) {
                continue;
            }
            if is_dir {
                if meta.dev() != root_dev {
                    continue;
                }
                if !visited_dirs.insert((meta.dev(), meta.ino())) {
                    continue;
                }
            }

            let mut flags = 0u8;
            if is_dir {
                flags |= F_DIR;
            }
            if is_hidden {
                flags |= F_HIDDEN;
            }
            if is_link {
                flags |= F_LINK;
            }
            let is_private = parent_private || ((meta.mode() & 0o077) == 0);
            if is_private {
                flags |= F_PRIVATE;
            }
            if !is_dir && is_secret_name(&name) {
                flags |= F_SECRET;
            }
            let kind = classify_kind(&name, is_dir);
            let size = if is_dir { 0 } else { meta.len() };
            let mtime = meta.mtime();
            let content = if !is_dir && !is_link {
                prepare_file_content(&full_path, &name, flags, kind, size, dir_content, cfg)
            } else {
                PreparedContent::None
            };
            if is_dir {
                watched_dirs.push(full_path.clone());
            }
            let node_idx = nodes.len();
            let node = PreparedNode {
                parent_rel,
                name,
                flags,
                kind,
                size,
                mtime,
                content,
            };
            node_bytes = node_bytes.saturating_add(node.approx_bytes());
            nodes.push(node);
            if is_dir {
                queue.push((Some(node_idx), full_path, is_private, depth + 1));
            }
        }
    }

    PreparedWalk {
        start_marked,
        nodes,
        watched_dirs,
        truncated,
    }
}

pub fn dir_has_skip_marker(dir: &Path, cfg: &SearchConfig) -> bool {
    let Ok(rd) = fs::read_dir(dir) else {
        return false;
    };
    let mut tracker = DirMarkerTracker::default();
    for dent in rd.flatten() {
        let fname = dent.file_name();
        if let Some(name) = fname.to_str() {
            tracker.observe(name, cfg);
            if tracker.marked {
                return true;
            }
        }
    }
    false
}

#[derive(Debug, Clone)]
pub struct UpsertParentInfo {
    pub parent_eid: u32,
    pub root_idx: usize,
    pub root_str: String,
    pub root_dev: u64,
    pub root_content: bool,
    pub parent_private: bool,
    pub parent_depth: usize,
    pub parent_skipped: bool,
    pub parent_overflow: bool,
    pub parent_large_dir: bool,
    pub parent_path: PathBuf,
    /// Budget room for this insert (filled from the index; callers may lower it per batch).
    pub room: Room,
}

#[derive(Debug, Clone)]
pub enum PreparedUpsert {
    Remove(PathBuf),
    Ignore,
    /// Refused before any work because the index budget is full.
    OverBudget,
    MarkParentSkipped(u32),
    UpsertFile {
        name: String,
        parent_eid: u32,
        root_idx: u16,
        flags: u8,
        kind: u8,
        size: u64,
        mtime: i64,
        content: PreparedContent,
    },
    UpsertDir {
        name: String,
        parent_eid: u32,
        root_idx: u16,
        flags: u8,
        kind: u8,
        mtime: i64,
        start_marked: bool,
        children: Vec<PreparedNode>,
        watched_dirs: Vec<PathBuf>,
        /// The subtree walk stopped at the budget room.
        truncated: bool,
    },
}

impl PreparedUpsert {
    /// Entries and transient bytes this prepared op holds (for per-batch room accounting).
    pub fn cost(&self) -> (usize, usize) {
        match self {
            PreparedUpsert::UpsertFile { name, content, .. } => {
                (1, std::mem::size_of::<Self>() + name.len() + content.approx_bytes())
            }
            PreparedUpsert::UpsertDir { name, children, .. } => (
                1 + children.len(),
                std::mem::size_of::<Self>()
                    + name.len()
                    + children.iter().map(PreparedNode::approx_bytes).sum::<usize>(),
            ),
            _ => (0, 0),
        }
    }
}

pub fn prepare_single_upsert(
    full_path: &Path,
    pinfo: &UpsertParentInfo,
    cfg: &SearchConfig,
    excluder: &Excluder,
) -> PreparedUpsert {
    let Some(name) = full_path.file_name().and_then(|s| s.to_str()) else {
        return PreparedUpsert::Ignore;
    };
    if excluder.is_blocked_mount(full_path) {
        return PreparedUpsert::Ignore;
    }
    // Removals always go through, also when the budget is full.
    let Ok(meta) = fs::symlink_metadata(full_path) else {
        return PreparedUpsert::Remove(full_path.to_path_buf());
    };
    if cfg.skip_marked
        && matches!(name, "CACHEDIR.TAG" | ".nosearch" | ".noindex")
    {
        return PreparedUpsert::MarkParentSkipped(pinfo.parent_eid);
    }
    if pinfo.parent_overflow {
        return PreparedUpsert::MarkParentSkipped(pinfo.parent_eid);
    }
    if pinfo.parent_skipped
        || pinfo.parent_depth >= MAX_WALK_DEPTH
        || dir_has_skip_marker(&pinfo.parent_path, cfg)
    {
        if dir_has_skip_marker(&pinfo.parent_path, cfg) && !pinfo.parent_skipped {
            return PreparedUpsert::MarkParentSkipped(pinfo.parent_eid);
        }
        return PreparedUpsert::Ignore;
    }

    let is_link = meta.file_type().is_symlink();
    let is_dir = !is_link && meta.is_dir();
    let is_hidden = name.starts_with('.');

    if (is_hidden && !cfg.index_hidden)
        || excluder.skip_name(name, is_dir)
        || excluder.skip_path(&full_path.to_string_lossy(), &pinfo.root_str)
        || (is_dir && meta.dev() != pinfo.root_dev)
    {
        return PreparedUpsert::Ignore;
    }
    if pinfo.room.entries == 0 || pinfo.room.bytes == 0 {
        // Over budget: leave the index as it is (the commit would refuse it anyway) and
        // skip the subtree walk and content extraction entirely.
        return PreparedUpsert::OverBudget;
    }

    let mut flags = 0u8;
    if is_dir {
        flags |= F_DIR;
    }
    if is_hidden {
        flags |= F_HIDDEN;
    }
    if is_link {
        flags |= F_LINK;
    }
    let is_private = pinfo.parent_private || ((meta.mode() & 0o077) == 0);
    if is_private {
        flags |= F_PRIVATE;
    }
    if !is_dir && is_secret_name(name) {
        flags |= F_SECRET;
    }
    let kind = classify_kind(name, is_dir);
    let size = if is_dir { 0 } else { meta.len() };
    let mtime = meta.mtime();

    if is_dir {
        let walk = walk_prepared_subtree(
            full_path,
            pinfo.parent_depth + 1,
            is_private,
            &pinfo.root_str,
            pinfo.root_dev,
            pinfo.root_content,
            cfg,
            excluder,
            Room {
                entries: pinfo.room.entries.saturating_sub(1),
                bytes: pinfo.room.bytes,
            },
        );
        let start_marked = walk.start_marked;
        let children = walk.nodes;
        let mut watched_dirs = walk.watched_dirs;
        if start_marked {
            flags |= F_SKIPPED;
        }
        if !watched_dirs.iter().any(|p| p == full_path) {
            watched_dirs.insert(0, full_path.to_path_buf());
        }
        PreparedUpsert::UpsertDir {
            name: name.to_string(),
            parent_eid: pinfo.parent_eid,
            root_idx: pinfo.root_idx as u16,
            flags,
            kind,
            mtime,
            start_marked,
            children,
            watched_dirs,
            truncated: walk.truncated,
        }
    } else if !is_link {
        let content = prepare_file_content(
            full_path,
            name,
            flags,
            kind,
            size,
            pinfo.root_content && !pinfo.parent_large_dir,
            cfg,
        );
        PreparedUpsert::UpsertFile {
            name: name.to_string(),
            parent_eid: pinfo.parent_eid,
            root_idx: pinfo.root_idx as u16,
            flags,
            kind,
            size,
            mtime,
            content,
        }
    } else {
        PreparedUpsert::UpsertFile {
            name: name.to_string(),
            parent_eid: pinfo.parent_eid,
            root_idx: pinfo.root_idx as u16,
            flags,
            kind,
            size,
            mtime,
            content: PreparedContent::None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RescanPlan {
    pub dir_eid: u32,
    pub root_idx: usize,
    pub dir_target: PathBuf,
    pub root_str: String,
    pub root_dev: u64,
    pub root_content: bool,
    pub is_private: bool,
    pub start_depth: usize,
    pub ancestor_skipped: bool,
    /// Budget room left in the index (the replaced subtree's slots stay tombstoned until
    /// the next full reconcile, so they do not count as free).
    pub room: Room,
}

#[derive(Debug, Clone)]
pub struct PreparedRescan {
    pub dir_eid: u32,
    pub root_idx: usize,
    pub start_marked: bool,
    pub nodes: Vec<PreparedNode>,
    pub watched_dirs: Vec<PathBuf>,
    pub truncated: bool,
}

impl RescanPlan {
    pub fn execute(self, cfg: &SearchConfig, excluder: &Excluder) -> PreparedRescan {
        if self.ancestor_skipped || self.start_depth >= MAX_WALK_DEPTH {
            return PreparedRescan {
                dir_eid: self.dir_eid,
                root_idx: self.root_idx,
                start_marked: self.ancestor_skipped,
                nodes: Vec::new(),
                watched_dirs: Vec::new(),
                truncated: false,
            };
        }
        let walk = walk_prepared_subtree(
            &self.dir_target,
            self.start_depth,
            self.is_private,
            &self.root_str,
            self.root_dev,
            self.root_content,
            cfg,
            excluder,
            self.room,
        );
        let mut watched_dirs = walk.watched_dirs;
        if !watched_dirs.iter().any(|p| p == &self.dir_target) {
            watched_dirs.insert(0, self.dir_target);
        }
        PreparedRescan {
            dir_eid: self.dir_eid,
            root_idx: self.root_idx,
            start_marked: walk.start_marked,
            nodes: walk.nodes,
            watched_dirs,
            truncated: walk.truncated,
        }
    }
}

impl SearchIndex {
    fn entry_depth(&self, mut eid: u32) -> usize {
        let mut depth = 0usize;
        while eid != 0 && depth < MAX_WALK_DEPTH + 4 {
            let Some(e) = self.get(eid) else {
                break;
            };
            if e.parent == 0 {
                break;
            }
            depth += 1;
            eid = e.parent;
        }
        depth
    }

    fn has_skipped_ancestor(&self, mut eid: u32) -> bool {
        let mut hops = 0usize;
        while eid != 0 && hops < MAX_WALK_DEPTH + 4 {
            let Some(e) = self.get(eid) else {
                break;
            };
            if e.flags & F_SKIPPED != 0 {
                return true;
            }
            eid = e.parent;
            hops += 1;
        }
        false
    }

    fn apply_prepared_content(&mut self, eid: u32, prep: PreparedContent) -> u8 {
        match prep {
            PreparedContent::None => C_NONE,
            PreparedContent::TooBig => C_TOOBIG,
            PreparedContent::Secret => {
                self.secret_files += 1;
                C_SECRET
            }
            PreparedContent::Words(words) => {
                if words.is_empty() {
                    C_NONE
                } else {
                    for fword in &words {
                        self.push_content_posting(fword, eid);
                    }
                    self.content_docs += 1;
                    C_DONE
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn index_file_content(
        &mut self,
        eid: u32,
        full_path: &Path,
        name: &str,
        flags: u8,
        kind: u8,
        size: u64,
        root_content: bool,
        cfg: &SearchConfig,
    ) -> u8 {
        let prep = prepare_file_content(full_path, name, flags, kind, size, root_content, cfg);
        self.apply_prepared_content(eid, prep)
    }

    fn push_content_posting(&mut self, word: &str, eid: u32) {
        self.content_postings.push(word, eid);
    }

    /// Unused in tests if lock-free path supersedes, keep `walk_subtree` for snapshot reuse builds.
    #[allow(clippy::too_many_arguments)]
    fn walk_subtree(
        &mut self,
        root_idx: u16,
        root_str: &str,
        root_dev: u64,
        root_content: bool,
        start_eid: u32,
        start_path: PathBuf,
        start_private: bool,
        cfg: &SearchConfig,
        excluder: &Excluder,
        watched_dirs: &mut Vec<PathBuf>,
        collect_watches: bool,
        reuse: Option<(&ReuseCache<'_>, u32)>,
        mut throttle: Option<&mut SysThrottle>,
        stop: Option<&AtomicBool>,
    ) {
        let (reuse, start_old) = match reuse {
            Some((rc, old)) => (Some(rc), old),
            None => (None, 0),
        };
        let mut visited_dirs: HashSet<(u64, u64)> = HashSet::new();
        if let Ok(m) = fs::symlink_metadata(&start_path) {
            visited_dirs.insert((m.dev(), m.ino()));
        }
        // (new dir eid, path, private, depth, matching dir eid in the previous snapshot or 0)
        let mut queue: Vec<(u32, PathBuf, bool, usize, u32)> =
            vec![(start_eid, start_path, start_private, 0, start_old)];
        let mut processed_files = 0usize;

        while let Some((parent_eid, dir_path, parent_private, depth, old_dir)) = queue.pop() {
            if stop.is_some_and(|s| s.load(Ordering::Relaxed)) {
                return;
            }
            if self.over_budget() {
                return;
            }
            if depth >= MAX_WALK_DEPTH {
                continue;
            }
            let Some(dir_res) = read_dir_bounded(
                &dir_path,
                cfg,
                MAX_FLAT_FOLDER_CONTENT_FILES,
                MAX_FLAT_FOLDER_ENTRIES,
            ) else {
                continue;
            };
            if dir_res.marked {
                if let Some(pe) = self.entries.get_mut((parent_eid - 1) as usize) {
                    pe.flags |= F_SKIPPED;
                }
                continue;
            }
            if depth > 0 && collect_watches {
                watched_dirs.push(dir_path.clone());
            }
            let dir_content = root_content && !dir_res.skip_content;

            // Previous-snapshot children of this directory by name (transient, per directory).
            let old_kids: HashMap<&str, u32> = match reuse {
                Some(rc) if old_dir != 0 => rc
                    .prev
                    .child_iter(old_dir)
                    .filter_map(|cid| rc.prev.get(cid).map(|e| (rc.prev.entry_name(e), cid)))
                    .collect(),
                _ => HashMap::new(),
            };

            for (name, full_path) in dir_res.entries {
                let is_hidden = name.starts_with('.');
                if is_hidden && !cfg.index_hidden {
                    continue;
                }
                // A network or pseudo mount point: even `lstat()` of its name enters it.
                if excluder.is_blocked_mount(&full_path) {
                    continue;
                }
                let Ok(meta) = fs::symlink_metadata(&full_path) else {
                    continue;
                };
                let ftype = meta.file_type();
                let is_link = ftype.is_symlink();
                let is_dir = !is_link && ftype.is_dir();

                if excluder.skip_name(&name, is_dir) {
                    continue;
                }
                let full_str = full_path.to_string_lossy();
                if excluder.skip_path(&full_str, root_str) {
                    continue;
                }
                if is_dir {
                    if meta.dev() != root_dev {
                        continue;
                    }
                    if !visited_dirs.insert((meta.dev(), meta.ino())) {
                        // Guard against bind-mount / hardlink directory cycles.
                        continue;
                    }
                }

                let mut flags = 0u8;
                if is_dir {
                    flags |= F_DIR;
                }
                if is_hidden {
                    flags |= F_HIDDEN;
                }
                if is_link {
                    flags |= F_LINK;
                }
                let is_private = parent_private || ((meta.mode() & 0o077) == 0);
                if is_private {
                    flags |= F_PRIVATE;
                }
                if !is_dir && is_secret_name(&name) {
                    flags |= F_SECRET;
                }
                let kind = classify_kind(&name, is_dir);
                let size = if is_dir { 0 } else { meta.len() };
                let mtime = meta.mtime();

                if self.over_budget() {
                    return;
                }
                let eid = self.add_entry(
                    Entry {
                        parent: parent_eid,
                        name_off: 0,
                        name_len: 0,
                        root_idx,
                        flags,
                        kind,
                        cstate: C_NONE,
                        alive: true,
                        first_child: 0,
                        next_sibling: 0,
                        size,
                        mtime,
                    },
                    &name,
                    true,
                );

                let old_eid = old_kids.get(name.as_str()).copied().unwrap_or(0);
                if is_dir {
                    let old_sub = reuse
                        .and_then(|rc| rc.prev.get(old_eid))
                        .filter(|e| e.flags & F_DIR != 0 && e.flags & F_LINK == 0)
                        .map(|_| old_eid)
                        .unwrap_or(0);
                    queue.push((eid, full_path, is_private, depth + 1, old_sub));
                } else if !is_link {
                    processed_files += 1;
                    if processed_files.is_multiple_of(64) {
                        if stop.is_some_and(|s| s.load(Ordering::Relaxed)) {
                            return;
                        }
                        if let Some(ref mut thr) = throttle {
                            let d = thr.sample_delay();
                            if thr.hard_paused() {
                                // Game Mode / manual pause: stop completely until it ends.
                                thr.wait_while_paused(stop);
                            } else if !d.is_zero() {
                                std::thread::sleep(d);
                            }
                        }
                    }

                    // Incremental `(mtime, size)` reuse from persisted snapshot when unchanged!
                    let reused_state = reuse.and_then(|rc| {
                        let old = rc.prev.get(old_eid)?;
                        (old.flags & F_DIR == 0 && old.mtime == mtime && old.size == size)
                            .then_some((rc, old.cstate))
                    });
                    let cstate = if let Some((rc, old_cstate)) = reused_state {
                        self.reused_content_files += 1;
                        match old_cstate {
                            C_DONE => {
                                let toks = rc.tokens_of(old_eid);
                                if toks.is_empty() {
                                    C_NONE
                                } else {
                                    for &tid in toks {
                                        if let Some(tok) = rc.vocab.get(tid as usize) {
                                            self.push_content_posting(tok, eid);
                                        }
                                    }
                                    self.content_docs += 1;
                                    C_DONE
                                }
                            }
                            C_SECRET => {
                                self.secret_files += 1;
                                C_SECRET
                            }
                            other => other,
                        }
                    } else {
                        self.index_file_content(
                            eid,
                            &full_path,
                            &name,
                            flags,
                            kind,
                            size,
                            dir_content,
                            cfg,
                        )
                    };
                    if cstate != C_NONE {
                        if let Some(ent) = self.entries.get_mut((eid - 1) as usize) {
                            ent.cstate = cstate;
                        }
                    }
                }
            }
        }
    }

    /// Perform a full crawl of all configured root directories, returning all indexed
    /// directory paths (for `inotify` watch registration).
    pub fn full_build(&mut self, cfg: &SearchConfig, excluder: &Excluder) -> Vec<PathBuf> {
        self.build_internal(cfg, excluder, None, None, None, Self::entry_budget(cfg))
    }

    /// Perform a throttled full crawl (used by the background daemon).
    pub fn full_build_throttled(
        &mut self,
        cfg: &SearchConfig,
        excluder: &Excluder,
        throttle: &mut SysThrottle,
        stop: Option<&AtomicBool>,
    ) -> Vec<PathBuf> {
        self.build_internal(
            cfg,
            excluder,
            None,
            Some(throttle),
            stop,
            Self::entry_budget(cfg),
        )
    }

    /// Incrementally validate a reloaded on-disk snapshot against live `(mtime, size)` metadata,
    /// reusing cached content tokens for every unchanged file so restarts avoid re-extracting.
    pub fn sync_from_snapshot(
        &mut self,
        prev: &SearchIndex,
        cfg: &SearchConfig,
        excluder: &Excluder,
        throttle: Option<&mut SysThrottle>,
        stop: Option<&AtomicBool>,
    ) -> Vec<PathBuf> {
        let reuse = ReuseCache::from_index(prev);
        // The previous index and the reuse tables stay alive for the whole walk: they count
        // against the same byte budget as the new index.
        let outer = self.reserved_bytes;
        self.reserved_bytes = outer
            .saturating_add(prev.heap_bytes())
            .saturating_add(reuse.heap_bytes());
        let watched = self.build_internal(
            cfg,
            excluder,
            Some(&reuse),
            throttle,
            stop,
            Self::entry_budget(cfg),
        );
        self.reserved_bytes = outer;
        drop(reuse);
        trim_heap();
        watched
    }

    pub fn entry_budget(cfg: &SearchConfig) -> usize {
        if cfg.memory_cap_on() {
            MAX_TOTAL_ENTRIES_LOW_RAM
        } else {
            MAX_TOTAL_ENTRIES
        }
    }

    fn build_internal(
        &mut self,
        cfg: &SearchConfig,
        excluder: &Excluder,
        reuse: Option<&ReuseCache<'_>>,
        mut throttle: Option<&mut SysThrottle>,
        stop: Option<&AtomicBool>,
        max_entries: usize,
    ) -> Vec<PathBuf> {
        self.clear();
        self.limits = IndexLimits {
            bytes: self.limits.bytes.min(cfg.index_byte_budget()),
            entries: max_entries,
        };
        self.begin_bulk();
        // Classified from the mount table before any `stat()`: pseudo filesystems are never
        // roots, network ones only after the opt-in and an isolated probe.
        let selection = cfg.resolve_roots();
        self.skipped_roots = selection.skipped;
        let mut watched_dirs = Vec::new();

        for spec in selection.roots {
            if stop.is_some_and(|s| s.load(Ordering::Relaxed)) {
                break;
            }
            if self.over_budget() {
                break;
            }
            let t0 = Instant::now();
            let rp = spec.path;
            let dev = spec.dev;
            let network = spec.network;
            let fstype = spec.fstype;
            let root_str = rp.to_string_lossy().trim_end_matches('/').to_string();
            let root_str = if root_str.is_empty() {
                "/".to_string()
            } else {
                root_str
            };
            let root_content = cfg.location_content(&root_str, network);
            let root_idx = self.roots.len() as u16;
            self.roots.push(RootRecord {
                path: root_str.clone(),
                eid: 0,
                dev,
                fstype,
                network,
                state: "scanning",
                online: true,
                content: root_content,
                last_full: 0.0,
                last_quick: 0.0,
                scan_s: 0.0,
            });
            let base_name = rp
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&root_str)
                .to_string();
            let root_eid = self.add_entry(
                Entry {
                    parent: 0,
                    name_off: 0,
                    name_len: 0,
                    root_idx,
                    flags: F_DIR,
                    kind: K_FOLDER,
                    cstate: C_NONE,
                    alive: true,
                        first_child: 0,
                        next_sibling: 0,
                    size: 0,
                    mtime: spec.mtime,
                },
                &base_name,
                false,
            );
            if let Some(rec) = self.roots.get_mut(usize::from(root_idx)) {
                rec.eid = root_eid;
            }

            // Never register inotify watches anywhere on a network filesystem.
            if !network {
                watched_dirs.push(rp.clone());
            }
            let reuse_root = reuse.map(|rc| {
                let old_root = rc
                    .prev
                    .roots
                    .iter()
                    .find(|r| r.path == root_str)
                    .map(|r| r.eid)
                    .unwrap_or(0);
                (rc, old_root)
            });
            self.walk_subtree(
                root_idx,
                &root_str,
                dev,
                root_content,
                root_eid,
                rp,
                false,
                cfg,
                excluder,
                &mut watched_dirs,
                !network,
                reuse_root,
                throttle.as_deref_mut(),
                stop,
            );

            let elapsed = t0.elapsed().as_secs_f64();
            let now = now_epoch_f64();
            if let Some(rec) = self.roots.get_mut(usize::from(root_idx)) {
                rec.state = "complete";
                rec.last_full = now;
                rec.last_quick = now;
                rec.scan_s = elapsed;
            }
        }

        self.finish_bulk();
        self.shrink_to_fit();
        trim_heap();
        watched_dirs
    }

    /// Persist a compacted snapshot of the index atomically (`tmp` + `rename`) to `path`.
    pub fn save_to_disk(&self, path: &Path) -> io::Result<()> {
        if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing symlink index snapshot target",
            ));
        }
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                paths::create_dir_0700(parent)?;
            }
        }
        // Compact live entries (re-numbering old eid -> new 1-based eid) so tombstones aren't
        // stored. `old_to_new[old_eid]` (0 = dead) is one flat `u32` per entry, no hash map.
        let mut old_to_new: Vec<u32> = vec![0; self.entries.len() + 1];
        let mut n_live = 0u32;
        for (i, e) in self.entries.iter().enumerate() {
            if e.alive {
                n_live += 1;
                old_to_new[i + 1] = n_live;
            }
        }
        let remap = |old: u32| old_to_new.get(old as usize).copied().unwrap_or(0);

        let seq = INDEX_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_extension(format!("db.tmp.{}.{seq}", std::process::id()));
        let write_res: io::Result<()> = (|| {
            let f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&tmp)?;
            let mut w = BufWriter::new(f);
            w.write_all(INDEX_SNAP_MAGIC)?;

            // Roots
            w.write_all(&(self.roots.len() as u32).to_le_bytes())?;
            for r in &self.roots {
                write_str(&mut w, &r.path)?;
                let new_eid = remap(r.eid);
                w.write_all(&new_eid.to_le_bytes())?;
                w.write_all(&r.dev.to_le_bytes())?;
                write_str(&mut w, &r.fstype)?;
                w.write_all(&[u8::from(r.network), u8::from(r.online), u8::from(r.content)])?;
                write_str(&mut w, r.state)?;
                w.write_all(&r.last_full.to_le_bytes())?;
                w.write_all(&r.last_quick.to_le_bytes())?;
                w.write_all(&r.scan_s.to_le_bytes())?;
            }

            // Compacted live entries
            w.write_all(&n_live.to_le_bytes())?;
            for e in self.entries.iter().filter(|e| e.alive) {
                let name = self.entry_name(e);
                let new_parent = remap(e.parent);
                w.write_all(&new_parent.to_le_bytes())?;
                w.write_all(&e.root_idx.to_le_bytes())?;
                w.write_all(&[e.flags, e.kind, e.cstate])?;
                w.write_all(&e.size.to_le_bytes())?;
                w.write_all(&e.mtime.to_le_bytes())?;
                write_str(&mut w, name)?;
            }

            // Content postings (streamed directly with one reusable buffer — 0 extra RAM peak!)
            let active_count = self
                .content_postings
                .iter_from("")
                .filter(|(_, ids)| ids.iter().any(|old| remap(old) != 0))
                .count() as u32;
            w.write_all(&active_count.to_le_bytes())?;
            let mut remapped: Vec<u32> = Vec::with_capacity(256);
            for (tok, ids) in self.content_postings.iter_from("") {
                remapped.clear();
                remapped.extend(ids.iter().map(&remap).filter(|&n| n != 0));
                if !remapped.is_empty() {
                    write_str(&mut w, tok)?;
                    w.write_all(&(remapped.len() as u32).to_le_bytes())?;
                    for &id in &remapped {
                        w.write_all(&id.to_le_bytes())?;
                    }
                }
            }
            w.flush()?;
            w.into_inner()
                .map_err(|e| e.into_error())?
                .sync_all()?;
            fs::rename(&tmp, path)?;
            // Make the rename itself durable: without syncing the directory a crash right
            // after the save can bring back the previous snapshot (or none at all).
            sync_parent_dir(path)?;
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        // Clean up any stale legacy SQLite WAL/SHM sidecars beside the binary snapshot.
        let base = path.as_os_str().to_string_lossy();
        for suffix in ["-wal", "-shm"] {
            let sidecar = PathBuf::from(format!("{base}{suffix}"));
            if sidecar.exists() {
                let _ = fs::remove_file(&sidecar);
            }
        }
        Ok(())
    }

    /// Load a previously persisted snapshot from `path`, rebuilding in-memory `children` and
    /// `name_postings`. Returns `None` on missing/corrupt files without panicking.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn load_from_disk(path: &Path) -> Option<Self> {
        Self::load_from_disk_within(path, IndexLimits::default())
    }

    /// [`load_from_disk`](Self::load_from_disk) under `limits`: record counts are checked
    /// against the file size and the budget *before* anything is reserved, and loading stops
    /// (returns `None`) as soon as the rebuilt index would pass the byte budget.
    pub fn load_from_disk_within(path: &Path, limits: IndexLimits) -> Option<Self> {
        let f = File::open(path).ok()?;
        let file_len = f.metadata().ok()?.len();
        let mut r = BufReader::new(f);
        let mut magic = [0u8; 8];
        r.read_exact(&mut magic).ok()?;
        if &magic != INDEX_SNAP_MAGIC {
            return None;
        }

        let mut idx = SearchIndex::with_limits(limits);
        let n_roots = read_u32(&mut r)? as usize;
        if n_roots > 4096 {
            return None;
        }
        for _ in 0..n_roots {
            let rpath = read_str(&mut r)?;
            let eid = read_u32(&mut r)?;
            let dev = read_u64(&mut r)?;
            let fstype = read_str(&mut r)?;
            let mut bools = [0u8; 3];
            r.read_exact(&mut bools).ok()?;
            let st_str = read_str(&mut r)?;
            let state: &'static str = match st_str.as_str() {
                "complete" => "complete",
                "scanning" => "scanning",
                _ => "new",
            };
            let last_full = read_f64(&mut r)?;
            let last_quick = read_f64(&mut r)?;
            let scan_s = read_f64(&mut r)?;
            idx.roots.push(RootRecord {
                path: rpath,
                eid,
                dev,
                fstype,
                network: bools[0] != 0,
                state,
                online: bools[1] != 0,
                content: bools[2] != 0,
                last_full,
                last_quick,
                scan_s,
            });
        }

        let n_entries = read_u32(&mut r)? as usize;
        // A forged or truncated header must not drive the reservation below: every record
        // takes at least MIN_SNAP_ENTRY_BYTES on disk and 40 bytes in memory.
        if n_entries > limits.entries
            || (n_entries as u64).saturating_mul(MIN_SNAP_ENTRY_BYTES) > file_len
            || n_entries.saturating_mul(std::mem::size_of::<Entry>()) > limits.bytes
        {
            return None;
        }
        idx.entries.reserve_exact(n_entries);
        idx.begin_bulk();
        let mut name_buf: Vec<u8> = Vec::with_capacity(256);
        for i in 0..n_entries {
            if i & 4095 == 4095 && idx.est_bytes() >= limits.bytes {
                return None;
            }
            let parent = read_u32(&mut r)?;
            let root_idx = read_u16(&mut r)?;
            let mut b3 = [0u8; 3];
            r.read_exact(&mut b3).ok()?;
            let size = read_u64(&mut r)?;
            let mtime = read_i64(&mut r)?;
            let name = read_str_into(&mut r, &mut name_buf)?;
            let index_name = parent != 0;
            // A parent must precede its children (snapshots are written in eid order).
            let parent = if parent as usize > idx.entries.len() {
                0
            } else {
                parent
            };
            let cstate = b3[2];
            if cstate == C_DONE {
                idx.content_docs += 1;
            } else if cstate == C_SECRET {
                idx.secret_files += 1;
            }
            idx.add_entry(
                Entry {
                    parent,
                    name_off: 0,
                    name_len: 0,
                    root_idx,
                    flags: b3[0],
                    kind: b3[1],
                    cstate,
                    alive: true,
                    first_child: 0,
                    next_sibling: 0,
                    size,
                    mtime,
                },
                name,
                index_name,
            );
        }

        let n_postings = read_u32(&mut r)? as usize;
        if n_postings > 5_000_000
            || (n_postings as u64).saturating_mul(MIN_SNAP_POSTING_BYTES) > file_len
        {
            return None;
        }
        let max_eid = idx.entries.len() as u32;
        for i in 0..n_postings {
            if i & 1023 == 1023 && idx.est_bytes() >= limits.bytes {
                return None;
            }
            let tok = read_str_into(&mut r, &mut name_buf)?;
            let cnt = read_u32(&mut r)? as usize;
            if cnt > 2_000_000 || (cnt as u64).saturating_mul(4) > file_len {
                return None;
            }
            for _ in 0..cnt {
                let id = read_u32(&mut r)?;
                if id >= 1 && id <= max_eid {
                    idx.content_postings.push(tok, id);
                }
            }
        }
        idx.finish_bulk();
        idx.shrink_to_fit();
        if idx.est_bytes() > limits.bytes {
            return None;
        }
        Some(idx)
    }

    pub fn lookup_upsert_parent(&self, full_path: &Path) -> Option<UpsertParentInfo> {
        let parent_path = full_path.parent()?;
        let parent_str = parent_path.to_string_lossy();
        let (parent_eid, root_idx) = self.lookup_path(&parent_str)?;
        let r = self.roots.get(root_idx)?;
        let parent_private = self
            .get(parent_eid)
            .map(|p| p.flags & F_PRIVATE != 0)
            .unwrap_or(false);
        let parent_depth = self.entry_depth(parent_eid);
        let parent_skipped = self.has_skipped_ancestor(parent_eid);
        let (parent_overflow, parent_large_dir) = if parent_skipped {
            (false, true)
        } else {
            let count = self
                .child_iter(parent_eid)
                .take(MAX_FLAT_FOLDER_ENTRIES)
                .count();
            (
                count >= MAX_FLAT_FOLDER_ENTRIES,
                count > MAX_FLAT_FOLDER_CONTENT_FILES,
            )
        };
        Some(UpsertParentInfo {
            parent_eid,
            root_idx,
            root_str: r.path.clone(),
            root_dev: r.dev,
            root_content: r.content,
            parent_private,
            parent_depth,
            parent_skipped,
            parent_overflow,
            parent_large_dir,
            parent_path: parent_path.to_path_buf(),
            room: self.room(),
        })
    }

    fn insert_prepared_nodes(
        &mut self,
        root_eid: u32,
        root_idx: u16,
        nodes: Vec<PreparedNode>,
    ) {
        let mut eids: Vec<u32> = Vec::with_capacity(nodes.len());
        for node in nodes {
            // Nodes come parent-first, so stopping here never orphans a committed child.
            if self.over_budget() {
                break;
            }
            let parent = match node.parent_rel {
                None => root_eid,
                Some(idx) => eids.get(idx).copied().unwrap_or(root_eid),
            };
            let eid = self.add_entry(
                Entry {
                    parent,
                    name_off: 0,
                    name_len: 0,
                    root_idx,
                    flags: node.flags,
                    kind: node.kind,
                    cstate: C_NONE,
                    alive: true,
                    first_child: 0,
                    next_sibling: 0,
                    size: node.size,
                    mtime: node.mtime,
                },
                &node.name,
                true,
            );
            let cstate = self.apply_prepared_content(eid, node.content);
            if cstate != C_NONE {
                if let Some(ent) = self.entries.get_mut((eid - 1) as usize) {
                    ent.cstate = cstate;
                }
            }
            eids.push(eid);
        }
    }

    pub fn commit_prepared_upsert(&mut self, op: PreparedUpsert) -> Vec<PathBuf> {
        match op {
            PreparedUpsert::Ignore => Vec::new(),
            PreparedUpsert::OverBudget => {
                self.truncated = true;
                Vec::new()
            }
            PreparedUpsert::Remove(p) => {
                self.remove_path(&p);
                Vec::new()
            }
            PreparedUpsert::MarkParentSkipped(parent_eid) => {
                let old_kids: Vec<u32> = self.child_iter(parent_eid).collect();
                for kid in old_kids {
                    self.kill_subtree(kid);
                }
                if let Some(pe) = (parent_eid as usize)
                    .checked_sub(1)
                    .and_then(|i| self.entries.get_mut(i))
                {
                    pe.first_child = 0;
                    pe.flags |= F_SKIPPED;
                }
                Vec::new()
            }
            PreparedUpsert::UpsertFile {
                name,
                parent_eid,
                root_idx,
                flags,
                kind,
                size,
                mtime,
                content,
                ..
            } => {
                if self.get(parent_eid).is_none() || self.has_skipped_ancestor(parent_eid) {
                    return Vec::new();
                }
                // Refuse before touching the old entry: a stale entry beats a missing one.
                if self.over_budget() {
                    return Vec::new();
                }
                if let Some(old_eid) = self.child_iter(parent_eid).find(|&cid| {
                    self.get(cid)
                        .map(|e| self.entry_name(e) == name)
                        .unwrap_or(false)
                }) {
                    self.mark_dead(old_eid);
                    self.unlink_child(parent_eid, old_eid);
                }
                self.maybe_compact();
                let eid = self.add_entry(
                    Entry {
                        parent: parent_eid,
                        name_off: 0,
                        name_len: 0,
                        root_idx,
                        flags,
                        kind,
                        cstate: C_NONE,
                        alive: true,
                        first_child: 0,
                        next_sibling: 0,
                        size,
                        mtime,
                    },
                    &name,
                    true,
                );
                let cstate = self.apply_prepared_content(eid, content);
                if cstate != C_NONE {
                    if let Some(ent) = self.entries.get_mut((eid - 1) as usize) {
                        ent.cstate = cstate;
                    }
                }
                self.maybe_compact();
                Vec::new()
            }
            PreparedUpsert::UpsertDir {
                name,
                parent_eid,
                root_idx,
                flags,
                kind,
                mtime,
                start_marked,
                children,
                watched_dirs,
                truncated,
                ..
            } => {
                if self.get(parent_eid).is_none() || self.has_skipped_ancestor(parent_eid) {
                    return Vec::new();
                }
                if self.over_budget() {
                    return Vec::new();
                }
                if truncated {
                    self.truncated = true;
                    self.budget_stop.get_or_insert(BudgetStop::Bytes);
                }
                if let Some(old_eid) = self.child_iter(parent_eid).find(|&cid| {
                    self.get(cid)
                        .map(|e| self.entry_name(e) == name)
                        .unwrap_or(false)
                }) {
                    self.kill_subtree(old_eid);
                    self.unlink_child(parent_eid, old_eid);
                }
                self.maybe_compact();
                let dir_eid = self.add_entry(
                    Entry {
                        parent: parent_eid,
                        name_off: 0,
                        name_len: 0,
                        root_idx,
                        flags,
                        kind,
                        cstate: C_NONE,
                        alive: true,
                        first_child: 0,
                        next_sibling: 0,
                        size: 0,
                        mtime,
                    },
                    &name,
                    true,
                );
                if !start_marked {
                    self.insert_prepared_nodes(dir_eid, root_idx, children);
                }
                self.maybe_compact();
                if start_marked {
                    Vec::new()
                } else {
                    watched_dirs
                }
            }
        }
    }

    /// Incrementally insert or update a single path (e.g. triggered by `inotify` or tests).
    /// Returns `Some(dir_path)` if a new directory was indexed and should be watched.
    #[allow(dead_code)]
    pub fn upsert_path(
        &mut self,
        full_path: &Path,
        cfg: &SearchConfig,
        excluder: &Excluder,
    ) -> Option<PathBuf> {
        let pinfo = self.lookup_upsert_parent(full_path)?;
        let op = prepare_single_upsert(full_path, &pinfo, cfg, excluder);
        let is_new_dir = matches!(op, PreparedUpsert::UpsertDir { start_marked: false, .. });
        let _ = self.commit_prepared_upsert(op);
        if is_new_dir {
            Some(full_path.to_path_buf())
        } else {
            None
        }
    }

    /// Tombstone `full_path` (and its subtree if it is a directory).
    pub fn remove_path(&mut self, full_path: &Path) {
        let s = full_path.to_string_lossy();
        let Some((eid, _)) = self.lookup_path(&s) else {
            return;
        };
        let parent = self.get(eid).map(|e| e.parent).unwrap_or(0);
        if parent != 0 {
            self.unlink_child(parent, eid);
        }
        self.kill_subtree(eid);
    }

    pub fn prepare_rescan_plan(&self, target: &Path) -> Option<RescanPlan> {
        // `symlink_metadata`: a symlink to a directory is NOT walked (it would index whatever the
        // link points at, outside the root, under the link's entry); its parent is rescanned.
        let is_real_dir = fs::symlink_metadata(target)
            .map(|m| m.is_dir())
            .unwrap_or(false);
        let dir_target = if is_real_dir {
            target.to_path_buf()
        } else {
            target.parent()?.to_path_buf()
        };
        let norm = dir_target.to_string_lossy();
        let (dir_eid, root_idx) = self.lookup_path(&norm)?;
        // Only a real indexed directory may be re-walked (never a file or link entry).
        let is_dir_entry = self
            .get(dir_eid)
            .map(|e| e.flags & F_DIR != 0 && e.flags & F_LINK == 0)
            .unwrap_or(false);
        if !is_dir_entry {
            return None;
        }
        let r = self.roots.get(root_idx)?;
        let is_private = self
            .get(dir_eid)
            .map(|e| e.flags & F_PRIVATE != 0)
            .unwrap_or(false);
        let start_depth = self.entry_depth(dir_eid);
        let ancestor_skipped = self.has_skipped_ancestor(dir_eid);
        Some(RescanPlan {
            dir_eid,
            root_idx,
            dir_target,
            root_str: r.path.clone(),
            root_dev: r.dev,
            root_content: r.content,
            is_private,
            start_depth,
            ancestor_skipped,
            room: self.room(),
        })
    }

    pub fn commit_rescan(&mut self, done: PreparedRescan) -> Option<Vec<PathBuf>> {
        let valid = self
            .get(done.dir_eid)
            .map(|e| {
                e.flags & F_DIR != 0
                    && e.flags & F_LINK == 0
                    && usize::from(e.root_idx) == done.root_idx
            })
            .unwrap_or(false);
        if !valid {
            return None;
        }
        let old_kids: Vec<u32> = self.child_iter(done.dir_eid).collect();
        for kid in old_kids {
            self.kill_subtree(kid);
        }
        if let Some(e) = self.entries.get_mut((done.dir_eid - 1) as usize) {
            e.first_child = 0;
            if done.start_marked {
                e.flags |= F_SKIPPED;
            }
        }
        if done.truncated {
            self.truncated = true;
            self.budget_stop.get_or_insert(BudgetStop::Bytes);
        }
        if !done.start_marked {
            self.begin_bulk();
            self.insert_prepared_nodes(done.dir_eid, done.root_idx as u16, done.nodes);
            self.finish_bulk();
        }
        if let Some(rec) = self.roots.get_mut(done.root_idx) {
            rec.last_quick = now_epoch_f64();
        }
        Some(done.watched_dirs)
    }

    /// Re-scan a specific directory subtree inside an existing root (for targeted `rescan <path>`).
    /// Returns `Some(watched_dirs)` if `target` was inside an indexed root, or `None` to fall back to full scan.
    #[allow(dead_code)]
    pub fn rescan_subtree(
        &mut self,
        target: &Path,
        cfg: &SearchConfig,
        excluder: &Excluder,
    ) -> Option<Vec<PathBuf>> {
        let plan = self.prepare_rescan_plan(target)?;
        let done = plan.execute(cfg, excluder);
        self.commit_rescan(done)
    }

    /// Fast O(log V) frequency estimate for a name token prefix (for rarest-word query seeding).
    pub fn name_prefix_freq_hint(&self, prefix: &str) -> usize {
        Self::prefix_freq_hint(&self.name_postings, prefix)
    }

    /// Fast O(log V) frequency estimate for a content token prefix.
    pub fn content_prefix_freq_hint(&self, prefix: &str) -> usize {
        Self::prefix_freq_hint(&self.content_postings, prefix)
    }

    fn prefix_freq_hint(ti: &TokenIndex, prefix: &str) -> usize {
        if prefix.is_empty() {
            return usize::MAX;
        }
        let mut total = 0usize;
        for (seen_toks, (_, ids)) in ti.prefix(prefix).enumerate() {
            total = total.saturating_add(ids.len());
            if seen_toks + 1 >= 8 || total >= 2000 {
                break;
            }
        }
        total
    }

    /// Collect candidate entry IDs whose name token starts with `prefix` (capped at `limit`).
    pub fn prefix_name_candidates(&self, prefix: &str, limit: usize) -> Vec<u32> {
        self.prefix_candidates(&self.name_postings, prefix, limit)
    }

    /// Collect candidate entry IDs whose content token starts with `prefix` (capped at `limit`).
    pub fn prefix_content_candidates(&self, prefix: &str, limit: usize) -> Vec<u32> {
        self.prefix_candidates(&self.content_postings, prefix, limit)
    }

    fn prefix_candidates(&self, ti: &TokenIndex, prefix: &str, limit: usize) -> Vec<u32> {
        let mut out = Vec::new();
        if prefix.is_empty() || limit == 0 {
            return out;
        }
        for (_, ids) in ti.prefix(prefix) {
            for eid in ids.iter() {
                if self.get(eid).is_some() {
                    out.push(eid);
                    if out.len() >= limit {
                        return out;
                    }
                }
            }
        }
        out
    }

    /// In-memory index footprint in bytes (for `status.stats`): entries + names + name tokens.
    pub fn approx_bytes(&self) -> usize {
        self.entries.capacity() * std::mem::size_of::<Entry>()
            + self.names_arena.capacity()
            + self.name_postings.heap_bytes()
    }

    pub fn approx_content_bytes(&self) -> usize {
        self.content_postings.heap_bytes()
    }

    /// Total heap bytes held by the index structures.
    pub fn heap_bytes(&self) -> usize {
        self.approx_bytes()
            + self.approx_content_bytes()
            + self
                .roots
                .iter()
                .map(|r| std::mem::size_of::<RootRecord>() + r.path.capacity() + r.fstype.capacity())
                .sum::<usize>()
    }
}

/// Read-only view of the previous snapshot used to skip re-extracting unchanged files.
/// Files are matched structurally (same root, same parent chain, same name) instead of through a
/// full-path `HashMap<String, _>`, so the only extra memory is a CSR doc -> content-token table.
struct ReuseCache<'a> {
    prev: &'a SearchIndex,
    vocab: Vec<&'a str>,
    /// `doc_tok[doc_off[eid]..doc_off[eid + 1]]` = content token IDs of previous entry `eid`.
    doc_off: Vec<u32>,
    doc_tok: Vec<u32>,
}

impl<'a> ReuseCache<'a> {
    fn from_index(idx: &'a SearchIndex) -> Self {
        let n = idx.entries.len() + 2;
        let mut vocab: Vec<&'a str> = Vec::with_capacity(idx.content_postings.len());
        let mut doc_off = vec![0u32; n];
        for (tok, ids) in idx.content_postings.iter_from("") {
            vocab.push(tok);
            for eid in ids.iter() {
                if idx.get(eid).is_some() {
                    doc_off[eid as usize + 1] += 1;
                }
            }
        }
        for i in 1..n {
            doc_off[i] += doc_off[i - 1];
        }
        let mut cursor = doc_off.clone();
        let mut doc_tok = vec![0u32; doc_off[n - 1] as usize];
        for (tid, (_, ids)) in idx.content_postings.iter_from("").enumerate() {
            for eid in ids.iter() {
                if idx.get(eid).is_some() {
                    let c = &mut cursor[eid as usize];
                    doc_tok[*c as usize] = tid as u32;
                    *c += 1;
                }
            }
        }
        Self {
            prev: idx,
            vocab,
            doc_off,
            doc_tok,
        }
    }

    fn heap_bytes(&self) -> usize {
        self.vocab.capacity() * std::mem::size_of::<&str>()
            + (self.doc_off.capacity() + self.doc_tok.capacity()) * 4
    }

    fn tokens_of(&self, eid: u32) -> &[u32] {
        let i = eid as usize;
        match (self.doc_off.get(i), self.doc_off.get(i + 1)) {
            (Some(&a), Some(&b)) => self.doc_tok.get(a as usize..b as usize).unwrap_or(&[]),
            _ => &[],
        }
    }
}

/// `fsync()` the directory holding `path` so a completed `rename()` survives a crash.
fn sync_parent_dir(path: &Path) -> io::Result<()> {
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    File::open(dir)?.sync_all()
}

fn write_str<W: Write>(w: &mut W, s: &str) -> io::Result<()> {
    let b = s.as_bytes();
    w.write_all(&(b.len() as u32).to_le_bytes())?;
    w.write_all(b)
}

fn read_u16<R: Read>(r: &mut R) -> Option<u16> {
    let mut b = [0u8; 2];
    r.read_exact(&mut b).ok()?;
    Some(u16::from_le_bytes(b))
}

fn read_u32<R: Read>(r: &mut R) -> Option<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b).ok()?;
    Some(u32::from_le_bytes(b))
}

fn read_u64<R: Read>(r: &mut R) -> Option<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b).ok()?;
    Some(u64::from_le_bytes(b))
}

fn read_i64<R: Read>(r: &mut R) -> Option<i64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b).ok()?;
    Some(i64::from_le_bytes(b))
}

fn read_f64<R: Read>(r: &mut R) -> Option<f64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b).ok()?;
    Some(f64::from_le_bytes(b))
}

/// Read a length-prefixed UTF-8 string into a reusable buffer (no per-record allocation).
fn read_str_into<'b, R: Read>(r: &mut R, buf: &'b mut Vec<u8>) -> Option<&'b str> {
    let len = read_u32(r)? as usize;
    if len > 16 * 1024 * 1024 {
        return None;
    }
    buf.clear();
    buf.resize(len, 0);
    r.read_exact(buf).ok()?;
    std::str::from_utf8(buf).ok()
}

fn read_str<R: Read>(r: &mut R) -> Option<String> {
    let len = read_u32(r)? as usize;
    if len > 16 * 1024 * 1024 {
        return None;
    }
    let mut b = vec![0u8; len];
    r.read_exact(&mut b).ok()?;
    String::from_utf8(b).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SearchPaths;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn budget_sandbox(tag: &str, files: usize) -> (PathBuf, SearchConfig, Excluder) {
        let dir = std::env::temp_dir().join(format!("nfua-searchd-budget-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        for i in 0..files {
            fs::write(dir.join(format!("sub/budget_file_{i:04}.txt")), "budgetword plain text").unwrap();
        }
        let cfg = SearchConfig {
            locations: vec![dir.to_string_lossy().into_owned()],
            content_skip_private: false,
            ..SearchConfig::default()
        };
        let excluder = Excluder::from_config(&cfg, &SearchPaths::resolve());
        (dir, cfg, excluder)
    }

    #[test]
    fn test_snapshot_counts_are_checked_against_file_size_and_budget() {
        let dir = std::env::temp_dir().join(format!("nfua-searchd-snapcheck-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // A forged header claiming 9M entries in a 20-byte file must be refused before any
        // reservation (it would otherwise reserve ~360 MB up front).
        let forged = dir.join("forged.db");
        let mut raw = INDEX_SNAP_MAGIC.to_vec();
        raw.extend_from_slice(&0u32.to_le_bytes());
        raw.extend_from_slice(&9_000_000u32.to_le_bytes());
        raw.extend_from_slice(&[0u8; 4]);
        fs::write(&forged, &raw).unwrap();
        assert!(SearchIndex::load_from_disk(&forged).is_none());

        // Same for a forged postings count after a valid (empty) entry table.
        let mut raw = INDEX_SNAP_MAGIC.to_vec();
        raw.extend_from_slice(&0u32.to_le_bytes());
        raw.extend_from_slice(&0u32.to_le_bytes());
        raw.extend_from_slice(&4_000_000u32.to_le_bytes());
        fs::write(&forged, &raw).unwrap();
        assert!(SearchIndex::load_from_disk(&forged).is_none());

        // A real snapshot loads, but not past an entry or byte budget smaller than itself.
        let (src, cfg, excluder) = budget_sandbox("snap", 40);
        let mut idx = SearchIndex::new();
        idx.full_build(&cfg, &excluder);
        let snap = dir.join("index.db");
        idx.save_to_disk(&snap).unwrap();
        let n = idx.live_entries;
        assert!(SearchIndex::load_from_disk(&snap).is_some());
        let tight = IndexLimits { bytes: usize::MAX, entries: n - 1 };
        assert!(SearchIndex::load_from_disk_within(&snap, tight).is_none());
        let tiny = IndexLimits { bytes: 1024, entries: MAX_TOTAL_ENTRIES };
        assert!(SearchIndex::load_from_disk_within(&snap, tiny).is_none());
        let fits = IndexLimits { bytes: 64 << 20, entries: n };
        let back = SearchIndex::load_from_disk_within(&snap, fits).expect("fits");
        assert_eq!(back.live_entries, n);
        assert_eq!(back.limits, fits);

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&src);
    }

    #[test]
    fn test_builds_and_live_inserts_stop_at_the_budget() {
        let (dir, cfg, excluder) = budget_sandbox("live", 200);

        // Byte budget stops the crawl and marks the index truncated.
        let mut small = SearchIndex::with_limits(IndexLimits { bytes: 4096, entries: MAX_TOTAL_ENTRIES });
        small.full_build(&cfg, &excluder);
        assert!(small.truncated);
        assert_eq!(small.budget_stop, Some(BudgetStop::Bytes));
        assert!(small.live_entries < 200, "entries={}", small.live_entries);

        // Bytes held elsewhere (an old copy) count against the same budget.
        let mut shared = SearchIndex::new();
        shared.set_reserved_bytes(usize::MAX / 2);
        shared.limits.bytes = usize::MAX / 2;
        shared.full_build(&cfg, &excluder);
        assert_eq!(shared.budget_stop, Some(BudgetStop::Bytes));
        assert!(shared.live_entries <= 1);

        // Unbounded build sees everything.
        let mut idx = SearchIndex::new();
        idx.full_build(&cfg, &excluder);
        assert!(!idx.truncated);
        assert!(idx.live_entries >= 202);

        // At the entry ceiling a live insert is refused (and reported), the index unchanged.
        idx.limits.entries = idx.entries.len();
        let late = dir.join("sub/latebudgetnote.txt");
        fs::write(&late, "x").unwrap();
        let before = idx.live_entries;
        let _ = idx.upsert_path(&late, &cfg, &excluder);
        assert!(idx.truncated);
        assert_eq!(idx.live_entries, before);
        assert!(idx.prefix_name_candidates("latebudgetnote", 5).is_empty());
        assert_eq!(idx.room().entries, 0);
        // A whole new folder is refused too, without walking it.
        let newdir = dir.join("sub/new_folder");
        fs::create_dir_all(&newdir).unwrap();
        fs::write(newdir.join("innerbudget.txt"), "y").unwrap();
        let _ = idx.upsert_path(&newdir, &cfg, &excluder);
        assert!(idx.prefix_name_candidates("innerbudget", 5).is_empty());

        // With room again the same insert goes through.
        idx.limits.entries = MAX_TOTAL_ENTRIES;
        let _ = idx.upsert_path(&late, &cfg, &excluder);
        assert!(!idx.prefix_name_candidates("latebudgetnote", 5).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_prepared_walk_is_bounded_by_room_and_skips_blocked_mounts() {
        let (dir, cfg, excluder) = budget_sandbox("walk", 50);
        let root = dir.to_string_lossy().into_owned();
        let dev = fs::symlink_metadata(&dir).unwrap().dev();

        let all = walk_prepared_subtree(&dir, 0, false, &root, dev, true, &cfg, &excluder, Room::UNBOUNDED);
        assert!(!all.truncated);
        assert_eq!(all.nodes.len(), 51);

        let capped = walk_prepared_subtree(
            &dir, 0, false, &root, dev, true, &cfg, &excluder,
            Room { entries: 10, bytes: usize::MAX },
        );
        assert!(capped.truncated);
        assert_eq!(capped.nodes.len(), 10);

        let by_bytes = walk_prepared_subtree(
            &dir, 0, false, &root, dev, true, &cfg, &excluder,
            Room { entries: usize::MAX, bytes: 600 },
        );
        assert!(by_bytes.truncated);
        assert!(by_bytes.nodes.len() < 10);

        // A folder that is the mount point of a network share is never `lstat()`ed or walked,
        // in the full crawl and in live inserts alike.
        let share = dir.join("share");
        fs::create_dir_all(&share).unwrap();
        fs::write(share.join("ontheshare.txt"), "z").unwrap();
        let blocked = excluder.clone().with_blocked_mounts([share.clone()].into_iter().collect());
        let mut idx = SearchIndex::new();
        idx.full_build(&cfg, &blocked);
        assert!(idx.lookup_path(&share.to_string_lossy()).is_none());
        assert!(idx.prefix_name_candidates("ontheshare", 5).is_empty());
        assert!(idx.upsert_path(&share, &cfg, &blocked).is_none());
        assert!(idx.lookup_path(&share.to_string_lossy()).is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_throttle_hard_pause_follows_the_shared_manual_flag() {
        let dir = std::env::temp_dir().join(format!("nfua-searchd-hardpause-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let flag = Arc::new(AtomicBool::new(false));
        let mut thr = SysThrottle::with_sysroot(dir.clone(), 4.0).with_manual_flag(Arc::clone(&flag));
        let _ = thr.sample_delay();
        assert!(!thr.hard_paused());
        flag.store(true, Ordering::SeqCst);
        assert!(thr.hard_paused());
        // A stop request ends the wait at once.
        let stop = AtomicBool::new(true);
        let t0 = Instant::now();
        thr.wait_while_paused(Some(&stop));
        assert!(t0.elapsed() < Duration::from_millis(500));
        flag.store(false, Ordering::SeqCst);
        assert!(!thr.hard_paused());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_full_build_and_incremental_upsert_remove() {
        let dir = std::env::temp_dir().join(format!("nfua-rust-lab-idx-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("hello.txt"), "secretive quantum mechanics notes").unwrap();
        fs::write(dir.join("sub/Привіт_світ.md"), "Український текст").unwrap();
        fs::write(dir.join("ignored.tmp"), "temp").unwrap();

        let cfg = SearchConfig {
            locations: vec![dir.to_string_lossy().into_owned()],
            content_skip_private: false,
            ..SearchConfig::default()
        };
        let spaths = SearchPaths::resolve();
        let excluder = Excluder::from_config(&cfg, &spaths);

        let mut idx = SearchIndex::new();
        idx.full_build(&cfg, &excluder);
        assert!(idx.live_entries >= 4); // root + sub + hello.txt + Привіт_світ.md
        assert!(!idx.prefix_name_candidates("привіт", 10).is_empty());
        assert!(!idx.prefix_content_candidates("quantum", 10).is_empty());
        assert!(idx.prefix_name_candidates("ignored", 10).is_empty());

        // Incremental upsert
        let new_f = dir.join("sub/fresh_note.txt");
        fs::write(&new_f, "hyperdrive").unwrap();
        idx.upsert_path(&new_f, &cfg, &excluder);
        assert!(!idx.prefix_name_candidates("fresh", 10).is_empty());
        assert!(!idx.prefix_content_candidates("hyperdrive", 10).is_empty());

        // Incremental remove
        let _ = fs::remove_file(&new_f);
        idx.remove_path(&new_f);
        assert!(idx.prefix_name_candidates("fresh", 10).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_resilience_symlink_loop_eacces_non_utf8_and_markers() {
        let dir =
            std::env::temp_dir().join(format!("nfua-rust-lab-resilience-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("loop_dir")).unwrap();
        fs::create_dir_all(dir.join("locked_dir")).unwrap();
        fs::create_dir_all(dir.join("marked_dir")).unwrap();
        fs::create_dir_all(dir.join("target")).unwrap();
        fs::create_dir_all(dir.join("wine_pfx/drive_c")).unwrap();

        // Symlink loop pointing back to parent
        let _ = symlink(&dir, dir.join("loop_dir/back_to_root"));
        // Unreadable directory (EACCES)
        fs::write(dir.join("locked_dir/hidden_inside.txt"), "secret").unwrap();
        let _ = fs::set_permissions(dir.join("locked_dir"), fs::Permissions::from_mode(0o000));
        // CACHEDIR.TAG marker
        fs::write(dir.join("marked_dir/CACHEDIR.TAG"), "Signature").unwrap();
        fs::write(dir.join("marked_dir/should_skip.txt"), "skip").unwrap();
        // target/ excluded by default
        fs::write(dir.join("target/build_artifact.txt"), "skip").unwrap();
        // Wine prefix excluded
        fs::write(dir.join("wine_pfx/system.reg"), "reg").unwrap();
        fs::write(dir.join("wine_pfx/drive_c/game.exe"), "bin").unwrap();
        // Non-UTF-8 filename alongside valid sibling
        let bad_name = OsStr::from_bytes(b"bad_\xff\xfe_file.txt");
        let _ = fs::write(dir.join(bad_name), "invalid utf8 name");
        fs::write(dir.join("valid_sibling.txt"), "survives gracefully").unwrap();
        // Private key block content must be marked secret and NOT indexed
        fs::write(
            dir.join("pem_disguised.txt"),
            "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjE=\n",
        )
        .unwrap();

        let cfg = SearchConfig {
            locations: vec![dir.to_string_lossy().into_owned()],
            content_skip_private: false,
            ..SearchConfig::default()
        };
        let spaths = SearchPaths::resolve();
        let excluder = Excluder::from_config(&cfg, &spaths);

        let mut idx = SearchIndex::new();
        idx.full_build(&cfg, &excluder);

        assert!(!idx.prefix_name_candidates("valid", 10).is_empty());
        assert!(idx.prefix_name_candidates("should_skip", 10).is_empty());
        assert!(idx.prefix_name_candidates("build_artifact", 10).is_empty());
        assert!(idx.prefix_name_candidates("game", 10).is_empty());
        assert!(idx.prefix_content_candidates("b3blbn", 10).is_empty());
        assert!(idx.secret_files >= 1);

        // Restore permissions so cleanup succeeds
        let _ = fs::set_permissions(dir.join("locked_dir"), fs::Permissions::from_mode(0o755));
        let _ = fs::remove_dir_all(&dir);
    }

    fn make_minimal_stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        // Minimal valid ZIP (method 0 = stored) with local headers + central directory + EOCD.
        let mut buf = Vec::new();
        let mut central = Vec::new();
        for &(name, data) in entries {
            let offset = buf.len() as u32;
            let nb = name.as_bytes();
            let sz = data.len() as u32;
            // Local file header
            buf.extend_from_slice(b"PK\x03\x04");
            buf.extend_from_slice(&20u16.to_le_bytes()); // version needed
            buf.extend_from_slice(&0u16.to_le_bytes()); // flags
            buf.extend_from_slice(&0u16.to_le_bytes()); // method=stored
            buf.extend_from_slice(&0u16.to_le_bytes()); // mod time
            buf.extend_from_slice(&0u16.to_le_bytes()); // mod date
            buf.extend_from_slice(&0u32.to_le_bytes()); // crc32 (0 accepted by fallback/unzip -p? let's compute real crc32!)
            let crc = crc32_ieee(data);
            let crc_pos = buf.len() - 4;
            buf[crc_pos..crc_pos + 4].copy_from_slice(&crc.to_le_bytes());
            buf.extend_from_slice(&sz.to_le_bytes());
            buf.extend_from_slice(&sz.to_le_bytes());
            buf.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes()); // extra len
            buf.extend_from_slice(nb);
            buf.extend_from_slice(data);

            // Central directory header
            central.extend_from_slice(b"PK\x01\x02");
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&sz.to_le_bytes());
            central.extend_from_slice(&sz.to_le_bytes());
            central.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(nb);
        }
        let cd_off = buf.len() as u32;
        let cd_sz = central.len() as u32;
        buf.extend_from_slice(&central);
        // End of central directory
        buf.extend_from_slice(b"PK\x05\x06");
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        buf.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        buf.extend_from_slice(&cd_sz.to_le_bytes());
        buf.extend_from_slice(&cd_off.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf
    }

    fn crc32_ieee(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    #[test]
    fn test_rich_extractors_rtf_zip_office_odf_epub_and_pdf() {
        let dir = std::env::temp_dir().join(format!("nfua-rust-lab-rich-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // 1. RTF with fonttbl skip, control words, and unicode escape
        let rtf_raw = br"{\rtf1\ansi{\fonttbl\f0 Arial;}{\colortbl;\red0\green0\blue0;}Hello \b astrophysical\b0\par second\tab paragraph \u1055?}";
        fs::write(dir.join("notes.rtf"), rtf_raw).unwrap();
        let rtf_text = extract_rtf(rtf_raw);
        assert!(rtf_text.contains("astrophysical"));
        assert!(!rtf_text.contains("Arial"));
        assert!(rtf_text.contains("second paragraph"));

        // 2. DOCX (OOXML)
        let docx = make_minimal_stored_zip(&[(
            "word/document.xml",
            b"<w:document><w:body><w:p><w:r><w:t>Quaternion calibration guide</w:t></w:r></w:p></w:body></w:document>",
        )]);
        fs::write(dir.join("manual.docx"), docx).unwrap();

        // 3. ODT (OpenDocument)
        let odt = make_minimal_stored_zip(&[(
            "content.xml",
            b"<office:text><text:p>Supernova telemetry report</text:p></office:text>",
        )]);
        fs::write(dir.join("report.odt"), odt).unwrap();

        // 4. EPUB
        let epub = make_minimal_stored_zip(&[(
            "OEBPS/ch1.xhtml",
            b"<html><body><h1>Exobiology Primer</h1><p>Tardigrade survival</p></body></html>",
        )]);
        fs::write(dir.join("book.epub"), epub).unwrap();

        // 5. XLSX
        let xlsx = make_minimal_stored_zip(&[(
            "xl/sharedStrings.xml",
            b"<sst><si><t>QuarterlyRevenueForecast</t></si></sst>",
        )]);
        fs::write(dir.join("budget.xlsx"), xlsx).unwrap();

        let cfg = SearchConfig {
            locations: vec![dir.to_string_lossy().into_owned()],
            content_skip_private: false,
            ..SearchConfig::default()
        };
        let spaths = SearchPaths::resolve();
        let excluder = Excluder::from_config(&cfg, &spaths);

        let mut idx = SearchIndex::new();
        idx.full_build(&cfg, &excluder);

        assert!(!idx.prefix_content_candidates("astrophysical", 10).is_empty());
        assert!(!idx.prefix_content_candidates("quaternion", 10).is_empty());
        assert!(!idx.prefix_content_candidates("supernova", 10).is_empty());
        assert!(!idx.prefix_content_candidates("tardigrade", 10).is_empty());
        assert!(!idx.prefix_content_candidates("quarterlyrevenueforecast", 10).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_persistent_snapshot_save_load_and_incremental_mtime_size_reuse() {
        let dir = std::env::temp_dir().join(format!("nfua-rust-lab-snap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("docs")).unwrap();
        fs::write(dir.join("docs/alpha.txt"), "cryogenic propulsion").unwrap();
        fs::write(dir.join("docs/beta.txt"), "orbital mechanics").unwrap();

        let snap_path = dir.join("index.db");
        let cfg = SearchConfig {
            locations: vec![dir.join("docs").to_string_lossy().into_owned()],
            content_skip_private: false,
            ..SearchConfig::default()
        };
        let spaths = SearchPaths::resolve();
        let excluder = Excluder::from_config(&cfg, &spaths);

        let mut idx1 = SearchIndex::new();
        idx1.full_build(&cfg, &excluder);
        assert_eq!(idx1.content_docs, 2);
        idx1.save_to_disk(&snap_path).unwrap();
        assert!(snap_path.is_file());

        // Reload and verify content postings survived round-trip
        let loaded = SearchIndex::load_from_disk(&snap_path).expect("load snapshot");
        assert_eq!(loaded.live_entries, idx1.live_entries);
        assert_eq!(loaded.content_docs, 2);
        assert!(!loaded.prefix_content_candidates("cryogenic", 10).is_empty());

        // Add one new file; alpha.txt and beta.txt keep identical (mtime, size) -> reused without re-extraction!
        fs::write(dir.join("docs/gamma.txt"), "antimatter containment").unwrap();
        let mut idx2 = SearchIndex::new();
        idx2.sync_from_snapshot(&loaded, &cfg, &excluder, None, None);
        assert_eq!(idx2.reused_content_files, 2);
        assert_eq!(idx2.content_docs, 3);
        assert!(!idx2.prefix_content_candidates("cryogenic", 10).is_empty());
        assert!(!idx2.prefix_content_candidates("orbital", 10).is_empty());
        assert!(!idx2.prefix_content_candidates("antimatter", 10).is_empty());

        // Corrupt snapshot returns None gracefully without panicking
        fs::write(&snap_path, b"BADMAGIC123").unwrap();
        assert!(SearchIndex::load_from_disk(&snap_path).is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_rescan_symlink_dir_does_not_escape_root_and_truncated_snapshots_never_panic() {
        let base = std::env::temp_dir().join(format!("nfua-searchd-rescan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("root");
        let outside = base.join("outside");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(root.join("sub/inside.txt"), "x").unwrap();
        fs::write(outside.join("escapedsecretfile.txt"), "x").unwrap();
        symlink(&outside, root.join("link")).unwrap();

        let cfg = SearchConfig {
            locations: vec![root.to_string_lossy().into_owned()],
            ..SearchConfig::default()
        };
        let spaths = SearchPaths::resolve();
        let excluder = Excluder::from_config(&cfg, &spaths);
        let mut idx = SearchIndex::new();
        idx.full_build(&cfg, &excluder);
        assert!(idx.lookup_path(&root.join("link").to_string_lossy()).is_some());
        assert!(idx.prefix_name_candidates("escapedsecretfile", 5).is_empty());

        // Rescanning the link (as a raw IPC path) re-walks its parent, never the link target.
        let dirs = idx.rescan_subtree(&root.join("link"), &cfg, &excluder).expect("in root");
        assert!(!dirs.iter().any(|d| d.starts_with(&outside)));
        assert!(idx.prefix_name_candidates("escapedsecretfile", 5).is_empty());
        assert!(idx.lookup_path(&root.join("sub/inside.txt").to_string_lossy()).is_some());
        // Outside every root: no targeted rescan.
        assert!(idx.rescan_subtree(&outside, &cfg, &excluder).is_none());
        // eid 0 is never a valid slot.
        idx.mark_dead(0);

        // Every truncated prefix of a valid snapshot loads as None or a sane index, never panics.
        let snap = base.join("index.db");
        idx.save_to_disk(&snap).unwrap();
        let full = fs::read(&snap).unwrap();
        let cut = base.join("cut.db");
        for n in 0..full.len() {
            fs::write(&cut, &full[..n]).unwrap();
            assert!(SearchIndex::load_from_disk(&cut).is_none(), "prefix {n} loaded");
        }
        // Hostile counts / parent ids are bounded and never loop.
        let mut evil = INDEX_SNAP_MAGIC.to_vec();
        evil.extend_from_slice(&0u32.to_le_bytes()); // no roots
        evil.extend_from_slice(&2u32.to_le_bytes()); // two entries forming a parent cycle
        for parent in [2u32, 1u32] {
            evil.extend_from_slice(&parent.to_le_bytes());
            evil.extend_from_slice(&0u16.to_le_bytes());
            evil.extend_from_slice(&[F_DIR, K_FOLDER, C_NONE]);
            evil.extend_from_slice(&0u64.to_le_bytes());
            evil.extend_from_slice(&0i64.to_le_bytes());
            evil.extend_from_slice(&1u32.to_le_bytes());
            evil.push(b'a');
        }
        evil.extend_from_slice(&u32::MAX.to_le_bytes()); // absurd posting count
        fs::write(&cut, &evil).unwrap();
        assert!(SearchIndex::load_from_disk(&cut).is_none());
        evil.truncate(evil.len() - 4);
        evil.extend_from_slice(&0u32.to_le_bytes());
        fs::write(&cut, &evil).unwrap();
        let loaded = SearchIndex::load_from_disk(&cut).expect("structurally valid");
        assert!(loaded.entry_path(1).is_none());
        let _ = ReuseCache::from_index(&loaded);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_sys_throttle_loadavg_and_battery_backoff() {
        let dir = std::env::temp_dir().join(format!("nfua-rust-lab-thr-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("proc")).unwrap();
        fs::create_dir_all(dir.join("sys/class/power_supply/BAT0")).unwrap();
        fs::create_dir_all(dir.join("sys/class/power_supply/AC")).unwrap();

        // Low load + AC online -> zero backoff
        fs::write(dir.join("proc/loadavg"), "0.25 0.20 0.15 1/200 1234\n").unwrap();
        fs::write(dir.join("sys/class/power_supply/AC/type"), "Mains\n").unwrap();
        fs::write(dir.join("sys/class/power_supply/AC/online"), "1\n").unwrap();
        fs::write(dir.join("sys/class/power_supply/BAT0/type"), "Battery\n").unwrap();
        fs::write(dir.join("sys/class/power_supply/BAT0/status"), "Full\n").unwrap();
        let mut t1 = SysThrottle::with_sysroot(dir.clone(), 4.0);
        assert_eq!(t1.sample_delay(), Duration::ZERO);
        assert!(!t1.on_battery);
        assert!(!t1.high_load);

        // Battery discharging + low load -> gentle battery backoff (20ms)
        fs::write(dir.join("sys/class/power_supply/AC/online"), "0\n").unwrap();
        fs::write(dir.join("sys/class/power_supply/BAT0/status"), "Discharging\n").unwrap();
        let mut t2 = SysThrottle::with_sysroot(dir.clone(), 4.0);
        assert_eq!(t2.sample_delay(), Duration::from_millis(20));
        assert!(t2.on_battery);
        assert!(!t2.high_load);

        // High load + battery discharging -> stronger backoff (100ms)
        fs::write(dir.join("proc/loadavg"), "5.50 4.20 3.10 4/300 1234\n").unwrap();
        let mut t3 = SysThrottle::with_sysroot(dir.clone(), 4.0);
        assert_eq!(t3.sample_delay(), Duration::from_millis(100));
        assert!(t3.on_battery);
        assert!(t3.high_load);

        // Fullscreen / Game Mode sched.json & state.json yielding (with symlink refusal + sched.json precedence)
        let gm_dir = dir.join("run/nfua/gamemode");
        fs::create_dir_all(&gm_dir).unwrap();
        fs::write(dir.join("proc/loadavg"), "0.10 0.10 0.10 1/100 1\n").unwrap();
        fs::write(dir.join("sys/class/power_supply/AC/online"), "1\n").unwrap();
        fs::write(dir.join("sys/class/power_supply/BAT0/status"), "Full\n").unwrap();

        fs::write(gm_dir.join("state.json"), r#"{"on": true}"#).unwrap();
        let mut t_fs = SysThrottle::with_sysroot(dir.clone(), 4.0);
        assert_eq!(t_fs.sample_delay(), Duration::from_millis(250));
        assert_eq!(t_fs.auto_pause_reason, "fullscreen");
        assert!(t_fs.fullscreen_active);

        // sched.json with on:false wins over stale state.json on:true
        fs::write(gm_dir.join("sched.json"), r#"{"on": false}"#).unwrap();
        t_fs.reset_poll_timer();
        assert_eq!(t_fs.sample_delay(), Duration::ZERO);
        assert_eq!(t_fs.auto_pause_reason, "");

        // Symlinked sched.json is rejected safely
        let decoy = dir.join("decoy.json");
        fs::write(&decoy, r#"{"on": true}"#).unwrap();
        fs::remove_file(gm_dir.join("sched.json")).unwrap();
        std::os::unix::fs::symlink(&decoy, gm_dir.join("sched.json")).unwrap();
        assert!(!SysThrottle::read_gamemode_active(&dir.join("run")));
        fs::remove_file(gm_dir.join("sched.json")).unwrap();
        fs::remove_file(gm_dir.join("state.json")).unwrap();

        // /proc/stat CPU busy-percent thresholding
        fs::write(dir.join("proc/stat"), "cpu  100 0 50 850 0 0 0 0 0 0\n").unwrap();
        let mut t_cpu = SysThrottle::with_sysroot(dir.clone(), 4.0);
        t_cpu.set_pause_policy(false, 60);
        assert_eq!(t_cpu.sample_delay(), Duration::ZERO); // first sample seeds baseline
        // Next delta: +70 busy, +30 idle => 70% busy >= 60% threshold
        fs::write(dir.join("proc/stat"), "cpu  150 0 70 880 0 0 0 0 0 0\n").unwrap();
        t_cpu.reset_poll_timer();
        assert_eq!(t_cpu.sample_delay(), Duration::from_millis(250));
        assert_eq!(t_cpu.cpu_percent, 70);
        assert_eq!(t_cpu.auto_pause_reason, "cpu");

        // Setting cpu_percent = 0 disables CPU threshold auto-pause
        t_cpu.set_pause_policy(false, 0);
        assert_eq!(t_cpu.auto_pause_reason, "");
        assert_eq!(t_cpu.sample_delay(), Duration::ZERO);

        let _ = fs::remove_dir_all(&dir);
    }
    /// Heap bytes currently in use by this process (glibc), for the diagnostic print only.
    fn malloc_in_use() -> usize {
        #[cfg(target_env = "gnu")]
        // SAFETY: `mallinfo2` has no preconditions.
        unsafe {
            let mi = libc::mallinfo2();
            mi.uordblks + mi.hblkhd
        }
        #[cfg(not(target_env = "gnu"))]
        0
    }

    /// Build a crawl-shaped synthetic index (~10 % folders, camera / document / hash-like /
    /// versioned names, plus content tokens for every 4th file) entirely in memory.
    fn synthetic_index(n: u32) -> SearchIndex {
        let mut idx = SearchIndex::new();
        idx.roots.push(RootRecord {
            path: "/home/user".into(),
            eid: 0,
            dev: 1,
            fstype: "ext4".into(),
            network: false,
            state: "complete",
            online: true,
            content: true,
            last_full: 0.0,
            last_quick: 0.0,
            scan_s: 0.0,
        });
        let mk = |parent: u32, flags: u8| Entry {
            parent,
            name_off: 0,
            name_len: 0,
            first_child: 0,
            next_sibling: 0,
            root_idx: 0,
            flags,
            kind: 0,
            cstate: C_NONE,
            alive: true,
            size: 1234,
            mtime: 1_700_000_000,
        };
        idx.begin_bulk();
        let root = idx.add_entry(mk(0, F_DIR), "user", false);
        idx.roots[0].eid = root;
        let mut dirs = vec![root];
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let words = [
            "report", "holiday", "invoice", "photo", "backup", "notes", "project", "draft",
            "final", "music", "video", "readme", "config", "module", "index", "test", "data",
            "shader", "texture", "level",
        ];
        let exts = ["jpg", "png", "txt", "md", "rs", "pdf", "docx", "mp3", "mkv", "json", "py", "js"];
        for i in 1..n {
            let r = rnd();
            let parent = dirs[(r as usize >> 8) % dirs.len()];
            let is_dir = r % 10 == 0;
            let name = match r % 4 {
                0 => format!("IMG_{}_{:06}.jpg", 20_200_000 + (r >> 20) % 100_000, i),
                1 => format!(
                    "{}_{}{}.{}",
                    words[(r >> 3) as usize % 20],
                    words[(r >> 9) as usize % 20],
                    i % 97,
                    exts[(r >> 15) as usize % 12]
                ),
                2 => format!("{:016x}", rnd()),
                _ => format!("{}-{}-v{}", words[(r >> 5) as usize % 20], i, r % 9),
            };
            let eid = idx.add_entry(mk(parent, if is_dir { F_DIR } else { 0 }), &name, true);
            if is_dir {
                dirs.push(eid);
            } else if i % 4 == 0 {
                for k in 0..12u64 {
                    let w = format!("{}{}", words[((r >> k) as usize + k as usize) % 20], k % 5);
                    idx.push_content_posting(&w, eid);
                }
                idx.entries[(eid - 1) as usize].cstate = C_DONE;
                idx.content_docs += 1;
            }
        }
        idx.finish_bulk();
        idx.shrink_to_fit();
        idx
    }

    #[test]
    fn test_memory_footprint_and_query_speed_on_50k_synthetic_entries() {
        const N: u32 = 50_000;
        let heap_before = malloc_in_use();
        let mut idx = synthetic_index(N);
        trim_heap();
        let heap_after = malloc_in_use();
        let n = idx.entries.len();
        assert_eq!(n, N as usize);
        assert_eq!(std::mem::size_of::<Entry>(), 40);

        let per_entry = idx.heap_bytes() as f64 / n as f64;
        eprintln!(
            "searchd memory: {} entries, {} name tokens, {} content tokens, {:.1} B/entry \
             (structures), {:.1} B/entry (malloc delta, noisy under parallel tests)",
            n,
            idx.name_postings.len(),
            idx.content_postings.len(),
            per_entry,
            heap_after.saturating_sub(heap_before) as f64 / n as f64
        );
        assert!(per_entry < 100.0, "index uses {per_entry:.1} bytes/entry (limit 100)");

        // Accuracy: every candidate really carries the token; paths rebuild from the parent chain.
        let probe = |idx: &SearchIndex, tok: &str| -> Vec<u32> {
            let c = idx.prefix_name_candidates(tok, 100_000);
            for &eid in &c {
                let e = idx.get(eid).unwrap();
                let toks = name_tokens(idx.entry_name(e));
                assert!(toks.iter().any(|t| t.starts_with(tok)), "{tok} -> {}", idx.entry_name(e));
            }
            c
        };
        let holiday = probe(&idx, "holiday");
        assert!(holiday.len() > 1000);
        let brute = (1..=n as u32)
            .filter(|&eid| {
                let e = idx.get(eid).unwrap();
                e.parent != 0
                    && name_tokens(idx.entry_name(e)).iter().any(|t| t.starts_with("holiday"))
            })
            .count();
        assert_eq!(holiday.len(), brute, "prefix index must find every match");
        let (path, dir) = idx.entry_path_and_dir(holiday[0]).unwrap();
        assert!(path.starts_with("/home/user/") && path.starts_with(&dir));
        assert_eq!(idx.lookup_path(&path).map(|(e, _)| e), Some(holiday[0]));
        assert!(!idx.prefix_content_candidates("report", 50).is_empty());

        // Latency: rarest-word seeding + capped candidate pulls stay in the low-ms range.
        let queries = ["holiday", "img", "inv", "readme", "shad", "fin", "2020", "zzz", "dat", "tex"];
        let t0 = Instant::now();
        let mut hits = 0usize;
        for _ in 0..20 {
            for q in &queries {
                let _ = idx.name_prefix_freq_hint(q);
                hits += idx.prefix_name_candidates(q, 400).len();
                hits += idx.prefix_content_candidates(q, 200).len();
            }
        }
        let per_query_ms = t0.elapsed().as_secs_f64() * 1000.0 / (20 * queries.len()) as f64;
        eprintln!("searchd query: {per_query_ms:.3} ms/query ({hits} candidates)");
        assert!(per_query_ms < 20.0, "query took {per_query_ms:.3} ms");

        // Live updates land in the delta, are immediately searchable, and compact cleanly.
        let parent = idx.roots[0].eid;
        let mut entry = idx.entries[(holiday[0] - 1) as usize];
        entry.parent = parent;
        entry.cstate = C_NONE;
        let fresh = idx.add_entry(entry, "Zebracorn_Holiday.txt", true);
        assert!(idx.prefix_name_candidates("zebracorn", 10).contains(&fresh));
        assert_eq!(idx.children_of(parent).last().copied(), Some(fresh));
        idx.mark_dead(holiday[1]);
        let before = idx.prefix_name_candidates("holiday", 100_000).len();
        idx.name_postings.compact(|eid| idx.entries[(eid - 1) as usize].alive);
        assert_eq!(idx.prefix_name_candidates("holiday", 100_000).len(), before);
        assert!(idx.prefix_name_candidates("zebracorn", 10).contains(&fresh));
    }

    #[test]
    fn test_snapshot_roundtrip_keeps_compact_index_identical() {
        let idx = synthetic_index(20_000);
        let dir = std::env::temp_dir().join(format!("nfua-rust-lab-idx-rt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let db = dir.join("index.db");
        idx.save_to_disk(&db).unwrap();
        let back = SearchIndex::load_from_disk(&db).unwrap();
        assert_eq!(back.live_entries, idx.live_entries);
        assert_eq!(back.content_docs, idx.content_docs);
        assert_eq!(back.name_postings.len(), idx.name_postings.len());
        assert_eq!(back.content_postings.len(), idx.content_postings.len());
        for q in ["holiday", "img", "report", "fin"] {
            assert_eq!(back.prefix_name_candidates(q, 5000), idx.prefix_name_candidates(q, 5000));
            assert_eq!(
                back.prefix_content_candidates(q, 5000),
                idx.prefix_content_candidates(q, 5000)
            );
        }
        for eid in [2u32, 777, 19_999] {
            assert_eq!(back.entry_path(eid), idx.entry_path(eid));
            assert_eq!(back.children_of(eid), idx.children_of(eid));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_dynamic_upsert_honors_nosearch_cachedir_tag_and_depth_limit() {
        let dir = std::env::temp_dir().join(format!(
            "nfua-searchd-dyn-limits-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let cfg = SearchConfig {
            locations: vec![dir.to_string_lossy().into_owned()],
            content_skip_private: false,
            ..SearchConfig::default()
        };
        let spaths = SearchPaths::resolve();
        let excluder = Excluder::from_config(&cfg, &spaths);

        let mut idx = SearchIndex::new();
        idx.full_build(&cfg, &excluder);

        // Dynamically added folder containing .nosearch must NOT index its children.
        let ns_dir = dir.join("dyn_nosearch");
        fs::create_dir_all(ns_dir.join("nested")).unwrap();
        fs::write(ns_dir.join(".nosearch"), "").unwrap();
        fs::write(ns_dir.join("secret_nosearch_token.txt"), "x").unwrap();
        fs::write(ns_dir.join("nested/deep_nosearch_token.txt"), "x").unwrap();
        assert!(idx.upsert_path(&ns_dir, &cfg, &excluder).is_none());
        assert!(idx.prefix_name_candidates("secret_nosearch_token", 5).is_empty());
        assert!(idx.prefix_name_candidates("deep_nosearch_token", 5).is_empty());

        // Dynamically added folder containing CACHEDIR.TAG must NOT index its children.
        let cd_dir = dir.join("dyn_cachedir");
        fs::create_dir_all(&cd_dir).unwrap();
        fs::write(cd_dir.join("CACHEDIR.TAG"), "Signature").unwrap();
        fs::write(cd_dir.join("should_skip_cachedir_dyn.txt"), "x").unwrap();
        assert!(idx.upsert_path(&cd_dir, &cfg, &excluder).is_none());
        assert!(idx.prefix_name_candidates("should_skip_cachedir_dyn", 5).is_empty());

        // Dynamic subtree walk must stop at MAX_WALK_DEPTH.
        let deep_base = dir.join("dyn_deep");
        let mut cur = deep_base.clone();
        for d in 0..(MAX_WALK_DEPTH + 10) {
            cur = cur.join(format!("lvl_{d}"));
        }
        fs::create_dir_all(&cur).unwrap();
        fs::write(cur.join("beyond_depth_cap_file.txt"), "x").unwrap();
        let _ = idx.upsert_path(&deep_base, &cfg, &excluder);
        assert!(idx.prefix_name_candidates("beyond_depth_cap_file", 5).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_flat_folder_over_50k_skips_content_and_caps_runaway() {
        let dir = std::env::temp_dir().join(format!(
            "nfua-searchd-flat-cap-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let small = dir.join("small");
        let huge = dir.join("huge");
        fs::create_dir_all(&small).unwrap();
        fs::create_dir_all(&huge).unwrap();

        fs::write(small.join("normal_doc.txt"), "uniquecontentsmallword").unwrap();
        for i in 0..=MAX_FLAT_FOLDER_CONTENT_FILES {
            let p = huge.join(format!("dump_{i:05}.txt"));
            if i == 0 {
                fs::write(&p, "uniquecontenthugeword").unwrap();
            } else {
                File::create(&p).unwrap();
            }
        }
        File::create(huge.join("uniquehugeflatfile.txt")).unwrap();

        let cfg = SearchConfig {
            locations: vec![dir.to_string_lossy().into_owned()],
            content_skip_private: false,
            ..SearchConfig::default()
        };
        let spaths = SearchPaths::resolve();
        let excluder = Excluder::from_config(&cfg, &spaths);

        let full_bounded = read_dir_bounded(
            &huge,
            &cfg,
            MAX_FLAT_FOLDER_CONTENT_FILES,
            MAX_FLAT_FOLDER_ENTRIES,
        )
        .unwrap();
        assert!(!full_bounded.marked);
        assert!(full_bounded.skip_content);
        assert_eq!(full_bounded.entries.len(), MAX_FLAT_FOLDER_CONTENT_FILES + 2);

        let capped = read_dir_bounded(&huge, &cfg, 50, 100).unwrap();
        assert!(capped.marked);
        assert!(capped.skip_content);
        assert!(capped.entries.is_empty());

        let mut idx = SearchIndex::new();
        idx.full_build(&cfg, &excluder);

        // Normal small folder gets full content indexed; mid-large flat folder (>2.5k, <=15k)
        // keeps filenames searchable while skipping full-content indexing (and dynamic upserts inherit it).
        assert!(!idx.prefix_content_candidates("uniquecontentsmallword", 5).is_empty());
        assert!(idx.prefix_content_candidates("uniquecontenthugeword", 5).is_empty());
        assert!(!idx.prefix_name_candidates("uniquehugeflatfile", 5).is_empty());

        let late = huge.join("lateupsertflatfile.txt");
        fs::write(&late, "uniquecontentlatehugeword").unwrap();
        let _ = idx.upsert_path(&late, &cfg, &excluder);
        assert!(!idx.prefix_name_candidates("lateupsertflatfile", 5).is_empty());
        assert!(idx.prefix_content_candidates("uniquecontentlatehugeword", 5).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_runaway_bomb_global_cap_and_stop_flag_abort() {
        let dir = std::env::temp_dir().join(format!(
            "nfua-searchd-bomb-guard-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let bomb = dir.join("nested_bomb");
        for sub in 0..8 {
            let sd = bomb.join(format!("s{sub}"));
            fs::create_dir_all(&sd).unwrap();
            for f in 0..20 {
                File::create(sd.join(format!("item_{sub}_{f}.txt"))).unwrap();
            }
        }
        let cfg = SearchConfig {
            locations: vec![dir.to_string_lossy().into_owned()],
            content_enabled: false,
            ..SearchConfig::default()
        };
        let spaths = SearchPaths::resolve();
        let excluder = Excluder::from_config(&cfg, &spaths);

        // 1. Global entry cap stops nested directory bombs cleanly.
        let mut idx = SearchIndex::new();
        idx.build_internal(&cfg, &excluder, None, None, None, 40);
        assert!(idx.entries.len() <= 40, "entries={} exceeded cap", idx.entries.len());
        assert!(idx.entries.len() >= 10);

        // 2. Pre-set STOP_FLAG aborts immediately with zero entries walked.
        let stop = AtomicBool::new(true);
        let mut idx_aborted = SearchIndex::new();
        idx_aborted.build_internal(&cfg, &excluder, None, None, Some(&stop), MAX_TOTAL_ENTRIES);
        assert_eq!(idx_aborted.entries.len(), 0);

        let _ = fs::remove_dir_all(&dir);
    }
}
