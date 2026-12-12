//! `nfua-recorder-rs`: Ultra-clean, 1-button Pure-Rust Voice Recorder for NFUA OS.
//!
//! Features:
//! - Compact 1-button X11 MIT-SHM UI (`360 x 230` logical px, crisp at 100% & 200% HiDPI)
//! - Code C soft Dark & Light theming via `ModernTokens` + WCAG contrast guards
//! - 1-click Start and 1-click Stop & Save (atomic 48 kHz 16-bit mono RIFF/WAVE PCM)
//! - Real-time RMS audio level meter with peak hold and zero CPU waste while idle
//! - Instant post-save `Play` (`paplay`/`pw-play`/`aplay`) and `Open` (`nfua-explorer --select`)
//! - Persistent save folder (`~/.config/nfua/recorder/config.json`) with async folder picker

use std::env;
use std::ffi::CString;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use nfua_common_rs::config;
use nfua_common_rs::i18n;
use nfua_common_rs::icon_loader::IconPixmap;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::lockwatch;
use nfua_common_rs::modern_ui::{
    fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::paths;
use nfua_common_rs::shm_surface::{
    detect_scale_strict, PhysicalKeys, ShmSurface, XK_ESCAPE, XK_RETURN, XK_SPACE,
};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeTarget};
use nfua_common_rs::window_geom;
use nfua_common_rs::window_icon;
use nfua_common_rs::x11::{self, Rect};
use nfua_common_rs::xcursor::{CursorKind, CursorManager};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, EventMask, KeyButMask, PropMode, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

pub const APP_NAME: &str = "nfua-recorder";
pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u16 = 1;
pub const BITS_PER_SAMPLE: u16 = 16;
/// Maximum PCM byte length fitting inside a 32-bit RIFF/WAVE header (`36 + data_len <= u32::MAX`,
/// even-aligned for 16-bit mono samples).
pub const MAX_WAV_DATA_BYTES: u32 = (u32::MAX - 36) & !1;

const CHUNK_SAMPLES: usize = 960; // 20 ms at 48 kHz -> smooth 50 Hz level updates
const CHUNK_BYTES: usize = CHUNK_SAMPLES * 2;
const DEFAULT_W: f32 = 360.0;
const DEFAULT_H: f32 = 230.0;
const MIN_W: f32 = 320.0;
const MIN_H: f32 = 216.0;
/// How long a capture child gets to exit after SIGTERM before it is SIGKILLed.
const STOP_GRACE: Duration = Duration::from_millis(1500);
const RECORD_CRIMSON: (u8, u8, u8) = (0xe1, 0x1d, 0x48);

const XK_KP_ENTER: u32 = 0xff8d;
const XK_Q_LOWER: u32 = 0x0071;
const XK_Q_UPPER: u32 = 0x0051;

/// Shown when the recorder child produced no samples (no audio server or no microphone).
pub const NO_AUDIO_MSG: &str = "No audio — check the microphone and the sound server";

static STOP: AtomicBool = AtomicBool::new(false);
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

/// Minimum free disk space required before and during recording (1 GiB).
pub const MIN_FREE_DISK_BYTES: u64 = 1024 * 1024 * 1024;

fn install_signals() {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_signal as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = libc::SA_RESTART;
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
    }
}

fn free_disk_bytes(dir: &Path) -> Option<u64> {
    let mut probe = dir;
    while !probe.exists() {
        probe = probe.parent()?;
    }
    let c_path = CString::new(probe.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut st) };
    if rc != 0 {
        return None;
    }
    let frag = if st.f_frsize > 0 { st.f_frsize } else { st.f_bsize };
    Some((st.f_bavail as u64).saturating_mul(frag as u64))
}

fn check_free_space_bytes(dir: &Path, min_bytes: u64) -> Result<(), String> {
    let Some(free) = free_disk_bytes(dir) else {
        return Ok(());
    };
    if free < min_bytes {
        let free_mb = free / (1024 * 1024);
        let need_gb = min_bytes.div_ceil(MIN_FREE_DISK_BYTES);
        return Err(format!(
            "Not enough free disk space ({free_mb} MiB available; at least {need_gb} GiB required)"
        ));
    }
    Ok(())
}

fn attach_pdeathsig(cmd: &mut Command) {
    let parent_pid = std::process::id() as libc::pid_t;
    // SAFETY: prctl(PR_SET_PDEATHSIG, SIGTERM) and getppid() are async-signal-safe in the forked child.
    unsafe {
        cmd.pre_exec(move || {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            if libc::getppid() != parent_pid {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}

// ---------------------------------------------------------------------------
// Persistent configuration (`~/.config/nfua/recorder/config.json`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecorderConfig {
    pub save_dir: String,
}

impl Default for RecorderConfig {
    fn default() -> Self {
        Self {
            save_dir: default_save_dir().to_string_lossy().into_owned(),
        }
    }
}

/// Default recording output folder (`~/Recordings`).
pub fn default_save_dir() -> PathBuf {
    paths::home_dir().join("Recordings")
}

/// Config file path (`$NFUA_RECORDER_CONFIG` or `~/.config/nfua/recorder/config.json`).
pub fn config_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_RECORDER_CONFIG") {
        let trimmed = p.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    paths::config_dir("recorder")
        .unwrap_or_else(|_| paths::home_dir().join(".config").join("nfua").join("recorder"))
        .join("config.json")
}

/// Expand leading `~` or `~/...` against the current home directory.
pub fn expand_user_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        return paths::home_dir();
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return paths::home_dir().join(rest);
    }
    PathBuf::from(trimmed)
}

/// Expand `~` and anchor a relative folder at the current directory, so a persisted
/// save folder never silently depends on where the app is launched from later.
pub fn absolute_save_dir(raw: &str) -> PathBuf {
    let p = expand_user_path(raw);
    if p.is_absolute() {
        return p;
    }
    std::path::absolute(&p).unwrap_or_else(|_| paths::home_dir().join(p))
}

/// Shorten a path under `$HOME` to `~/...` for clean UI display.
pub fn shorten_home_path(path: &Path) -> String {
    let home = paths::home_dir();
    if path == home {
        return "~".to_string();
    }
    if let Ok(rel) = path.strip_prefix(&home) {
        return format!("~/{}", rel.to_string_lossy());
    }
    path.to_string_lossy().into_owned()
}

/// Load `RecorderConfig` from an explicit JSON file path, falling back to `~/Recordings`.
pub fn load_config_from(path: &Path) -> RecorderConfig {
    let raw = config::read(path);
    let save_dir = raw
        .get("save_dir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| expand_user_path(s).to_string_lossy().into_owned())
        .unwrap_or_else(|| default_save_dir().to_string_lossy().into_owned());
    RecorderConfig { save_dir }
}

/// Atomically persist `RecorderConfig` to an explicit JSON file path.
pub fn save_config_to(path: &Path, cfg: &RecorderConfig) -> Result<(), String> {
    let mut map: Map<String, Value> = config::read(path);
    map.insert("save_dir".to_string(), json!(cfg.save_dir));
    config::atomic_write_json(path, &map).map_err(|e| format!("{}: {e}", path.display()))
}

fn automation_blocks_real_write() -> bool {
    paths::in_automation()
        && !paths::in_test()
        && env::var_os("NFUA_RECORDER_CONFIG").is_none()
        && env::var_os("XDG_CONFIG_HOME").is_none()
}

// ---------------------------------------------------------------------------
// Pure-Rust WAV header, PCM RMS calculation & unique recording filenames
// ---------------------------------------------------------------------------

/// Compute normalized RMS amplitude (`0.0..=1.0`) of signed 16-bit little-endian PCM bytes.
pub fn pcm_s16le_rms(bytes: &[u8]) -> f32 {
    let sample_count = bytes.len() / 2;
    if sample_count == 0 {
        return 0.0;
    }
    let mut sum_sq = 0.0f64;
    for chunk in bytes.as_chunks::<2>().0 {
        let s = f64::from(i16::from_le_bytes([chunk[0], chunk[1]])) / 32768.0;
        sum_sq += s * s;
    }
    ((sum_sq / sample_count as f64).sqrt() as f32).clamp(0.0, 1.0)
}

/// Build a valid 44-byte RIFF/WAVE PCM header (little-endian).
pub fn build_wav_header(
    data_len: u32,
    sample_rate: u32,
    channels: u16,
    bits_per_sample: u16,
) -> [u8; 44] {
    let bytes_per_sample = (bits_per_sample / 8).max(1);
    let block_align = channels.saturating_mul(bytes_per_sample);
    let byte_rate = sample_rate.saturating_mul(u32::from(block_align));
    let riff_size = 36u32.saturating_add(data_len);

    let mut hdr = [0u8; 44];
    hdr[0..4].copy_from_slice(b"RIFF");
    hdr[4..8].copy_from_slice(&riff_size.to_le_bytes());
    hdr[8..12].copy_from_slice(b"WAVE");
    hdr[12..16].copy_from_slice(b"fmt ");
    hdr[16..20].copy_from_slice(&16u32.to_le_bytes());
    hdr[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM format = 1
    hdr[22..24].copy_from_slice(&channels.to_le_bytes());
    hdr[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    hdr[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    hdr[32..34].copy_from_slice(&block_align.to_le_bytes());
    hdr[34..36].copy_from_slice(&bits_per_sample.to_le_bytes());
    hdr[36..40].copy_from_slice(b"data");
    hdr[40..44].copy_from_slice(&data_len.to_le_bytes());
    hdr
}

fn clamp_wav_pcm_len(len: u64) -> u32 {
    (len.min(u64::from(MAX_WAV_DATA_BYTES)) & !1) as u32
}

fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    let existed = fs::symlink_metadata(dir).is_ok();
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    if !existed {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Verify that `dir` is an existing directory owned by our effective UID and not world-writable.
pub fn validate_save_dir(dir: &Path) -> Result<(), String> {
    let euid = unsafe { libc::geteuid() };
    let sym_meta = fs::symlink_metadata(dir).map_err(|e| save_folder_error(&e))?;
    if sym_meta.file_type().is_symlink() && sym_meta.uid() != euid {
        return Err("Cannot use save folder: untrusted owner".to_string());
    }
    let meta = fs::metadata(dir).map_err(|e| save_folder_error(&e))?;
    if !meta.is_dir() {
        return Err("Cannot use save folder: a part of the path is a file".to_string());
    }
    if meta.uid() != euid {
        return Err("Cannot use save folder: untrusted owner".to_string());
    }
    if (meta.mode() & 0o002) != 0 {
        return Err("Cannot use save folder: folder is world-writable".to_string());
    }
    Ok(())
}

fn replace_noreplace(src: &Path, dst: &Path) -> io::Result<()> {
    let Ok(src_c) = CString::new(src.as_os_str().as_bytes()) else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in path"));
    };
    let Ok(dst_c) = CString::new(dst.as_os_str().as_bytes()) else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in path"));
    };
    let rc = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            src_c.as_ptr(),
            libc::AT_FDCWD,
            dst_c.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ENOSYS) {
        fs::hard_link(src, dst)?;
        let _ = fs::remove_file(src);
        return Ok(());
    }
    Err(err)
}

/// Encode raw mono s16le PCM bytes into a complete RIFF/WAVE buffer in memory.
pub fn encode_wav_s16le(pcm: &[u8], sample_rate: u32) -> Vec<u8> {
    let data_len = clamp_wav_pcm_len(pcm.len() as u64);
    let hdr = build_wav_header(data_len, sample_rate, CHANNELS, BITS_PER_SAMPLE);
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(&hdr);
    out.extend_from_slice(&pcm[..data_len as usize]);
    out
}

/// Atomically write mono s16le PCM bytes as a valid WAV file to `dest` (`0600` in `0700` dir).
pub fn write_wav_atomic(dest: &Path, pcm: &[u8], sample_rate: u32) -> Result<(), String> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    ensure_private_dir(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".nfua-rec-tmp-{}-{seq}.wav", std::process::id()));
    let wav = encode_wav_s16le(pcm, sample_rate);
    let write_res = (|| -> io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(&wav)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, dest)?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(format!("write {}: {e}", dest.display()));
    }
    Ok(())
}

/// Format a recording base filename stem (`Recording_YYYY-MM-DD_HH-MM-SS`).
pub fn format_recording_stem(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    min: u32,
    sec: u32,
) -> String {
    format!("Recording_{year:04}-{month:02}-{day:02}_{hour:02}-{min:02}-{sec:02}")
}

fn local_recording_stem() -> String {
    unsafe {
        let mut t: libc::time_t = 0;
        libc::time(&mut t);
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format_recording_stem(
            tm.tm_year + 1900,
            (tm.tm_mon + 1).max(1) as u32,
            tm.tm_mday.max(1) as u32,
            tm.tm_hour.max(0) as u32,
            tm.tm_min.max(0) as u32,
            tm.tm_sec.clamp(0, 59) as u32,
        )
    }
}

/// Choose a collision-free `.wav` path in `dir` (`<stem>.wav`, `<stem>_2.wav`, `<stem>_3.wav`, ...).
pub fn unique_recording_path(dir: &Path, stem: &str) -> PathBuf {
    let primary = dir.join(format!("{stem}.wav"));
    if !primary.exists() {
        return primary;
    }
    for n in 2u32..=9999 {
        let cand = dir.join(format!("{stem}_{n}.wav"));
        if !cand.exists() {
            return cand;
        }
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    dir.join(format!("{stem}_{}_{seq}.wav", std::process::id()))
}

/// Format elapsed duration cleanly as `MM:SS.d` (or `H:MM:SS.d` past 1 hour).
pub fn format_elapsed(seconds: f64) -> String {
    let clamped = if seconds.is_finite() && seconds > 0.0 {
        seconds
    } else {
        0.0
    };
    let total_tenths = (clamped * 10.0).floor() as u64;
    let tenths = total_tenths % 10;
    let total_secs = total_tenths / 10;
    let secs = total_secs % 60;
    let mins = (total_secs / 60) % 60;
    let hours = total_secs / 3600;
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}.{tenths}")
    } else {
        format!("{mins:02}:{secs:02}.{tenths}")
    }
}

// ---------------------------------------------------------------------------
// Keyboard auto-repeat filter (holding Space must toggle exactly once)
// ---------------------------------------------------------------------------

/// Filters X11 keyboard auto-repeat for the record toggle keys.
///
/// Core X11 auto-repeat delivers `KeyRelease`+`KeyPress` pairs that share one server
/// timestamp; with detectable auto-repeat only repeated `KeyPress` events arrive. Both
/// shapes are recognised so a held Space / Enter starts (or stops) exactly once.
#[derive(Debug, Default, Clone, Copy)]
pub struct KeyRepeatFilter {
    held: Option<u8>,
    last_release: Option<(u8, u32)>,
}

impl KeyRepeatFilter {
    /// Register a key press; returns `true` only for a genuine (non auto-repeat) press.
    pub fn press(&mut self, keycode: u8, time: u32) -> bool {
        let repeat = self.held == Some(keycode) || self.last_release == Some((keycode, time));
        self.held = Some(keycode);
        self.last_release = None;
        !repeat
    }

    /// Register a key release.
    pub fn release(&mut self, keycode: u8, time: u32) {
        if self.held == Some(keycode) {
            self.held = None;
        }
        self.last_release = Some((keycode, time));
    }

    /// Forget held keys (focus left the window, so their releases go elsewhere).
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

// ---------------------------------------------------------------------------
// Self-pipe wakeup for zero-CPU idle X11 event loop
// ---------------------------------------------------------------------------

struct WakePipe {
    read_fd: RawFd,
    write_fd: RawFd,
}

impl WakePipe {
    fn new() -> Result<Self, String> {
        let mut fds = [0 as libc::c_int; 2];
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if rc != 0 {
            return Err(format!("pipe2 failed: {}", io::Error::last_os_error()));
        }
        Ok(Self {
            read_fd: fds[0],
            write_fd: fds[1],
        })
    }

    fn wake(&self) {
        let byte: u8 = 1;
        unsafe {
            let _ = libc::write(self.write_fd, (&byte as *const u8).cast(), 1);
        }
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe { libc::read(self.read_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }
}

impl Drop for WakePipe {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
    }
}

// ---------------------------------------------------------------------------
// Command discovery, audio capture thread, playback & folder picker
// ---------------------------------------------------------------------------

fn find_command(name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(name);
        if let Ok(meta) = fs::metadata(&cand) {
            if meta.is_file() && (meta.permissions().mode() & 0o111) != 0 {
                return Some(cand);
            }
        }
    }
    None
}

fn detected_audio_backend() -> &'static str {
    if find_command("parec").is_some() {
        "parec"
    } else if find_command("pw-record").is_some() {
        "pw-record"
    } else {
        "none"
    }
}

fn spawn_capture_child() -> Result<Child, String> {
    if paths::in_test() {
        if let Ok(cmd) = env::var("NFUA_RECORDER_AUDIO_CMD") {
            let trimmed = cmd.trim();
            if !trimmed.is_empty() {
                return Command::new("/bin/sh")
                    .args(["-c", trimmed])
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| format!("test audio command failed: {e}"));
            }
        }
    }
    if let Some(parec) = find_command("parec") {
        let mut cmd = Command::new(parec);
        cmd.args([
            "--format=s16le",
            &format!("--rate={SAMPLE_RATE}"),
            "--channels=1",
            "--raw",
            "--latency-msec=20",
            &format!("--client-name={APP_NAME}"),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        attach_pdeathsig(&mut cmd);
        return cmd.spawn().map_err(|e| format!("parec failed: {e}"));
    }
    if let Some(pw) = find_command("pw-record") {
        let mut cmd = Command::new(pw);
        cmd.args([
            "--format=s16",
            &format!("--rate={SAMPLE_RATE}"),
            "--channels=1",
            "--raw",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        attach_pdeathsig(&mut cmd);
        return cmd.spawn().map_err(|e| format!("pw-record failed: {e}"));
    }
    Err(i18n::tr("No audio recorder found (install parec or pw-record)").to_string())
}

fn terminate_and_reap_child(child: &mut Child) {
    if child.try_wait().ok().flatten().is_some() {
        return;
    }
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        if child.try_wait().ok().flatten().is_some() {
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn build_playback_command(exe: &Path, path: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd.arg("--")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

fn spawn_playback(path: &Path) -> Result<(), String> {
    for bin in ["paplay", "pw-play", "aplay"] {
        if let Some(exe) = find_command(bin) {
            let mut cmd = build_playback_command(&exe, path);
            paths::spawn_reaped(&mut cmd).map_err(|e| format!("{bin}: {e}"))?;
            return Ok(());
        }
    }
    Err(i18n::tr("No audio player found (paplay / pw-play / aplay)").to_string())
}

fn spawn_open_in_explorer(path: &Path) -> Result<(), String> {
    let mut cmd = paths::applet_command("nfua-explorer");
    cmd.arg("--select")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    paths::spawn_reaped(&mut cmd)
        .map(|_| ())
        .map_err(|e| format!("nfua-explorer: {e}"))
}

fn pick_folder_blocking(current_dir: &Path) -> Option<PathBuf> {
    let start_dir = if current_dir.is_dir() {
        current_dir.to_path_buf()
    } else {
        paths::home_dir()
    };

    let title = i18n::tr("Choose Recording Folder");
    // Primary: native NFUA OS file dialog (`--folder`)
    let mut fd_cmd = paths::applet_command("nfua-filedialog");
    fd_cmd
        .args(["--folder", "--dir"])
        .arg(&start_dir)
        .args(["--title", title])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    if let Ok(out) = fd_cmd.output() {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(line) = text.lines().map(str::trim).find(|l| !l.is_empty()) {
                return Some(expand_user_path(line));
            }
            return None;
        }
        // Exit code 1 = user explicitly cancelled the native dialog
        if out.status.code() == Some(1) {
            return None;
        }
    }

    // Fallback: zenity directory chooser
    if let Some(zenity) = find_command("zenity") {
        let dir_arg = format!("--filename={}/", start_dir.to_string_lossy());
        let title_arg = format!("--title={title}");
        if let Ok(out) = Command::new(zenity)
            .args([
                "--file-selection",
                "--directory",
                &title_arg,
                &dir_arg,
            ])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                if let Some(line) = text.lines().map(str::trim).find(|l| !l.is_empty()) {
                    return Some(expand_user_path(line));
                }
            }
        }
    }
    None
}

enum BgEvent {
    RecordingFinished(Result<PathBuf, String>),
    FolderPicked(Option<PathBuf>),
    StatusNotice(String),
}

struct ActiveCapture {
    stop_flag: Arc<AtomicBool>,
    /// Capture child pid (0 once the capture thread is about to reap it). Signals are only
    /// sent while holding this lock, so a reaped and recycled pid can never be hit.
    child_pid: Arc<Mutex<i32>>,
    latest_rms_bits: Arc<AtomicU32>,
    pcm_bytes: Arc<AtomicU64>,
    handle: Option<thread::JoinHandle<()>>,
}

impl ActiveCapture {
    fn start(
        save_dir: PathBuf,
        tx: mpsc::Sender<BgEvent>,
        wake: Arc<WakePipe>,
    ) -> Result<Self, String> {
        if !paths::in_test() && lockwatch::is_session_locked() {
            return Err("Cannot start recording while the screen is locked".to_string());
        }
        ensure_private_dir(&save_dir).map_err(|e| save_folder_error(&e))?;
        validate_save_dir(&save_dir)?;
        check_free_space_bytes(&save_dir, MIN_FREE_DISK_BYTES)?;
        // Name the file after the moment recording STARTED (not when it was stopped)
        let stem = local_recording_stem();
        let child = spawn_capture_child()?;
        Self::start_with_child(save_dir, child, stem, tx, wake)
    }

    fn start_with_child(
        save_dir: PathBuf,
        child: Child,
        stem: String,
        tx: mpsc::Sender<BgEvent>,
        wake: Arc<WakePipe>,
    ) -> Result<Self, String> {
        Self::start_with_child_and_min_free(save_dir, child, stem, tx, wake, MIN_FREE_DISK_BYTES)
    }

    fn start_with_child_and_min_free(
        save_dir: PathBuf,
        mut child: Child,
        stem: String,
        tx: mpsc::Sender<BgEvent>,
        wake: Arc<WakePipe>,
        min_free_bytes: u64,
    ) -> Result<Self, String> {
        if let Err(e) = validate_save_dir(&save_dir) {
            terminate_and_reap_child(&mut child);
            return Err(e);
        }
        if let Err(e) = check_free_space_bytes(&save_dir, min_free_bytes) {
            terminate_and_reap_child(&mut child);
            return Err(e);
        }
        let pid = child.id() as i32;
        let Some(mut stdout) = child.stdout.take() else {
            terminate_and_reap_child(&mut child);
            return Err("Audio capture stdout unavailable".to_string());
        };

        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = save_dir.join(format!(".nfua-rec-tmp-{}-{seq}.wav", std::process::id()));
        let file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(&tmp_path)
        {
            Ok(mut f) => {
                if let Err(e) = f.write_all(&[0u8; 44]) {
                    let _ = fs::remove_file(&tmp_path);
                    terminate_and_reap_child(&mut child);
                    return Err(format!("Cannot initialize recording file: {e}"));
                }
                f
            }
            Err(e) => {
                terminate_and_reap_child(&mut child);
                return Err(format!("Cannot create recording file: {e}"));
            }
        };

        let stop_flag = Arc::new(AtomicBool::new(false));
        let child_pid = Arc::new(Mutex::new(pid));
        let latest_rms_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let pcm_bytes = Arc::new(AtomicU64::new(0));

        let stop_t = Arc::clone(&stop_flag);
        let pid_t = Arc::clone(&child_pid);
        let rms_t = Arc::clone(&latest_rms_bits);
        let bytes_t = Arc::clone(&pcm_bytes);

        let tmp_path_err = tmp_path.clone();
        let handle = thread::Builder::new()
            .name("nfua-rec-cap".to_string())
            .spawn(move || {
                let mut writer = BufWriter::with_capacity(64 * 1024, file);
                let mut buf = [0u8; CHUNK_BYTES];
                let mut carry: Option<u8> = None;
                let mut aligned_scratch = Vec::with_capacity(CHUNK_BYTES + 2);
                let mut total_pcm: u64 = 0;
                let mut write_err: Option<String> = None;
                let mut notice: Option<String> = None;
                let mut last_wake = Instant::now();
                let mut last_disk_check = Instant::now();
                let mut last_lock_check = Instant::now();

                loop {
                    if stop_t.load(Ordering::Acquire) {
                        break;
                    }
                    if last_lock_check.elapsed() >= Duration::from_millis(500) {
                        last_lock_check = Instant::now();
                        if !paths::in_test() && lockwatch::is_session_locked() {
                            notice = Some("Recording stopped (screen locked)".to_string());
                            break;
                        }
                    }
                    if last_disk_check.elapsed() >= Duration::from_secs(2) {
                        last_disk_check = Instant::now();
                        if let Err(low_err) = check_free_space_bytes(&save_dir, min_free_bytes) {
                            notice = Some(format!("Stopped: {low_err}"));
                            if total_pcm == 0 {
                                write_err = Some(low_err);
                            }
                            break;
                        }
                    }
                    match stdout.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            aligned_scratch.clear();
                            if let Some(prev) = carry.take() {
                                aligned_scratch.push(prev);
                            }
                            aligned_scratch.extend_from_slice(&buf[..n]);
                            if aligned_scratch.len() % 2 == 1 {
                                carry = aligned_scratch.pop();
                            }
                            if !aligned_scratch.is_empty() {
                                let max_pcm = u64::from(MAX_WAV_DATA_BYTES);
                                let rem = (max_pcm.saturating_sub(total_pcm) & !1) as usize;
                                if rem == 0 {
                                    break;
                                }
                                let hit_cap = aligned_scratch.len() > rem;
                                let chunk = if hit_cap {
                                    &aligned_scratch[..rem]
                                } else {
                                    &aligned_scratch[..]
                                };
                                let rms = pcm_s16le_rms(chunk);
                                rms_t.store(rms.to_bits(), Ordering::Relaxed);
                                if let Err(e) = writer.write_all(chunk) {
                                    write_err = Some(format!("Disk write error: {e}"));
                                    break;
                                }
                                total_pcm = total_pcm.saturating_add(chunk.len() as u64);
                                bytes_t.store(total_pcm, Ordering::Relaxed);
                                if last_wake.elapsed() >= Duration::from_millis(16) {
                                    last_wake = Instant::now();
                                    wake.wake();
                                }
                                if hit_cap || total_pcm >= max_pcm {
                                    break;
                                }
                            }
                        }
                        Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => {
                            if !stop_t.load(Ordering::Acquire) {
                                write_err = Some(format!("Audio read error: {e}"));
                            }
                            break;
                        }
                    }
                }

                drop(stdout);
                // Retire the pid under the lock BEFORE reaping: `request_stop` / the stop
                // escalation can then never signal a recycled pid.
                match pid_t.lock() {
                    Ok(mut g) => *g = 0,
                    Err(poisoned) => *poisoned.into_inner() = 0,
                }
                terminate_and_reap_child(&mut child);
                rms_t.store(0.0f32.to_bits(), Ordering::Relaxed);

                let finish_res = (|| -> Result<PathBuf, String> {
                    if let Some(err) = write_err {
                        return Err(err);
                    }
                    if total_pcm == 0 {
                        return Err(i18n::tr(NO_AUDIO_MSG).to_string());
                    }
                    let mut raw_file = writer
                        .into_inner()
                        .map_err(|e| format!("Flush failed: {}", e.error()))?;
                    let data_len = clamp_wav_pcm_len(total_pcm);
                    let hdr = build_wav_header(data_len, SAMPLE_RATE, CHANNELS, BITS_PER_SAMPLE);
                    raw_file
                        .seek(SeekFrom::Start(0))
                        .map_err(|e| format!("Seek failed: {e}"))?;
                    raw_file
                        .write_all(&hdr)
                        .map_err(|e| format!("Header write failed: {e}"))?;
                    raw_file
                        .sync_all()
                        .map_err(|e| format!("Sync failed: {e}"))?;
                    drop(raw_file);

                    let final_path = finalize_unique_temp(&tmp_path, &save_dir, &stem)?;
                    Ok(final_path)
                })();

                if finish_res.is_err() {
                    let _ = fs::remove_file(&tmp_path);
                }
                if let Some(msg) = notice {
                    let _ = tx.send(BgEvent::StatusNotice(msg));
                }
                let _ = tx.send(BgEvent::RecordingFinished(finish_res));
                wake.wake();
            })
            .map_err(|e| {
                let _ = fs::remove_file(&tmp_path_err);
                format!("capture thread spawn failed: {e}")
            })?;

        Ok(Self {
            stop_flag,
            child_pid,
            latest_rms_bits,
            pcm_bytes,
            handle: Some(handle),
        })
    }

    fn signal_child(&self, sig: libc::c_int) {
        let guard = match self.child_pid.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if *guard > 0 {
            // The child is not reaped while the pid is non-zero (see the capture thread).
            unsafe {
                libc::kill(*guard as libc::pid_t, sig);
            }
        }
    }

    fn request_stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
        self.signal_child(libc::SIGTERM);
    }

    /// Stop, then join the capture thread. A recorder that ignores SIGTERM (and so never
    /// closes its stdout) is SIGKILLed after a grace period, so closing the window or a
    /// SIGTERM to the app can never hang on a stuck audio tool.
    fn stop_and_join(&mut self) {
        self.request_stop();
        let Some(h) = self.handle.take() else {
            return;
        };
        let deadline = Instant::now() + STOP_GRACE;
        while !h.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        if !h.is_finished() {
            self.signal_child(libc::SIGKILL);
        }
        let _ = h.join();
    }

    fn current_rms(&self) -> f32 {
        f32::from_bits(self.latest_rms_bits.load(Ordering::Relaxed))
    }

    fn elapsed_seconds(&self) -> f64 {
        let samples = self.pcm_bytes.load(Ordering::Relaxed) / 2;
        samples as f64 / f64::from(SAMPLE_RATE)
    }
}

impl Drop for ActiveCapture {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// Short status-line text for a save-folder failure. The reason comes first so the
/// one-line status never elides it away; the folder itself is shown in the path bar.
pub fn save_folder_error(e: &io::Error) -> String {
    let reason = match e.kind() {
        io::ErrorKind::PermissionDenied => i18n::tr("permission denied").to_string(),
        io::ErrorKind::NotFound => i18n::tr("path does not exist").to_string(),
        io::ErrorKind::ReadOnlyFilesystem => i18n::tr("read-only file system").to_string(),
        io::ErrorKind::StorageFull => i18n::tr("disk is full").to_string(),
        io::ErrorKind::NotADirectory => i18n::tr("a part of the path is a file").to_string(),
        _ => e.to_string(),
    };
    if i18n::current_locale() == "en" {
        format!("Cannot use save folder: {reason}")
    } else {
        format!("{} ({}): {reason}", i18n::tr("Error"), i18n::tr("Folder"))
    }
}

fn finalize_unique_temp(tmp_path: &Path, save_dir: &Path, stem: &str) -> Result<PathBuf, String> {
    for _ in 0..128 {
        let dest = unique_recording_path(save_dir, stem);
        match replace_noreplace(tmp_path, &dest) {
            Ok(()) => return Ok(dest),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Save to {} failed: {e}", dest.display())),
        }
    }
    Err(format!(
        "Save failed: could not find unused filename in {}",
        save_dir.display()
    ))
}

// ---------------------------------------------------------------------------
// Palette & WCAG Contrast Safety
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct RecorderPalette {
    pub is_light: bool,
    pub canvas: (u8, u8, u8),
    pub card: (u8, u8, u8),
    pub card2: (u8, u8, u8),
    pub hover: (u8, u8, u8),
    pub border: (u8, u8, u8),
    pub border_strong: (u8, u8, u8),
    pub text: (u8, u8, u8),
    pub muted: (u8, u8, u8),
    pub record_btn: (u8, u8, u8),
    pub record_hover: (u8, u8, u8),
    pub record_press: (u8, u8, u8),
    pub record_ink: (u8, u8, u8),
    pub action_accent: (u8, u8, u8),
    pub status_saved: (u8, u8, u8),
    pub status_error: (u8, u8, u8),
    pub btn_bg: (u8, u8, u8),
    pub btn_hover: (u8, u8, u8),
    pub btn_text: (u8, u8, u8),
    pub meter_track: (u8, u8, u8),
    pub meter_low: (u8, u8, u8),
    pub meter_mid: (u8, u8, u8),
    pub meter_high: (u8, u8, u8),
}

impl RecorderPalette {
    pub fn from_tokens(tok: &ModernTokens) -> Self {
        let record_btn = theme::ensure_visible_on_bg(RECORD_CRIMSON, tok.canvas, 3.5);
        let record_hover_raw = if tok.is_light {
            mix_rgb(record_btn, (0, 0, 0), 0.12)
        } else {
            mix_rgb(record_btn, (255, 255, 255), 0.12)
        };
        let record_hover = theme::ensure_visible_on_bg(record_hover_raw, tok.canvas, 3.5);
        let record_press = theme::ensure_visible_on_bg(
            mix_rgb(record_btn, (0, 0, 0), 0.22),
            tok.canvas,
            3.5,
        );
        let record_ink = theme::contrast_ink(record_btn);

        let text = theme::ensure_visible_on_bg(tok.text, tok.canvas, 4.5);
        let muted = theme::ensure_visible_on_bg(tok.muted, tok.canvas, 3.0);
        let action_accent = theme::ensure_visible_on_bg(tok.accent, tok.canvas, 3.5);
        let status_saved = theme::ensure_visible_on_bg(tok.success, tok.canvas, 4.5);
        let status_error = theme::ensure_visible_on_bg(tok.danger, tok.canvas, 4.5);
        let btn_text = theme::ensure_visible_on_bg(tok.text, tok.card2, 4.5);

        let meter_low = theme::ensure_visible_on_bg(tok.success, tok.card2, 3.0);
        let meter_mid = theme::ensure_visible_on_bg(tok.warning, tok.card2, 3.0);
        let meter_high = theme::ensure_visible_on_bg(RECORD_CRIMSON, tok.card2, 3.0);

        Self {
            is_light: tok.is_light,
            canvas: tok.canvas,
            card: tok.card,
            card2: tok.card2,
            hover: tok.hover,
            border: tok.border,
            border_strong: tok.border_strong,
            text,
            muted,
            record_btn,
            record_hover,
            record_press,
            record_ink,
            action_accent,
            status_saved,
            status_error,
            btn_bg: tok.card2,
            btn_hover: tok.hover,
            btn_text,
            meter_track: tok.card2,
            meter_low,
            meter_mid,
            meter_high,
        }
    }
}

// ---------------------------------------------------------------------------
// Anti-aliased procedural shapes, microphone glyph & _NET_WM_ICON
// ---------------------------------------------------------------------------

#[inline]
fn blend_bgra_px(buf: &mut [u8], idx: usize, col: (u8, u8, u8), alpha: f32) {
    if alpha <= 0.001 {
        return;
    }
    if alpha >= 0.999 {
        buf[idx] = col.2;
        buf[idx + 1] = col.1;
        buf[idx + 2] = col.0;
        buf[idx + 3] = 255;
        return;
    }
    let inv = 1.0 - alpha;
    buf[idx] = ((buf[idx] as f32) * inv + (col.2 as f32) * alpha)
        .round()
        .clamp(0.0, 255.0) as u8;
    buf[idx + 1] = ((buf[idx + 1] as f32) * inv + (col.1 as f32) * alpha)
        .round()
        .clamp(0.0, 255.0) as u8;
    buf[idx + 2] = ((buf[idx + 2] as f32) * inv + (col.0 as f32) * alpha)
        .round()
        .clamp(0.0, 255.0) as u8;
    buf[idx + 3] = 255;
}

fn draw_circle_aa(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    radius: f32,
    col: (u8, u8, u8),
    alpha: f32,
) {
    if radius <= 0.0 || alpha <= 0.001 {
        return;
    }
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let x0 = ((cx - radius - 1.0).floor() as i32).max(0);
    let y0 = ((cy - radius - 1.0).floor() as i32).max(0);
    let x1 = ((cx + radius + 1.0).ceil() as i32).min(sw);
    let y1 = ((cy + radius + 1.0).ceil() as i32).min(sh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let buf = surf.pixels_mut();
    for py in y0..y1 {
        let dy = (py as f32 + 0.5) - cy;
        let row_off = (py as usize) * (sw as usize) * 4;
        for px in x0..x1 {
            let dx = (px as f32 + 0.5) - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (radius + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.001 {
                blend_bgra_px(buf, row_off + (px as usize) * 4, col, cov * alpha);
            }
        }
    }
}

fn draw_ring_aa(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    radius: f32,
    thickness: f32,
    col: (u8, u8, u8),
    alpha: f32,
) {
    if radius <= 0.0 || thickness <= 0.0 || alpha <= 0.001 {
        return;
    }
    let half_t = thickness * 0.5;
    let outer_r = radius + half_t;
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let x0 = ((cx - outer_r - 1.0).floor() as i32).max(0);
    let y0 = ((cy - outer_r - 1.0).floor() as i32).max(0);
    let x1 = ((cx + outer_r + 1.0).ceil() as i32).min(sw);
    let y1 = ((cy + outer_r + 1.0).ceil() as i32).min(sh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let buf = surf.pixels_mut();
    for py in y0..y1 {
        let dy = (py as f32 + 0.5) - cy;
        let row_off = (py as usize) * (sw as usize) * 4;
        for px in x0..x1 {
            let dx = (px as f32 + 0.5) - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            let sd = (dist - radius).abs() - half_t;
            let cov = (0.5 - sd).clamp(0.0, 1.0);
            if cov > 0.001 {
                blend_bgra_px(buf, row_off + (px as usize) * 4, col, cov * alpha);
            }
        }
    }
}

/// Draw a crisp anti-aliased microphone glyph centered at `(cx, cy)` within `size` px.
fn draw_mic_glyph(surf: &mut ShmSurface, cx: f32, cy: f32, size: f32, col: (u8, u8, u8)) {
    let s = size.max(10.0);
    // 1. Microphone capsule (pill shape)
    let cap_w = (s * 0.34).round().max(4.0) as i32;
    let cap_h = (s * 0.54).round().max(6.0) as i32;
    let cap_x = (cx - cap_w as f32 * 0.5).round() as i32;
    let cap_y = (cy - s * 0.42).round() as i32;
    fill_rounded_rect(surf, cap_x, cap_y, cap_w, cap_h, cap_w / 2, col);

    // 2. Lower U-shaped cradle arc
    let stroke = (s * 0.095).max(1.6);
    let arc_r = s * 0.31;
    let arc_cy = cy - s * 0.02;
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let x0 = ((cx - arc_r - stroke - 1.0).floor() as i32).max(0);
    let x1 = ((cx + arc_r + stroke + 1.0).ceil() as i32).min(sw);
    let y0 = ((arc_cy - stroke - 1.0).floor() as i32).max(0);
    let y1 = ((arc_cy + arc_r + stroke + 1.0).ceil() as i32).min(sh);
    let half_t = stroke * 0.5;
    let buf = surf.pixels_mut();
    for py in y0..y1 {
        let dy = (py as f32 + 0.5) - arc_cy;
        if dy < -half_t {
            continue;
        }
        let row_off = (py as usize) * (sw as usize) * 4;
        for px in x0..x1 {
            let dx = (px as f32 + 0.5) - cx;
            let dist = if dy >= 0.0 {
                (dx * dx + dy * dy).sqrt() - arc_r
            } else {
                // Rounded end-caps at the top tips of the U arc
                let tip_dx = dx.abs() - arc_r;
                (tip_dx * tip_dx + dy * dy).sqrt()
            };
            let sd = dist.abs() - half_t;
            let cov = (0.5 - sd).clamp(0.0, 1.0);
            if cov > 0.001 {
                blend_bgra_px(buf, row_off + (px as usize) * 4, col, cov);
            }
        }
    }

    // 3. Vertical stem
    let stem_w = stroke.round().max(2.0) as i32;
    let stem_top = (arc_cy + arc_r).round() as i32;
    let stem_bot = (cy + s * 0.44).round() as i32;
    let stem_x = (cx - stem_w as f32 * 0.5).round() as i32;
    if stem_bot > stem_top {
        surf.fill_rect(stem_x, stem_top, stem_w, stem_bot - stem_top, col);
    }

    // 4. Horizontal rounded base foot
    let base_w = (s * 0.42).round().max(6.0) as i32;
    let base_h = stroke.round().max(2.0) as i32;
    let base_x = (cx - base_w as f32 * 0.5).round() as i32;
    let base_y = stem_bot - base_h / 2;
    fill_rounded_rect(surf, base_x, base_y, base_w, base_h, base_h / 2, col);
}

/// Draw a compact vector folder glyph at `(x, y)` inside `size x size`.
fn draw_folder_glyph(surf: &mut ShmSurface, x: i32, y: i32, size: i32, col: (u8, u8, u8)) {
    let s = size.max(8);
    let tab_w = (s * 45) / 100;
    let tab_h = (s * 22).max(200) / 100;
    let body_y = y + tab_h;
    let body_h = (s - tab_h - 1).max(4);
    let r = (s / 8).max(1);
    fill_rounded_rect(surf, x, y + 1, tab_w, tab_h + 2, r, col);
    fill_rounded_rect(surf, x, body_y, s, body_h, r, col);
}

/// Render a crisp straight-RGBA8 multi-size crimson-circle + white-mic window icon.
fn build_mic_window_icon_pixmap(size: u32) -> IconPixmap {
    let s = size.max(8);
    let mut surf = ShmSurface::new_offscreen(s, s);
    let sf = s as f32;
    let cx = sf * 0.5;
    let cy = sf * 0.5;
    let badge_r = sf * 0.46;

    // Render badge + white mic onto an opaque scratch buffer, then apply circular alpha mask
    surf.clear((0, 0, 0));
    draw_circle_aa(&mut surf, cx, cy, badge_r, RECORD_CRIMSON, 1.0);
    draw_mic_glyph(&mut surf, cx, cy, sf * 0.58, (255, 255, 255));

    let src = surf.pixels();
    let mut rgba = vec![0u8; (s as usize) * (s as usize) * 4];
    for py in 0..s {
        let dy = (py as f32 + 0.5) - cy;
        for px in 0..s {
            let dx = (px as f32 + 0.5) - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (badge_r + 0.5 - dist).clamp(0.0, 1.0);
            let idx = ((py as usize) * (s as usize) + (px as usize)) * 4;
            if cov > 0.001 {
                // Un-premultiply edge against black background for clean straight RGBA8
                let inv = 1.0 / cov;
                rgba[idx] = ((src[idx + 2] as f32) * inv).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 1] = ((src[idx + 1] as f32) * inv).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 2] = ((src[idx] as f32) * inv).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 3] = (cov * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    IconPixmap { w: s, h: s, rgba }
}

fn apply_mic_window_icon(conn: &RustConnection, win: Window) {
    window_geom::set_wm_pid(conn, win);
    let i16 = build_mic_window_icon_pixmap(16);
    let i32_ic = build_mic_window_icon_pixmap(32);
    let i48 = build_mic_window_icon_pixmap(48);
    let payload = window_icon::encode_net_wm_icon(&[&i16, &i32_ic, &i48]);
    if payload.is_empty() {
        return;
    }
    if let Ok(cookie) = conn.intern_atom(false, b"_NET_WM_ICON") {
        if let Ok(reply) = cookie.reply() {
            let _ = conn.change_property32(
                PropMode::REPLACE,
                win,
                reply.atom,
                AtomEnum::CARDINAL,
                &payload,
            );
        }
    }
}

// ---------------------------------------------------------------------------
// UI State, Layout & Rendering
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HitTarget {
    Record,
    Play,
    Open,
    ChangeFolder,
}

#[derive(Debug, Clone, Copy)]
struct HitRect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    target: HitTarget,
    circle: bool,
}

impl HitRect {
    fn contains(&self, px: i32, py: i32) -> bool {
        if px < self.x || py < self.y || px >= self.x + self.w || py >= self.y + self.h {
            return false;
        }
        if !self.circle {
            return true;
        }
        let cx = self.x as f32 + self.w as f32 * 0.5;
        let cy = self.y as f32 + self.h as f32 * 0.5;
        let r = (self.w.min(self.h) as f32) * 0.5;
        let dx = px as f32 - cx;
        let dy = py as f32 - cy;
        dx * dx + dy * dy <= r * r
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StatusKind {
    Ready,
    Recording,
    Saving,
    Saved,
    Error,
}

struct UiState {
    recording: bool,
    elapsed_s: f64,
    smooth_level: f32,
    peak_level: f32,
    pulse_phase: f32,
    status_kind: StatusKind,
    status_text: String,
    last_saved: Option<PathBuf>,
    save_dir: PathBuf,
    picking_folder: bool,
    hover: Option<HitTarget>,
    pressed: Option<HitTarget>,
    hits: Vec<HitRect>,
}

impl UiState {
    fn new(save_dir: PathBuf) -> Self {
        Self {
            recording: false,
            elapsed_s: 0.0,
            smooth_level: 0.0,
            peak_level: 0.0,
            pulse_phase: 0.0,
            status_kind: StatusKind::Ready,
            status_text: i18n::tr("Ready — click or press Space to record").to_string(),
            last_saved: None,
            save_dir,
            picking_folder: false,
            hover: None,
            pressed: None,
            hits: Vec::with_capacity(6),
        }
    }

    fn refresh_localized_status(&mut self) {
        match self.status_kind {
            StatusKind::Ready => {
                self.status_text = i18n::tr("Ready — click or press Space to record").to_string();
            }
            StatusKind::Recording => {
                self.status_text =
                    i18n::tr("Recording… click or press Space to stop & save").to_string();
            }
            StatusKind::Saving => {
                self.status_text = i18n::tr("Saving…").to_string();
            }
            StatusKind::Saved => {
                if let Some(ref p) = self.last_saved {
                    let fname = p
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("Recording.wav");
                    self.status_text = format!("{}: {fname}", i18n::tr("Saved"));
                }
            }
            StatusKind::Error => {}
        }
    }

    fn hit_at(&self, px: i32, py: i32) -> Option<HitTarget> {
        self.hits
            .iter()
            .rev()
            .find(|r| r.contains(px, py))
            .map(|r| r.target)
    }
}

#[inline]
fn sp(logical: f32, scale: f32) -> i32 {
    (logical * scale).round() as i32
}

/// Elide `text` in the middle (`head…tail`) so it fits `max_w` per `measure`.
///
/// Used for the save-folder path: the leaf folder name (the part that tells folders
/// apart) stays visible. Biased to keep more of the tail. Never panics on tiny widths.
pub fn elide_middle_with(text: &str, max_w: i32, mut measure: impl FnMut(&str) -> i32) -> String {
    if measure(text) <= max_w {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    // Find the largest kept char count k (k < n) whose `head…tail` fits.
    let build = |k: usize| -> String {
        let tail = k.div_ceil(2) + k / 4;
        let tail = tail.min(k);
        let head = k - tail;
        let mut out: String = chars[..head].iter().collect();
        out.push('…');
        out.extend(chars[n - tail..].iter());
        out
    };
    let (mut lo, mut hi) = (0usize, n.saturating_sub(1));
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if measure(&build(mid)) <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    build(lo)
}

/// Perceptual display level (`0.0..=1.0`) so normal speech animates the VU bar cleanly.
fn rms_to_meter_level(rms: f32) -> f32 {
    if !rms.is_finite() || rms <= 0.0005 {
        return 0.0;
    }
    ((rms * 4.5).powf(0.58)).clamp(0.0, 1.0)
}

#[allow(clippy::too_many_arguments)]
fn draw_centered_text(
    surf: &mut ShmSurface,
    text_engine: &mut Option<TextEngine>,
    center_x: i32,
    baseline_y: i32,
    max_w: i32,
    text: &str,
    logical_px: f32,
    scale: f32,
    role: FontRole,
    color: (u8, u8, u8),
) {
    let Some(eng) = text_engine.as_mut() else {
        return;
    };
    let fitted = eng.elide_right(text, max_w, logical_px, scale, role);
    let w = eng.measure_width(&fitted, logical_px, scale, role);
    let x = center_x - w / 2;
    let _ = surf.draw_text(
        eng,
        x,
        baseline_y,
        x + max_w,
        &fitted,
        logical_px,
        scale,
        role,
        color,
    );
}

fn render_ui(
    surf: &mut ShmSurface,
    text_engine: &mut Option<TextEngine>,
    st: &mut UiState,
    pal: &RecorderPalette,
    scale: f32,
) {
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    if w <= 0 || h <= 0 {
        return;
    }

    st.hits.clear();
    surf.clear(pal.canvas);

    let cx = w / 2;
    let pad_x = sp(14.0, scale);
    let bw = sp(1.0, scale).max(1);

    // -----------------------------------------------------------------------
    // 1. Top area: Live Timer (`00:00.0`) + Status Subtitle
    // -----------------------------------------------------------------------
    let timer_str = format_elapsed(st.elapsed_s);
    let timer_baseline = sp(34.0, scale);
    if let Some(eng) = text_engine.as_mut() {
        let tw = eng.measure_width(&timer_str, 24.0, scale, FontRole::Mono);
        let tx = cx - tw / 2;
        if st.recording {
            let dot_r = (4.0 * scale).max(2.5);
            let dot_cx = (tx - sp(12.0, scale)) as f32;
            let dot_cy = (timer_baseline - sp(8.5, scale)) as f32;
            let pulse_a = 0.55 + 0.45 * (st.pulse_phase * std::f32::consts::TAU).sin().abs();
            draw_circle_aa(surf, dot_cx, dot_cy, dot_r, pal.record_btn, pulse_a);
        }
        surf.draw_text(
            eng,
            tx,
            timer_baseline,
            w - pad_x,
            &timer_str,
            24.0,
            scale,
            FontRole::Mono,
            pal.text,
        );
    }

    let status_color = match st.status_kind {
        StatusKind::Ready | StatusKind::Saving => pal.muted,
        StatusKind::Recording => pal.record_btn,
        StatusKind::Saved => pal.status_saved,
        StatusKind::Error => pal.status_error,
    };
    let status_baseline = sp(53.0, scale);
    draw_centered_text(
        surf,
        text_engine,
        cx,
        status_baseline,
        (w - pad_x * 2).max(16),
        &st.status_text,
        11.2,
        scale,
        FontRole::UiRegular,
        status_color,
    );

    // -----------------------------------------------------------------------
    // 2. Center Hero: ONE BIG Circular Record / Stop Button (~72 logical px)
    // -----------------------------------------------------------------------
    let bottom_bar_h = sp(30.0, scale);
    let bottom_bar_y = h - bottom_bar_h - sp(10.0, scale);
    let feedback_h = sp(22.0, scale);
    let feedback_y = bottom_bar_y - feedback_h - sp(6.0, scale);
    let meter_h = sp(8.0, scale).max(4);
    let meter_y = feedback_y - meter_h - sp(10.0, scale);

    let hero_top = sp(58.0, scale);
    let hero_bot = meter_y - sp(6.0, scale);
    let btn_diam = sp(72.0, scale).min((hero_bot - hero_top).max(sp(52.0, scale)));
    let btn_r = btn_diam as f32 * 0.5;
    let btn_cx = cx as f32;
    let btn_cy = (hero_top + hero_bot) as f32 * 0.5;

    let is_hover = st.hover == Some(HitTarget::Record);
    let is_press = st.pressed == Some(HitTarget::Record);

    // Pulsing outer ring while recording, or crisp subtle hover ring while idle
    if st.recording {
        let wave = 0.5 + 0.5 * (st.pulse_phase * std::f32::consts::TAU).sin();
        let ring_expand = (3.5 + wave * 5.0 + st.smooth_level * 3.5) * scale;
        let ring_alpha = (0.36 - wave * 0.16 + st.smooth_level * 0.14).clamp(0.10, 0.55);
        draw_ring_aa(
            surf,
            btn_cx,
            btn_cy,
            btn_r + ring_expand * 0.5,
            (2.2 * scale).max(1.5),
            pal.record_btn,
            ring_alpha,
        );
        draw_circle_aa(
            surf,
            btn_cx,
            btn_cy,
            btn_r + ring_expand,
            pal.record_btn,
            ring_alpha * 0.22,
        );
    } else if is_hover {
        draw_circle_aa(
            surf,
            btn_cx,
            btn_cy,
            btn_r + (5.0 * scale),
            pal.record_btn,
            0.16,
        );
    }

    let btn_col = if is_press {
        pal.record_press
    } else if is_hover {
        pal.record_hover
    } else {
        pal.record_btn
    };
    draw_circle_aa(surf, btn_cx, btn_cy, btn_r, btn_col, 1.0);

    // Subtle crisp inner highlight rim for tactile polish
    let rim_col = if pal.is_light {
        mix_rgb(btn_col, (255, 255, 255), 0.25)
    } else {
        mix_rgb(btn_col, (255, 255, 255), 0.18)
    };
    draw_ring_aa(
        surf,
        btn_cx,
        btn_cy,
        btn_r - (1.0 * scale),
        (1.0 * scale).max(1.0),
        rim_col,
        0.35,
    );

    // Center glyph: Stop rounded-square when recording, crisp Microphone when idle
    if st.recording {
        let sq = (btn_diam as f32 * 0.34).round() as i32;
        let sx = (btn_cx - sq as f32 * 0.5).round() as i32;
        let sy = (btn_cy - sq as f32 * 0.5).round() as i32;
        let sr = (5.0 * scale).round().max(2.0) as i32;
        fill_rounded_rect(surf, sx, sy, sq, sq, sr, pal.record_ink);
    } else {
        draw_mic_glyph(surf, btn_cx, btn_cy, btn_diam as f32 * 0.50, pal.record_ink);
    }

    st.hits.push(HitRect {
        x: (btn_cx - btn_r).round() as i32,
        y: (btn_cy - btn_r).round() as i32,
        w: btn_diam,
        h: btn_diam,
        target: HitTarget::Record,
        circle: true,
    });

    // -----------------------------------------------------------------------
    // 3. Real-time Horizontal Audio Level / Waveform Meter Bar
    // -----------------------------------------------------------------------
    let meter_pad = sp(24.0, scale);
    let meter_x = meter_pad;
    let meter_w = (w - meter_pad * 2).max(sp(80.0, scale));
    let meter_r = meter_h / 2;

    fill_rounded_rect(surf, meter_x, meter_y, meter_w, meter_h, meter_r, pal.meter_track);
    stroke_rounded_rect(surf, meter_x, meter_y, meter_w, meter_h, meter_r, bw, pal.border);

    let inner_x = meter_x + bw;
    let inner_y = meter_y + bw;
    let inner_w = (meter_w - bw * 2).max(0);
    let inner_h = (meter_h - bw * 2).max(1);
    let inner_r = inner_h / 2;

    if st.smooth_level > 0.005 && inner_w > 2 {
        let fill_w = ((inner_w as f32) * st.smooth_level).round().max(inner_h as f32) as i32;
        let fill_w = fill_w.min(inner_w);
        let fill_col = if st.smooth_level > 0.80 {
            pal.meter_high
        } else if st.smooth_level > 0.52 {
            pal.meter_mid
        } else {
            pal.meter_low
        };
        fill_rounded_rect(surf, inner_x, inner_y, fill_w, inner_h, inner_r, fill_col);
    }

    if st.peak_level > 0.02 && inner_w > 6 {
        let peak_w = sp(2.5, scale).max(2);
        let peak_x = inner_x
            + (((inner_w - peak_w) as f32) * st.peak_level.clamp(0.0, 1.0)).round() as i32;
        let peak_col = if st.peak_level > 0.80 {
            pal.meter_high
        } else {
            pal.action_accent
        };
        fill_rounded_rect(surf, peak_x, inner_y, peak_w, inner_h, peak_w / 2, peak_col);
    }

    // -----------------------------------------------------------------------
    // 4. Post-Save Instant Feedback Row (filename + Play + Open)
    // -----------------------------------------------------------------------
    if let Some(ref saved_path) = st.last_saved {
        if !st.recording {
            let fname = saved_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("Recording.wav");
            let row_x = pad_x;
            let row_r = w - pad_x;
            let gap = sp(6.0, scale);
            let pill_h = sp(20.0, scale);
            let pill_y = feedback_y + (feedback_h - pill_h) / 2;
            let pill_r = ModernTokens::radius_px(999, sp(48.0, scale), pill_h, scale);

            let play_lbl = i18n::tr("Play");
            let open_lbl = i18n::tr("Open");
            let pill_pad_x = sp(14.0, scale);
            let play_w = text_engine
                .as_mut()
                .map(|eng| eng.measure_width(play_lbl, 10.5, scale, FontRole::UiBold) + pill_pad_x)
                .unwrap_or_else(|| sp(44.0, scale))
                .max(sp(44.0, scale));
            let open_w = text_engine
                .as_mut()
                .map(|eng| eng.measure_width(open_lbl, 10.5, scale, FontRole::UiBold) + pill_pad_x)
                .unwrap_or_else(|| sp(46.0, scale))
                .max(sp(46.0, scale));
            let open_x = row_r - open_w;
            let play_x = open_x - gap - play_w;

            // Left: green dot + elided saved filename
            let dot_r = (3.0 * scale).max(2.0);
            let dot_x = (row_x + sp(4.0, scale)) as f32;
            let dot_y = (feedback_y + feedback_h / 2) as f32;
            draw_circle_aa(surf, dot_x, dot_y, dot_r, pal.status_saved, 1.0);

            let text_x = row_x + sp(12.0, scale);
            let max_name_w = (play_x - gap - text_x).max(sp(24.0, scale));
            if let Some(eng) = text_engine.as_mut() {
                let (asc, desc, _) = eng.line_metrics(10.8, scale, FontRole::UiRegular);
                let baseline = feedback_y + (feedback_h + asc - desc) / 2;
                let fitted = eng.elide_right(fname, max_name_w, 10.8, scale, FontRole::UiRegular);
                surf.draw_text(
                    eng,
                    text_x,
                    baseline,
                    play_x - gap,
                    &fitted,
                    10.8,
                    scale,
                    FontRole::UiRegular,
                    pal.text,
                );
            }

            // Action pills: `Play` and `Open`
            for (bx, bw_btn, label, target) in [
                (play_x, play_w, play_lbl, HitTarget::Play),
                (open_x, open_w, open_lbl, HitTarget::Open),
            ] {
                let hov = st.hover == Some(target);
                let prs = st.pressed == Some(target);
                let bg = if prs {
                    mix_rgb(pal.btn_hover, pal.action_accent, 0.25)
                } else if hov {
                    pal.btn_hover
                } else {
                    pal.card
                };
                let bdr = if hov { pal.action_accent } else { pal.border_strong };
                let ink = theme::ensure_visible_on_bg(pal.action_accent, bg, 4.5);
                fill_rounded_rect(surf, bx, pill_y, bw_btn, pill_h, pill_r, bg);
                stroke_rounded_rect(surf, bx, pill_y, bw_btn, pill_h, pill_r, bw, bdr);
                if let Some(eng) = text_engine.as_mut() {
                    let (asc, desc, _) = eng.line_metrics(10.5, scale, FontRole::UiBold);
                    let lw = eng.measure_width(label, 10.5, scale, FontRole::UiBold);
                    let lx = bx + (bw_btn - lw) / 2;
                    let ly = pill_y + (pill_h + asc - desc) / 2;
                    surf.draw_text(
                        eng,
                        lx,
                        ly,
                        bx + bw_btn - sp(2.0, scale),
                        label,
                        10.5,
                        scale,
                        FontRole::UiBold,
                        ink,
                    );
                }
                st.hits.push(HitRect {
                    x: bx,
                    y: pill_y,
                    w: bw_btn,
                    h: pill_h,
                    target,
                    circle: false,
                });
            }
        } else {
            let cap_y = feedback_y + sp(14.0, scale);
            draw_centered_text(
                surf,
                text_engine,
                cx,
                cap_y,
                (w - pad_x * 2).max(16),
                i18n::tr("48 kHz · 16-bit Mono WAV · Click Stop to save immediately"),
                10.2,
                scale,
                FontRole::UiRegular,
                pal.muted,
            );
        }
    } else {
        let cap_y = feedback_y + sp(14.0, scale);
        let caption = if st.recording {
            i18n::tr("48 kHz · 16-bit Mono WAV · Click Stop to save immediately")
        } else {
            i18n::tr("48 kHz · 16-bit Mono WAV · 1-click record & auto-save")
        };
        draw_centered_text(
            surf,
            text_engine,
            cx,
            cap_y,
            (w - pad_x * 2).max(16),
            caption,
            10.2,
            scale,
            FontRole::UiRegular,
            pal.muted,
        );
    }

    // -----------------------------------------------------------------------
    // 5. Bottom Persistent Save Path Bar (`~/Recordings` + `Change folder…`)
    // -----------------------------------------------------------------------
    let bar_x = pad_x;
    let bar_w = (w - pad_x * 2).max(sp(120.0, scale));
    let bar_r = ModernTokens::radius_px(8, bar_w, bottom_bar_h, scale);
    fill_rounded_rect(surf, bar_x, bottom_bar_y, bar_w, bottom_bar_h, bar_r, pal.card);
    stroke_rounded_rect(surf, bar_x, bottom_bar_y, bar_w, bottom_bar_h, bar_r, bw, pal.border);

    let cf_label = if st.picking_folder {
        i18n::tr("Choosing…")
    } else {
        i18n::tr("Change folder…")
    };
    let cf_pad_x = sp(9.0, scale);
    let cf_text_w = text_engine
        .as_mut()
        .map(|eng| eng.measure_width(cf_label, 10.5, scale, FontRole::UiBold))
        .unwrap_or_else(|| sp(84.0, scale));
    let cf_w = (cf_text_w + cf_pad_x * 2).min((bar_w * 2 / 3).max(sp(72.0, scale)));
    let cf_h = bottom_bar_h - sp(6.0, scale);
    let cf_x = bar_x + bar_w - cf_w - sp(3.0, scale);
    let cf_y = bottom_bar_y + sp(3.0, scale);
    let cf_r = ModernTokens::radius_px(6, cf_w, cf_h, scale);

    let cf_hov = st.hover == Some(HitTarget::ChangeFolder);
    let cf_prs = st.pressed == Some(HitTarget::ChangeFolder);
    let cf_bg = if cf_prs {
        mix_rgb(pal.btn_hover, pal.action_accent, 0.20)
    } else if cf_hov {
        pal.btn_hover
    } else {
        pal.btn_bg
    };
    let cf_bdr = if cf_hov {
        pal.action_accent
    } else {
        pal.border_strong
    };
    let cf_ink = theme::ensure_visible_on_bg(pal.btn_text, cf_bg, 4.5);

    fill_rounded_rect(surf, cf_x, cf_y, cf_w, cf_h, cf_r, cf_bg);
    stroke_rounded_rect(surf, cf_x, cf_y, cf_w, cf_h, cf_r, bw, cf_bdr);

    if let Some(eng) = text_engine.as_mut() {
        let (asc, desc, _) = eng.line_metrics(10.5, scale, FontRole::UiBold);
        let fitted = eng.elide_right(cf_label, cf_w - sp(6.0, scale), 10.5, scale, FontRole::UiBold);
        let lw = eng.measure_width(&fitted, 10.5, scale, FontRole::UiBold);
        let lx = cf_x + (cf_w - lw) / 2;
        let ly = cf_y + (cf_h + asc - desc) / 2;
        surf.draw_text(
            eng,
            lx,
            ly,
            cf_x + cf_w - sp(3.0, scale),
            &fitted,
            10.5,
            scale,
            FontRole::UiBold,
            cf_ink,
        );
    }

    st.hits.push(HitRect {
        x: cf_x,
        y: cf_y,
        w: cf_w,
        h: cf_h,
        target: HitTarget::ChangeFolder,
        circle: false,
    });

    // Folder icon + shortened save folder path on the left side of the bottom bar
    let icon_sz = sp(12.0, scale).max(8);
    let icon_x = bar_x + sp(8.0, scale);
    let icon_y = bottom_bar_y + (bottom_bar_h - icon_sz) / 2;
    draw_folder_glyph(surf, icon_x, icon_y, icon_sz, pal.action_accent);

    let path_x = icon_x + icon_sz + sp(6.0, scale);
    let max_path_w = (cf_x - sp(8.0, scale) - path_x).max(sp(24.0, scale));
    let display_dir = shorten_home_path(&st.save_dir);
    if let Some(eng) = text_engine.as_mut() {
        let (asc, desc, _) = eng.line_metrics(10.8, scale, FontRole::UiRegular);
        let ly = bottom_bar_y + (bottom_bar_h + asc - desc) / 2;
        let fitted = elide_middle_with(&display_dir, max_path_w, |t| {
            eng.measure_width(t, 10.8, scale, FontRole::UiRegular)
        });
        surf.draw_text(
            eng,
            path_x,
            ly,
            cf_x - sp(6.0, scale),
            &fitted,
            10.8,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
    }
}

// ---------------------------------------------------------------------------
// Offscreen `--shot` renderer
// ---------------------------------------------------------------------------

fn render_shot(
    out_path: &Path,
    theme_override: Option<bool>,
    shot_state: Option<&str>,
    cfg: &RecorderConfig,
) -> i32 {
    let scale = detect_scale_strict(None, 0);
    let w = (DEFAULT_W * scale).round().max(1.0) as u32;
    let h = (DEFAULT_H * scale).round().max(1.0) as u32;

    let snap = theme::current_theme();
    let is_light = theme_override.unwrap_or(snap.apps_mode == theme::ThemeMode::Light);
    let tok = ModernTokens::from_mode_accent(is_light, &snap.accent);
    let pal = RecorderPalette::from_tokens(&tok);

    let mut surf = ShmSurface::new_offscreen(w, h);
    let mut text_engine = TextEngine::new(None);
    let mut st = UiState::new(PathBuf::from(&cfg.save_dir));

    match shot_state.unwrap_or("idle") {
        "recording" => {
            st.recording = true;
            st.elapsed_s = 12.4;
            st.smooth_level = 0.62;
            st.peak_level = 0.84;
            st.pulse_phase = 0.25;
            st.status_kind = StatusKind::Recording;
            st.status_text = i18n::tr("Recording… click or press Space to stop & save").to_string();
        }
        "saved" => {
            let demo_file = st.save_dir.join("Recording_2026-12-02_22-25-01.wav");
            st.elapsed_s = 8.3;
            st.status_kind = StatusKind::Saved;
            st.status_text = format!(
                "{}: Recording_2026-12-02_22-25-01.wav",
                i18n::tr("Saved")
            );
            st.last_saved = Some(demo_file);
        }
        _ => {}
    }

    render_ui(&mut surf, &mut text_engine, &mut st, &pal, scale);
    match surf.save_png(out_path) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{APP_NAME}: failed to save shot {}: {e}", out_path.display());
            1
        }
    }
}

// ---------------------------------------------------------------------------
// Interactive X11 GUI Event Loop
// ---------------------------------------------------------------------------

fn run_gui(theme_override: Option<bool>, cfg_file: &Path) -> i32 {
    install_signals();

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP_NAME}: cannot connect to X11 display: {e}");
            return 1;
        }
    };

    let scale = detect_scale_strict(Some(&conn), screen_num);
    let init_w = (DEFAULT_W * scale).round().max(1.0) as u32;
    let init_h = (DEFAULT_H * scale).round().max(1.0) as u32;
    let min_w = (MIN_W * scale).round().max(1.0) as u32;
    let min_h = (MIN_H * scale).round().max(1.0) as u32;

    let screen = &conn.setup().roots[screen_num];
    let fallback_rect = Rect {
        x: 0,
        y: 0,
        width: i32::from(screen.width_in_pixels),
        height: i32::from(screen.height_in_pixels),
    };
    let wa = x11::workarea(&conn, screen.root, fallback_rect);
    let raw_x = wa.x + (wa.width - init_w as i32) / 2;
    let raw_y = wa.y + (wa.height - init_h as i32) / 2;
    let (win_x, win_y, clamped_w, clamped_h) = window_geom::clamp_client_to_workarea(
        &conn,
        screen_num,
        raw_x,
        raw_y,
        init_w,
        init_h,
        min_w,
        min_h,
    );

    let event_mask = EventMask::EXPOSURE
        | EventMask::STRUCTURE_NOTIFY
        | EventMask::KEY_PRESS
        | EventMask::KEY_RELEASE
        | EventMask::FOCUS_CHANGE
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::LEAVE_WINDOW;

    let zwin = match window_geom::create_zero_flicker_window(
        &conn,
        screen_num,
        win_x,
        win_y,
        clamped_w,
        clamped_h,
        min_w,
        min_h,
        None,
        event_mask,
    ) {
        Ok(z) => z,
        Err(e) => {
            eprintln!("{APP_NAME}: window creation failed: {e}");
            return 1;
        }
    };

    window_geom::set_wm_class(&conn, zwin.window, APP_NAME, APP_NAME);
    window_geom::set_window_title(&conn, zwin.window, i18n::tr("Voice Recorder"));
    apply_mic_window_icon(&conn, zwin.window);

    let wake = match WakePipe::new() {
        Ok(w) => Arc::new(w),
        Err(e) => {
            eprintln!("{APP_NAME}: {e}");
            return 1;
        }
    };

    let (bg_tx, bg_rx) = mpsc::channel::<BgEvent>();
    let mut cfg = load_config_from(cfg_file);
    let mut st = UiState::new(PathBuf::from(&cfg.save_dir));
    let mut capture: Option<ActiveCapture> = None;

    let mut surf = ShmSurface::new(&conn);
    surf.ensure_size(&conn, clamped_w, clamped_h);
    let mut text_engine = TextEngine::new(None);
    let mut cursors = CursorManager::new(&conn, screen_num, scale);
    let phys_keys = PhysicalKeys::from_connection(&conn);

    let resolve_palette = || -> RecorderPalette {
        let tok = match theme_override {
            Some(is_light) => {
                let snap = theme::current_theme();
                ModernTokens::from_mode_accent(is_light, &snap.accent)
            }
            None => ModernTokens::current(ThemeTarget::Apps),
        };
        RecorderPalette::from_tokens(&tok)
    };
    let mut pal = resolve_palette();

    let theme_path = theme::theme_file();
    let fonts_path = theme::fonts_file();
    let locale_path = i18n::locale_file();
    // Theme / font / locale changes arrive through inotify (zero idle wakeups); without inotify
    // fall back to a 400 ms signature poll.
    let mut watcher = FileWatcher::new(&[
        theme_path.clone(),
        fonts_path.clone(),
        locale_path.clone(),
    ])
    .ok();
    let mut theme_sig = config::signature(&theme_path);
    let mut fonts_sig = config::signature(&fonts_path);
    let mut locale_sig = config::signature(&locale_path);
    let mut last_sig_check = Instant::now();
    let mut last_frame_t = Instant::now();
    let mut rec_start_t = Instant::now();

    // Paint initial frame before mapping to eliminate any white/black flash on uncomposited X11
    render_ui(&mut surf, &mut text_engine, &mut st, &pal, scale);
    let _ = conn.map_window(zwin.window);
    let _ = surf.present(&conn, zwin.window, zwin.gc, zwin.depth);
    let _ = conn.flush();

    let mut cur_w = clamped_w;
    let mut cur_h = clamped_h;
    let mut running = true;
    let mut need_redraw = false;

    let xfd = conn.stream().as_raw_fd();
    let mut key_repeat = KeyRepeatFilter::default();

    let toggle_recording = |st: &mut UiState,
                            capture: &mut Option<ActiveCapture>,
                            rec_start_t: &mut Instant,
                            bg_tx: &mpsc::Sender<BgEvent>,
                            wake: &Arc<WakePipe>| {
        if let Some(cap) = capture.as_ref() {
            // 1-click Stop & Save!
            st.status_kind = StatusKind::Saving;
            st.status_text = i18n::tr("Saving…").to_string();
            cap.request_stop();
        } else {
            // 1-click Start Recording!
            match ActiveCapture::start(st.save_dir.clone(), bg_tx.clone(), Arc::clone(wake)) {
                Ok(cap) => {
                    *capture = Some(cap);
                    *rec_start_t = Instant::now();
                    st.recording = true;
                    st.elapsed_s = 0.0;
                    st.smooth_level = 0.0;
                    st.peak_level = 0.0;
                    st.pulse_phase = 0.0;
                    st.status_kind = StatusKind::Recording;
                    st.status_text =
                        i18n::tr("Recording… click or press Space to stop & save").to_string();
                }
                Err(e) => {
                    st.recording = false;
                    st.status_kind = StatusKind::Error;
                    st.status_text = e;
                }
            }
        }
    };

    while running && !STOP.load(Ordering::SeqCst) {
        // 1. Drain background events (capture finish, folder picker result)
        while let Ok(ev) = bg_rx.try_recv() {
            match ev {
                BgEvent::RecordingFinished(res) => {
                    if let Some(mut cap) = capture.take() {
                        cap.stop_and_join();
                    }
                    st.recording = false;
                    st.smooth_level = 0.0;
                    st.peak_level = 0.0;
                    match res {
                        Ok(saved_path) => {
                            let fname = saved_path
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("Recording.wav")
                                .to_string();
                            st.status_kind = StatusKind::Saved;
                            st.status_text = format!("{}: {fname}", i18n::tr("Saved"));
                            st.last_saved = Some(saved_path);
                        }
                        Err(e) => {
                            st.status_kind = StatusKind::Error;
                            st.status_text = e;
                        }
                    }
                    need_redraw = true;
                }
                BgEvent::StatusNotice(msg) => {
                    st.status_kind = StatusKind::Error;
                    st.status_text = msg;
                    need_redraw = true;
                }
                BgEvent::FolderPicked(opt_dir) => {
                    st.picking_folder = false;
                    if let Some(dir) = opt_dir {
                        st.save_dir = dir.clone();
                        cfg.save_dir = dir.to_string_lossy().into_owned();
                        if !automation_blocks_real_write() {
                            if let Err(e) = save_config_to(cfg_file, &cfg) {
                                st.status_kind = StatusKind::Error;
                                st.status_text = if i18n::current_locale() == "en" {
                                    format!("Could not save folder: {e}")
                                } else {
                                    format!("{}: {e}", i18n::tr("Saving failed"))
                                };
                            }
                        }
                    }
                    need_redraw = true;
                }
            }
        }

        // 2. Drain X11 events
        let mut expose_rects: Vec<(i32, i32, i32, i32)> = Vec::new();
        loop {
            let event = match conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(e) => {
                    // X server gone (log-out / crash): exit instead of spinning on a dead fd
                    eprintln!("{APP_NAME}: X11 connection lost: {e}");
                    running = false;
                    break;
                }
            };
            match event {
                Event::DestroyNotify(ev) if ev.window == zwin.window => {
                    running = false;
                }
                Event::FocusOut(_) => key_repeat.reset(),
                Event::KeyRelease(ev) => key_repeat.release(ev.detail, ev.time),
                Event::Expose(ev) => {
                    expose_rects.push((
                        i32::from(ev.x),
                        i32::from(ev.y),
                        i32::from(ev.width),
                        i32::from(ev.height),
                    ));
                }
                Event::ConfigureNotify(ev) => {
                    let nw = u32::from(ev.width).max(1);
                    let nh = u32::from(ev.height).max(1);
                    if nw != cur_w || nh != cur_h {
                        cur_w = nw;
                        cur_h = nh;
                        surf.ensure_size(&conn, cur_w, cur_h);
                        need_redraw = true;
                    }
                }
                Event::MotionNotify(ev) => {
                    let hit = st.hit_at(i32::from(ev.event_x), i32::from(ev.event_y));
                    if hit != st.hover {
                        st.hover = hit;
                        let kind = if hit.is_some() {
                            CursorKind::Pointer
                        } else {
                            CursorKind::Arrow
                        };
                        cursors.set(&conn, zwin.window, kind);
                        need_redraw = true;
                    }
                }
                Event::LeaveNotify(_) => {
                    if st.hover.is_some() || st.pressed.is_some() {
                        st.hover = None;
                        st.pressed = None;
                        cursors.set(&conn, zwin.window, CursorKind::Arrow);
                        need_redraw = true;
                    }
                }
                Event::ButtonPress(ev) if ev.detail == 1 => {
                    let hit = st.hit_at(i32::from(ev.event_x), i32::from(ev.event_y));
                    if hit != st.pressed {
                        st.pressed = hit;
                        need_redraw = true;
                    }
                }
                Event::ButtonRelease(ev) if ev.detail == 1 => {
                    let hit = st.hit_at(i32::from(ev.event_x), i32::from(ev.event_y));
                    let was_pressed = st.pressed.take();
                    if was_pressed.is_some() && was_pressed == hit {
                        match hit {
                            Some(HitTarget::Record) => {
                                toggle_recording(&mut st, &mut capture, &mut rec_start_t, &bg_tx, &wake);
                            }
                            Some(HitTarget::Play) => {
                                if let Some(ref p) = st.last_saved {
                                    if let Err(e) = spawn_playback(p) {
                                        st.status_kind = StatusKind::Error;
                                        st.status_text = e;
                                    }
                                }
                            }
                            Some(HitTarget::Open) => {
                                if let Some(ref p) = st.last_saved {
                                    if let Err(e) = spawn_open_in_explorer(p) {
                                        st.status_kind = StatusKind::Error;
                                        st.status_text = e;
                                    }
                                }
                            }
                            Some(HitTarget::ChangeFolder) if !st.picking_folder => {
                                st.picking_folder = true;
                                let cur = st.save_dir.clone();
                                let tx_c = bg_tx.clone();
                                let wake_c = Arc::clone(&wake);
                                let _ = thread::Builder::new()
                                    .name("nfua-rec-pick".to_string())
                                    .spawn(move || {
                                        let chosen = pick_folder_blocking(&cur);
                                        let _ = tx_c.send(BgEvent::FolderPicked(chosen));
                                        wake_c.wake();
                                    });
                            }
                            Some(HitTarget::ChangeFolder) | None => {}
                        }
                    }
                    need_redraw = true;
                }
                Event::KeyPress(ev) => {
                    let sym = phys_keys.group0_keysym(ev.detail);
                    let ctrl = ev.state.contains(KeyButMask::CONTROL);
                    let genuine = key_repeat.press(ev.detail, ev.time);
                    if sym == XK_SPACE || sym == XK_RETURN || sym == XK_KP_ENTER {
                        if !genuine {
                            continue;
                        }
                        toggle_recording(&mut st, &mut capture, &mut rec_start_t, &bg_tx, &wake);
                        need_redraw = true;
                    } else if sym == XK_ESCAPE
                        || (ctrl && (sym == XK_Q_LOWER || sym == XK_Q_UPPER))
                    {
                        running = false;
                    }
                }
                Event::ClientMessage(ev)
                    if ev.type_ == zwin.wm_protocols
                        && ev.data.as_data32()[0] == zwin.wm_delete_window =>
                {
                    running = false;
                }
                _ => {}
            }
        }

        if !running || STOP.load(Ordering::SeqCst) {
            break;
        }

        // 3. Live animation tick when recording (timer, RMS smoothing, peak hold, pulsing ring)
        let now = Instant::now();
        let dt = now.duration_since(last_frame_t).as_secs_f32().clamp(0.001, 0.1);
        last_frame_t = now;

        if let Some(ref cap) = capture {
            if !paths::in_test() && lockwatch::is_session_locked() {
                st.status_kind = StatusKind::Saving;
                st.status_text = "Stopping (screen locked)…".to_string();
                cap.request_stop();
            }
            let pcm_elapsed = cap.elapsed_seconds();
            let wall_elapsed = rec_start_t.elapsed().as_secs_f64();
            // Use audio sample clock once samples arrive, wall clock during initial startup
            st.elapsed_s = if pcm_elapsed > 0.05 {
                pcm_elapsed
            } else {
                wall_elapsed
            };

            let target = rms_to_meter_level(cap.current_rms());
            if target >= st.smooth_level {
                st.smooth_level += (target - st.smooth_level) * (dt * 24.0).min(1.0);
            } else {
                st.smooth_level += (target - st.smooth_level) * (dt * 10.0).min(1.0);
            }
            if st.smooth_level >= st.peak_level {
                st.peak_level = st.smooth_level;
            } else {
                st.peak_level = (st.peak_level - dt * 0.45).max(st.smooth_level);
            }
            st.pulse_phase = (st.pulse_phase + dt * 0.85) % 1.0;
            need_redraw = true;
        }

        // 4. Live theme / font smoothing watcher (inotify, or a 400 ms poll without it)
        let watch_hit = watcher
            .as_mut()
            .is_some_and(|w| !w.drain_changes().is_empty());
        if watch_hit
            || (watcher.is_none() && last_sig_check.elapsed() >= Duration::from_millis(400))
        {
            last_sig_check = Instant::now();
            let nt = config::signature(&theme_path);
            if nt != theme_sig {
                theme_sig = nt;
                pal = resolve_palette();
                need_redraw = true;
            }
            let nf = config::signature(&fonts_path);
            if nf != fonts_sig {
                fonts_sig = nf;
                if let Some(ref mut eng) = text_engine {
                    eng.reload_smoothing();
                }
                need_redraw = true;
            }
            let nl = config::signature(&locale_path);
            if nl != locale_sig {
                locale_sig = nl;
                let _ = i18n::reload_active_locale();
                window_geom::set_window_title(&conn, zwin.window, i18n::tr("Voice Recorder"));
                st.refresh_localized_status();
                need_redraw = true;
            }
        }

        if !running || STOP.load(Ordering::SeqCst) {
            break;
        }

        // 5. Present updated frame (or dirty Expose rects)
        if need_redraw {
            render_ui(&mut surf, &mut text_engine, &mut st, &pal, scale);
            let _ = surf.present(&conn, zwin.window, zwin.gc, zwin.depth);
            need_redraw = false;
        } else if !expose_rects.is_empty() {
            for (rx, ry, rw, rh) in expose_rects {
                let _ = surf.present_rect(&conn, zwin.window, zwin.gc, zwin.depth, rx, ry, rw, rh);
            }
            let _ = conn.flush();
        }

        if !running || STOP.load(Ordering::SeqCst) {
            break;
        }

        // 6. Sleep on X11 FD + wake pipe + inotify (no timeout at all when idle with inotify,
        //    ~50 fps while recording)
        let timeout_ms: libc::c_int = if st.recording {
            20
        } else if watcher.is_some() {
            -1
        } else {
            400
        };
        let watch_fd = watcher.as_ref().map_or(-1, FileWatcher::as_raw_fd);
        let mut pfds = [
            libc::pollfd {
                fd: xfd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake.read_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            // A negative fd is ignored by poll(2)
            libc::pollfd {
                fd: watch_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let _ = conn.flush();
        unsafe {
            let _ = libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
        }
        if (pfds[1].revents & libc::POLLIN) != 0 {
            wake.drain();
        }
    }

    // Clean shutdown: stop & reap any active capture child so zero zombies ever survive!
    if let Some(mut cap) = capture.take() {
        cap.stop_and_join();
    }
    cursors.release(&conn);
    surf.release(&conn);
    let _ = conn.destroy_window(zwin.window);
    let _ = conn.flush();
    0
}

// ---------------------------------------------------------------------------
// CLI Dispatch & Multi-Call Entrypoints
// ---------------------------------------------------------------------------

fn print_help() {
    println!(
        "Voice Recorder — 1-button quick audio recorder for NFUA OS\n\n\
         Usage:\n  \
           nfua-recorder                       Open the 1-button voice recorder\n  \
           nfua-recorder --status              Print JSON status and settings\n  \
           nfua-recorder --get save_dir        Print configured save folder as JSON\n  \
           nfua-recorder --set save_dir=PATH   Persist default recording folder\n  \
           nfua-recorder --shot FILE           Render a PNG preview and exit\n  \
           nfua-recorder --shot-state STATE    Preview state: idle|recording|saved\n  \
           nfua-recorder --theme dark|light    Override theme mode\n  \
           nfua-recorder --help                Show this help"
    );
}

/// Multi-call entrypoint for `nfua-shell-bin` and standalone binary.
pub fn run_entry(args: &[String]) -> i32 {
    let _ = i18n::reload_active_locale();
    // Tolerate callers passing argv[0] or already-skipped args
    let args = match args.first() {
        Some(first)
            if !first.starts_with('-')
                && (first.contains('/')
                    || first == "nfua-recorder"
                    || first == "nfua-recorder-rs"
                    || first == "nfua-shell-bin") =>
        {
            &args[1..]
        }
        _ => args,
    };

    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return 0;
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("nfua-recorder-rs {}", env!("CARGO_PKG_VERSION"));
        return 0;
    }

    let cfg_file = config_path();
    let mut cfg = load_config_from(&cfg_file);

    // `--status`
    if args.iter().any(|a| a == "--status") {
        let snap = theme::current_theme();
        let save_p = PathBuf::from(&cfg.save_dir);
        let obj = json!({
            "app": APP_NAME,
            "save_dir": cfg.save_dir,
            "save_dir_display": shorten_home_path(&save_p),
            "config_path": cfg_file.to_string_lossy(),
            "theme": snap.apps_mode.as_str(),
            "accent": snap.accent,
            "audio_backend": detected_audio_backend(),
            "sample_rate": SAMPLE_RATE,
            "channels": CHANNELS,
            "bits_per_sample": BITS_PER_SAMPLE,
            "in_automation": paths::in_automation(),
        });
        println!("{}", serde_json::to_string(&obj).unwrap_or_default());
        return 0;
    }

    // `--get KEY`
    if let Some(pos) = args.iter().position(|a| a == "--get") {
        let Some(key) = args.get(pos + 1) else {
            eprintln!("{APP_NAME}: --get requires a key (e.g. save_dir)");
            return 2;
        };
        if key == "save_dir" {
            println!("{}", serde_json::to_string(&cfg.save_dir).unwrap_or_default());
            return 0;
        }
        eprintln!("{APP_NAME}: unknown key: {key}");
        return 1;
    }

    // `--set save_dir=/path` or `--set save_dir /path`
    if let Some(pos) = args.iter().position(|a| a == "--set") {
        let Some(arg1) = args.get(pos + 1) else {
            eprintln!("{APP_NAME}: --set requires KEY=VALUE or KEY VALUE");
            return 2;
        };
        let (key, val_raw) = if let Some((k, v)) = arg1.split_once('=') {
            (k, v)
        } else if let Some(v) = args.get(pos + 2) {
            (arg1.as_str(), v.as_str())
        } else {
            eprintln!("{APP_NAME}: --set requires KEY=VALUE or KEY VALUE");
            return 2;
        };
        if key != "save_dir" {
            eprintln!("{APP_NAME}: unknown key: {key}");
            return 1;
        }
        let cleaned = val_raw.trim().trim_matches('"');
        if cleaned.is_empty() {
            eprintln!("{APP_NAME}: save_dir cannot be empty");
            return 2;
        }
        if automation_blocks_real_write() {
            eprintln!("{APP_NAME}: refusing to modify live config from an automated session");
            return 3;
        }
        let expanded = absolute_save_dir(cleaned);
        cfg.save_dir = expanded.to_string_lossy().into_owned();
        if let Err(e) = save_config_to(&cfg_file, &cfg) {
            eprintln!("{APP_NAME}: failed to save config: {e}");
            return 1;
        }
        println!("{}", serde_json::to_string(&cfg.save_dir).unwrap_or_default());
        return 0;
    }

    // Parse GUI / `--shot` flags
    let mut theme_override: Option<bool> = None;
    let mut shot_path: Option<PathBuf> = None;
    let mut shot_state: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--theme" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("{APP_NAME}: --theme requires dark or light");
                    return 2;
                };
                theme_override = match v.to_ascii_lowercase().as_str() {
                    "light" => Some(true),
                    "dark" => Some(false),
                    other => {
                        eprintln!("{APP_NAME}: invalid theme '{other}' (expected dark or light)");
                        return 2;
                    }
                };
                i += 2;
            }
            "--shot" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("{APP_NAME}: --shot requires an output PNG file path");
                    return 2;
                };
                shot_path = Some(PathBuf::from(v));
                i += 2;
            }
            "--shot-state" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("{APP_NAME}: --shot-state requires idle|recording|saved");
                    return 2;
                };
                shot_state = Some(v.to_ascii_lowercase());
                i += 2;
            }
            other => {
                eprintln!("{APP_NAME}: unknown argument '{other}' (try --help)");
                return 2;
            }
        }
    }

    if let Some(out) = shot_path {
        return render_shot(&out, theme_override, shot_state.as_deref(), &cfg);
    }

    run_gui(theme_override, &cfg_file)
}

/// Convert OS arguments to `String`s without panicking on invalid UTF-8
/// (`std::env::args()` would abort the whole app on such an argument).
pub fn lossy_args<I: IntoIterator<Item = std::ffi::OsString>>(it: I) -> Vec<String> {
    it.into_iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

/// Standard `nfua-shell-bin` applet entrypoint adapter.
pub fn __nfua_applet_main() -> ExitCode {
    let code = run_entry(&lossy_args(env::args_os().skip(1)));
    ExitCode::from(code.clamp(0, 255) as u8)
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_common_rs::modern_ui::ModernPaletteId;

    struct TestLocaleGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        prev_code: String,
    }

    impl Drop for TestLocaleGuard {
        fn drop(&mut self) {
            let _ = i18n::set_active_locale(&self.prev_code);
        }
    }

    fn test_locale_guard(code: &str) -> TestLocaleGuard {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_code = i18n::active_locale();
        let _ = i18n::set_active_locale(code);
        TestLocaleGuard {
            _lock: lock,
            prev_code,
        }
    }

    fn unique_test_dir(tag: &str) -> PathBuf {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "nfua-recorder-test-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create isolated test dir");
        dir
    }

    #[test]
    fn test_wav_header_and_pcm_roundtrip() {
        // Generate 480 samples (10 ms @ 48 kHz) of a crisp 1 kHz sine wave
        let sample_count = 480usize;
        let mut pcm = Vec::with_capacity(sample_count * 2);
        for i in 0..sample_count {
            let phase = 2.0 * std::f64::consts::PI * 1000.0 * (i as f64) / f64::from(SAMPLE_RATE);
            let sample = (phase.sin() * 24_000.0).round() as i16;
            pcm.extend_from_slice(&sample.to_le_bytes());
        }

        let wav = encode_wav_s16le(&pcm, SAMPLE_RATE);
        assert_eq!(wav.len(), 44 + pcm.len());
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(
            u32::from_le_bytes([wav[4], wav[5], wav[6], wav[7]]),
            36 + pcm.len() as u32
        );
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(u32::from_le_bytes([wav[16], wav[17], wav[18], wav[19]]), 16);
        assert_eq!(u16::from_le_bytes([wav[20], wav[21]]), 1); // PCM
        assert_eq!(u16::from_le_bytes([wav[22], wav[23]]), 1); // Mono
        assert_eq!(
            u32::from_le_bytes([wav[24], wav[25], wav[26], wav[27]]),
            48_000
        );
        assert_eq!(
            u32::from_le_bytes([wav[28], wav[29], wav[30], wav[31]]),
            96_000
        ); // byte_rate = 48000 * 1 * 2
        assert_eq!(u16::from_le_bytes([wav[32], wav[33]]), 2); // block_align
        assert_eq!(u16::from_le_bytes([wav[34], wav[35]]), 16); // bits_per_sample
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(
            u32::from_le_bytes([wav[40], wav[41], wav[42], wav[43]]),
            pcm.len() as u32
        );
        assert_eq!(&wav[44..], pcm.as_slice());

        // Verify atomic disk roundtrip
        let dir = unique_test_dir("wav");
        let wav_path = dir.join("roundtrip.wav");
        write_wav_atomic(&wav_path, &pcm, SAMPLE_RATE).expect("atomic wav write");
        let on_disk = fs::read(&wav_path).expect("read wav back");
        assert_eq!(on_disk, wav);

        // Verify odd trailing byte is truncated cleanly to even 16-bit alignment
        let mut odd_pcm = pcm.clone();
        odd_pcm.push(0xAB);
        let aligned_wav = encode_wav_s16le(&odd_pcm, SAMPLE_RATE);
        assert_eq!(aligned_wav.len(), 44 + pcm.len());
        assert_eq!(&aligned_wav[44..], pcm.as_slice());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_config_save_dir_persists_forever() {
        let dir = unique_test_dir("cfg");
        let cfg_file = dir.join("recorder").join("config.json");

        // Missing config file falls back cleanly to default ~/Recordings
        let initial = load_config_from(&cfg_file);
        assert_eq!(
            PathBuf::from(&initial.save_dir),
            default_save_dir()
        );

        // Persist a custom folder and verify reload
        let custom_dir = dir.join("my_voice_notes");
        let cfg = RecorderConfig {
            save_dir: custom_dir.to_string_lossy().into_owned(),
        };
        save_config_to(&cfg_file, &cfg).expect("save custom save_dir");
        assert!(cfg_file.is_file());

        let raw_text = fs::read_to_string(&cfg_file).expect("read config json");
        let parsed: Value = serde_json::from_str(&raw_text).expect("valid json");
        assert_eq!(
            parsed.get("save_dir").and_then(Value::as_str),
            Some(custom_dir.to_string_lossy().as_ref())
        );

        let reloaded = load_config_from(&cfg_file);
        assert_eq!(reloaded, cfg);

        // Update again and ensure atomic overwrite persists
        let updated_dir = dir.join("podcasts_archive");
        let cfg2 = RecorderConfig {
            save_dir: updated_dir.to_string_lossy().into_owned(),
        };
        save_config_to(&cfg_file, &cfg2).expect("update save_dir");
        let reloaded2 = load_config_from(&cfg_file);
        assert_eq!(reloaded2, cfg2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_rms_level_calculation() {
        // Empty and silence -> exact 0.0
        assert_eq!(pcm_s16le_rms(&[]), 0.0);
        let silence = vec![0u8; 960 * 2];
        assert_eq!(pcm_s16le_rms(&silence), 0.0);

        // Full-scale sine wave over exact integer cycles -> ~1/sqrt(2) (~0.7071)
        let n = 4800usize; // 100 exact cycles of 1 kHz at 48 kHz
        let mut sine_pcm = Vec::with_capacity(n * 2);
        for i in 0..n {
            let theta = 2.0 * std::f64::consts::PI * 1000.0 * (i as f64) / f64::from(SAMPLE_RATE);
            let s = (theta.sin() * 32767.0).round() as i16;
            sine_pcm.extend_from_slice(&s.to_le_bytes());
        }
        let rms = pcm_s16le_rms(&sine_pcm);
        assert!(
            (rms - std::f32::consts::FRAC_1_SQRT_2).abs() < 0.005,
            "expected full-scale sine RMS ~0.7071, got {rms}"
        );

        // Full-scale negative DC -> clamped to 1.0
        let mut full_dc = Vec::with_capacity(200);
        for _ in 0..100 {
            full_dc.extend_from_slice(&i16::MIN.to_le_bytes());
        }
        let dc_rms = pcm_s16le_rms(&full_dc);
        assert!((dc_rms - 1.0).abs() < 0.001, "expected full-scale DC RMS ~1.0, got {dc_rms}");
    }

    #[test]
    fn test_unique_recording_filename_collision() {
        let dir = unique_test_dir("collision");
        let stem = format_recording_stem(2026, 12, 2, 22, 25, 1);
        assert_eq!(stem, "Recording_2026-12-02_22-25-01");

        let p1 = unique_recording_path(&dir, &stem);
        assert_eq!(p1, dir.join("Recording_2026-12-02_22-25-01.wav"));
        fs::write(&p1, b"wav1").expect("create first recording");

        let p2 = unique_recording_path(&dir, &stem);
        assert_eq!(p2, dir.join("Recording_2026-12-02_22-25-01_2.wav"));
        fs::write(&p2, b"wav2").expect("create second recording");

        let p3 = unique_recording_path(&dir, &stem);
        assert_eq!(p3, dir.join("Recording_2026-12-02_22-25-01_3.wav"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_held_space_autorepeat_toggles_once() {
        const SPACE: u8 = 65;
        // Core X11 auto-repeat: Press, then Release+Press pairs sharing one timestamp
        let mut f = KeyRepeatFilter::default();
        assert!(f.press(SPACE, 1000), "first press must toggle");
        let mut genuine = 0;
        for t in (1660u32..3000).step_by(40) {
            f.release(SPACE, t);
            if f.press(SPACE, t) {
                genuine += 1;
            }
        }
        assert_eq!(genuine, 0, "auto-repeat pairs must never toggle again");
        f.release(SPACE, 3100);
        assert!(f.press(SPACE, 3500), "a new press after a real release toggles");

        // Detectable auto-repeat: only repeated presses, no releases in between
        let mut d = KeyRepeatFilter::default();
        assert!(d.press(SPACE, 10));
        assert!(!d.press(SPACE, 700));
        assert!(!d.press(SPACE, 740));
        d.release(SPACE, 800);
        assert!(d.press(SPACE, 900));

        // Focus loss drops the held key so the next press is not swallowed
        let mut g = KeyRepeatFilter::default();
        assert!(g.press(SPACE, 10));
        g.reset();
        assert!(g.press(SPACE, 50));

        // Different keys pressed quickly are both genuine
        let mut h = KeyRepeatFilter::default();
        assert!(h.press(SPACE, 10));
        h.release(SPACE, 20);
        assert!(h.press(36, 20));
    }

    #[test]
    fn test_capture_saves_wav_named_at_start_time() {
        let dir = unique_test_dir("capture");
        // 0.1 s of constant non-silent PCM, then EOF (like a stopped recorder)
        let child = Command::new("/bin/sh")
            .args(["-c", "head -c 9600 /dev/zero | tr '\\0' '\\100'"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn fake capture child");
        let (tx, rx) = mpsc::channel();
        let wake = Arc::new(WakePipe::new().expect("wake pipe"));
        let stem = "Recording_2026-12-04_10-00-00".to_string();
        let mut cap = ActiveCapture::start_with_child(dir.clone(), child, stem, tx, wake)
            .expect("start capture");
        let ev = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("capture finished event");
        cap.stop_and_join();
        let BgEvent::RecordingFinished(Ok(path)) = ev else {
            panic!("capture did not save a file");
        };
        // The file keeps the stem chosen when recording started
        assert_eq!(path, dir.join("Recording_2026-12-04_10-00-00.wav"));
        let wav = fs::read(&path).expect("read saved wav");
        assert_eq!(wav.len(), 44 + 9600);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes([wav[40], wav[41], wav[42], wav[43]]), 9600);
        let leftovers = fs::read_dir(&dir)
            .expect("list dir")
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with(".nfua-rec-tmp"))
            .count();
        assert_eq!(leftovers, 0, "no temp files left behind");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_save_folder_error_keeps_reason_visible() {
        let _guard = test_locale_guard("en");
        let msg = save_folder_error(&io::Error::from(io::ErrorKind::PermissionDenied));
        assert_eq!(msg, "Cannot use save folder: permission denied");
        let msg = save_folder_error(&io::Error::from(io::ErrorKind::NotFound));
        assert_eq!(msg, "Cannot use save folder: path does not exist");
        // The message never embeds the (possibly long / private) folder path
        let dir = unique_test_dir("blocked");
        let file_in_way = dir.join("not_a_dir");
        fs::write(&file_in_way, b"x").expect("create blocking file");
        let err = fs::create_dir_all(file_in_way.join("sub")).expect_err("must fail");
        let msg = save_folder_error(&err);
        assert!(msg.starts_with("Cannot use save folder: "), "{msg}");
        assert!(!msg.contains(&*dir.to_string_lossy()), "{msg}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_corrupt_or_odd_config_falls_back_to_default() {
        let dir = unique_test_dir("badcfg");
        let cfg_file = dir.join("config.json");
        let cases: [&[u8]; 8] = [
            b"",
            b"{",
            b"{\"save_dir\": \"/tmp/x",
            b"[1, 2, 3]",
            b"null",
            b"{\"save_dir\": 42}",
            b"{\"save_dir\": \"   \"}",
            b"\xff\xfe\x00garbage",
        ];
        for raw in cases {
            fs::write(&cfg_file, raw).expect("write corrupt config");
            let cfg = load_config_from(&cfg_file);
            assert_eq!(PathBuf::from(&cfg.save_dir), default_save_dir(), "{raw:?}");
        }
        // A directory where the config file should be: still no panic
        let as_dir = dir.join("dir_config.json");
        fs::create_dir_all(&as_dir).expect("mkdir");
        assert_eq!(PathBuf::from(load_config_from(&as_dir).save_dir), default_save_dir());
        // Saving over a corrupt file repairs it
        fs::write(&cfg_file, b"{{{").expect("write corrupt");
        let fixed = RecorderConfig { save_dir: dir.join("ok").to_string_lossy().into_owned() };
        save_config_to(&cfg_file, &fixed).expect("repair config");
        assert_eq!(load_config_from(&cfg_file), fixed);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_paths_and_args_edge_cases() {
        let _guard = test_locale_guard("en");
        // `~` handling and relative folders are anchored, never left relative
        assert_eq!(expand_user_path("  ~  "), paths::home_dir());
        assert_eq!(expand_user_path("~/Voice"), paths::home_dir().join("Voice"));
        assert!(absolute_save_dir("rel/voice").is_absolute());
        assert!(absolute_save_dir("~/Voice").is_absolute());
        assert_eq!(absolute_save_dir("/srv/rec"), PathBuf::from("/srv/rec"));
        // Invalid UTF-8 arguments are converted instead of panicking
        use std::os::unix::ffi::OsStringExt;
        let args = lossy_args([
            std::ffi::OsString::from("--shot"),
            std::ffi::OsString::from_vec(vec![b'a', 0xff, b'.', b'p', b'n', b'g']),
        ]);
        assert_eq!(args[0], "--shot");
        assert!(args[1].starts_with('a') && args[1].ends_with(".png"));
        // Unknown / incomplete flags fail with a usage code, never a panic
        assert_eq!(run_entry(&["--theme".to_string()]), 2);
        assert_eq!(run_entry(&["--theme".to_string(), "purple".to_string()]), 2);
        assert_eq!(run_entry(&["--shot".to_string()]), 2);
        assert_eq!(run_entry(&["--bogus\u{fffd}".to_string()]), 2);
        // Zero-length / odd PCM never panics
        assert_eq!(pcm_s16le_rms(&[0x7f]), 0.0);
        assert_eq!(encode_wav_s16le(&[0x01], SAMPLE_RATE).len(), 44);
        assert_eq!(format_elapsed(f64::NAN), "00:00.0");
        assert_eq!(format_elapsed(-5.0), "00:00.0");
        assert_eq!(format_elapsed(3725.55), "1:02:05.5");
        assert_eq!(rms_to_meter_level(f32::INFINITY), 0.0);
    }

    #[test]
    fn test_elide_middle_keeps_leaf_folder() {
        // 1 px per char
        let m = |t: &str| t.chars().count() as i32;
        let path = "~/Документи/Записи/Подкасти/Випуск_12";
        assert_eq!(elide_middle_with(path, 999, m), path);
        let e = elide_middle_with(path, 20, m);
        assert!(m(&e) <= 20, "{e}");
        assert!(e.contains('…') && e.ends_with("Випуск_12"), "{e}");
        assert!(e.starts_with("~/"), "{e}");
        // Tiny or negative widths never panic and stay within budget when possible
        for w in [-5, 0, 1, 2, 3] {
            let e = elide_middle_with(path, w, m);
            assert!(e.contains('…'), "{w}: {e}");
        }
        assert_eq!(elide_middle_with("", 0, m), "");
    }

    #[test]
    fn test_stop_kills_recorder_that_ignores_sigterm() {
        let _guard = test_locale_guard("en");
        let dir = unique_test_dir("stuck");
        // A hung recorder: ignores SIGTERM and never writes (so stdout never hits EOF
        // and no SIGPIPE can end it); only the SIGKILL escalation can stop it.
        let child = Command::new("/bin/sh")
            .args(["-c", "trap '' TERM; exec sleep 60"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn stuck capture child");
        let pid = child.id() as libc::pid_t;
        let (tx, rx) = mpsc::channel();
        let wake = Arc::new(WakePipe::new().expect("wake pipe"));
        let mut cap = ActiveCapture::start_with_child(
            dir.clone(),
            child,
            "Recording_stuck".to_string(),
            tx,
            wake,
        )
        .expect("start capture");
        thread::sleep(Duration::from_millis(50));
        let t0 = Instant::now();
        cap.stop_and_join();
        assert!(t0.elapsed() < Duration::from_secs(5), "stop must not hang");
        // Child reaped (no zombie) and its pid retired
        assert_eq!(*cap.child_pid.lock().expect("pid lock"), 0);
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        assert!(!alive, "capture child {pid} must be gone");
        assert!(t0.elapsed() >= STOP_GRACE, "escalation path was exercised");
        match rx.recv_timeout(Duration::from_secs(2)).expect("finish event") {
            BgEvent::RecordingFinished(Err(e)) => assert_eq!(e, NO_AUDIO_MSG),
            BgEvent::RecordingFinished(Ok(p)) => panic!("silent child saved {}", p.display()),
            BgEvent::FolderPicked(_) | BgEvent::StatusNotice(_) => panic!("wrong event"),
        }
        let leftovers = fs::read_dir(&dir).expect("list dir").count();
        assert_eq!(leftovers, 0, "failed capture leaves no temp file");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_contrast_dark_light_black_white_accents() {
        let accents = [
            "#000000", "#ffffff", "#0078d7", "#e11d48", "#ffd700", "#00b7c3",
        ];
        for is_light in [false, true] {
            for hex in accents {
                let tok = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, is_light, hex);
                let pal = RecorderPalette::from_tokens(&tok);

                assert!(
                    theme::contrast_ratio_rgb(pal.record_btn, pal.canvas) >= 3.5,
                    "record button failed canvas contrast (light={is_light}, accent={hex})"
                );
                assert!(
                    theme::contrast_ratio_rgb(pal.record_ink, pal.record_btn) >= 4.5,
                    "record glyph ink failed button contrast (light={is_light}, accent={hex})"
                );
                assert!(
                    theme::contrast_ratio_rgb(pal.text, pal.canvas) >= 4.5,
                    "primary text failed canvas contrast (light={is_light}, accent={hex})"
                );
                assert!(
                    theme::contrast_ratio_rgb(pal.muted, pal.canvas) >= 3.0,
                    "muted text failed canvas contrast (light={is_light}, accent={hex})"
                );
                assert!(
                    theme::contrast_ratio_rgb(pal.action_accent, pal.canvas) >= 3.5,
                    "action accent failed canvas contrast (light={is_light}, accent={hex})"
                );
                assert!(
                    theme::contrast_ratio_rgb(pal.status_saved, pal.canvas) >= 4.5,
                    "saved status failed canvas contrast (light={is_light}, accent={hex})"
                );
                assert!(
                    theme::contrast_ratio_rgb(pal.status_error, pal.canvas) >= 4.5,
                    "error status failed canvas contrast (light={is_light}, accent={hex})"
                );
                assert!(
                    theme::contrast_ratio_rgb(pal.btn_text, pal.btn_bg) >= 4.5,
                    "button text failed btn_bg contrast (light={is_light}, accent={hex})"
                );
            }
        }
    }

    #[test]
    fn test_i18n_uk_translates_recorder_ui_strings() {
        let _guard = test_locale_guard("uk");
        assert_eq!(i18n::tr("Voice Recorder"), "Диктофон");
        assert_eq!(i18n::tr("Play"), "Відтворити");
        assert_eq!(i18n::tr("Open"), "Відкрити");
        assert_eq!(i18n::tr("Change folder…"), "Змінити теку…");
        assert_eq!(i18n::tr("Saving…"), "Збереження…");
        assert_eq!(i18n::tr("Saved"), "Збережено");
        assert_eq!(i18n::tr(NO_AUDIO_MSG), "Немає звуку — перевірте мікрофон і звуковий сервер");
        let st = UiState::new(PathBuf::from("/tmp"));
        assert_eq!(st.status_text, "Готово — клацніть або натисніть Пробіл для запису");
        let err = save_folder_error(&io::Error::from(io::ErrorKind::PermissionDenied));
        assert!(err.contains("у доступі відмовлено"), "{err}");
    }

    #[test]
    fn test_laser33_recorder_security_guards() {
        let dir = unique_test_dir("sec");

        // 1. Private 0700 dir & 0600 file creation
        let priv_dir = dir.join("private_recs");
        ensure_private_dir(&priv_dir).unwrap();
        assert_eq!(fs::metadata(&priv_dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert!(validate_save_dir(&priv_dir).is_ok());
        let wav_path = priv_dir.join("clip.wav");
        write_wav_atomic(&wav_path, &[1, 2, 3, 4], SAMPLE_RATE).unwrap();
        assert_eq!(fs::metadata(&wav_path).unwrap().permissions().mode() & 0o777, 0o600);

        // 2. World-writable save_dir is rejected cleanly (both directly and in start_with_child)
        let ww_dir = dir.join("world_writable");
        fs::create_dir_all(&ww_dir).unwrap();
        fs::set_permissions(&ww_dir, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(validate_save_dir(&ww_dir).is_err());

        // 3. replace_noreplace / finalize_unique_temp NEVER clobbers an existing file
        let existing = priv_dir.join("ExistingStem.wav");
        fs::write(&existing, b"original-keep-me").unwrap();
        let tmp = priv_dir.join(".tmp-rec.wav");
        fs::write(&tmp, b"new-audio").unwrap();
        let landed = finalize_unique_temp(&tmp, &priv_dir, "ExistingStem").unwrap();
        assert_ne!(landed, existing);
        assert_eq!(fs::read(&existing).unwrap(), b"original-keep-me");
        assert_eq!(fs::read(&landed).unwrap(), b"new-audio");

        // 4. WAV cap clamps cleanly at (u32::MAX - 36) & !1 so RIFF header never overflows u32
        assert_eq!(MAX_WAV_DATA_BYTES, (u32::MAX - 36) & !1);
        assert_eq!(clamp_wav_pcm_len(u64::from(u32::MAX) + 1000), MAX_WAV_DATA_BYTES);
        assert_eq!(clamp_wav_pcm_len(u64::from(MAX_WAV_DATA_BYTES) + 1), MAX_WAV_DATA_BYTES);
        assert_eq!(clamp_wav_pcm_len(101), 100);
        let hdr = build_wav_header(MAX_WAV_DATA_BYTES, SAMPLE_RATE, CHANNELS, BITS_PER_SAMPLE);
        let riff_sz = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
        assert_eq!(riff_sz, 36 + MAX_WAV_DATA_BYTES);

        // 5. Playback command passes `--` before the recording path
        let dash_wav = PathBuf::from("-evil-flag.wav");
        let cmd = build_playback_command(Path::new("/usr/bin/paplay"), &dash_wav);
        let args: Vec<_> = cmd.get_args().map(|s| s.to_string_lossy().into_owned()).collect();
        assert_eq!(args, vec!["--", "-evil-flag.wav"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_disk_space_guard_refuses_low_space_before_recording() {
        let dir = unique_test_dir("diskguard");
        ensure_private_dir(&dir).unwrap();
        assert!(check_free_space_bytes(&dir, u64::MAX).is_err());
        assert!(check_free_space_bytes(&dir, 1).is_ok());

        let (tx, _rx) = mpsc::channel();
        let wake = Arc::new(WakePipe::new().unwrap());
        let child = Command::new("/bin/sh")
            .args(["-c", "sleep 2"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let err = ActiveCapture::start_with_child_and_min_free(
            dir.clone(),
            child,
            "lowspace".into(),
            tx,
            wake,
            u64::MAX,
        )
        .err()
        .expect("must reject recording when free space < threshold");
        assert!(err.contains("free disk space"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }
}
