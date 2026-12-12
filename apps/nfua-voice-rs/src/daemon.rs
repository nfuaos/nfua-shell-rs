//! Unix-socket Voice Commands daemon mirroring `nfua-voice/voiced.py`.
//!
//! Protocol (one JSON request per line on `$XDG_RUNTIME_DIR/nfua-voice.sock`,
//! plus plain `PING` -> `PONG`):
//!   `{"cmd": "status"}`
//!   `{"cmd": "toggle", "for": "clock"|"name"|null}`
//!   `{"cmd": "wait", "timeout": 60}`
//!   `{"cmd": "quit"}`
//!
//! Live speech pipeline:
//! - Captures 16 kHz mono s16le PCM from default mic via `parec` (or `pw-record` fallback,
//!   or `$NFUA_VOICE_AUDIO_CMD` in tests) with RMS Voice Activity Detection (auto-stop after
//!   configurable silence tail, max duration, no-speech timeout, or second `--toggle` press).
//! - Writes a clean RIFF/WAVE 16 kHz mono PCM-16 temp file (`0600`) in `$XDG_RUNTIME_DIR`.
//! - Transcribes via:
//!   1. Shared dictation speech engine socket (`nfua-dictate.sock` / `$NFUA_VOICE_ENGINE_SOCK`)
//!      when `engine == "auto"` and a loaded model is idle
//!   2. `$NFUA_VOICE_STT_CMD` custom/test override
//!   3. Local `whisper-cli` / `whisper-cpp` binary with discovered GGML model
//!   4. Local `faster-whisper` Python venv (`$NFUA_VOICE_PYTHON`, `~/.local/share/nfua/speech/venv`,
//!      or the installed `nfua-dictate` venv discovered via `$PATH`)
//! - Preserves `$NFUA_VOICE_FAKE_TEXT` for deterministic offline/CI testing.

use crate::{actions, catalog, settings, uk, wire};
use nfua_common_rs::{ipc, lockwatch, paths};
use serde_json::{json, Value};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

const MAX_ACTIVE_CLIENTS: usize = 32;
const MAX_WAITERS: usize = 8;
const SUN_PATH_MAX: usize = 107;

pub const SAMPLE_RATE: u32 = 16_000;
const CHUNK_SAMPLES: usize = 1_600; // 100 ms at 16 kHz
const CHUNK_BYTES: usize = CHUNK_SAMPLES * 2; // s16le mono
const DEFAULT_VAD_RMS: f32 = 0.015;
const MIN_SPEECH_CHUNKS: usize = 2; // 200 ms of voice energy

const HOTWORDS: &str = "Open Close Quit Switch Minimize Maximize Volume Louder Quieter Lower Mute Unmute Brightness Screenshot Desktop Pause Next Previous Game Mode";

const HALLUCINATIONS: &[&str] = &[
    "",
    "you",
    "thank you",
    "thanks for watching",
    "thank you for watching",
    "bye",
    "okay",
    "thanks",
    "so",
    "the end",
    "subtitles by the amara org community",
];

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Largest request line a client may send (anything longer is cut off, never buffered).
const MAX_REQUEST_BYTES: u64 = 64 * 1024;
/// Longest `wait` a client may ask for (a huge JSON number would panic `Duration`).
const MAX_WAIT_S: f64 = 3600.0;

/// Woken whenever the daemon goes back to "idle" (replaces a 25 ms `wait` poll).
static STATE_CV: Condvar = Condvar::new();
/// Write end of the serve loop's self-pipe (-1 = no loop running).
static WAKE_FD: AtomicI32 = AtomicI32::new(-1);
/// Set by SIGTERM / SIGINT: the serve loop exits cleanly and removes its socket.
static TERM: AtomicBool = AtomicBool::new(false);

/// Poison-tolerant lock: a panicking session thread must not take the daemon down with it.
fn lock(shared: &Mutex<DaemonState>) -> MutexGuard<'_, DaemonState> {
    shared.lock().unwrap_or_else(|e| e.into_inner())
}

/// Wake the serve loop so it re-checks its exit / idle deadline at once.
fn wake_loop() {
    let fd = WAKE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        // SAFETY: write(2) of one byte to our own non-blocking pipe; async-signal-safe.
        unsafe {
            libc::write(fd, b"w".as_ptr().cast(), 1);
        }
    }
}

extern "C" fn on_term_signal(_sig: libc::c_int) {
    TERM.store(true, Ordering::Relaxed);
    wake_loop();
}

fn install_term_handlers() {
    // SAFETY: plain sigaction with a handler that only touches atomics and write(2).
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_term_signal as extern "C" fn(libc::c_int) as usize;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
    }
}

/// Reap a child we no longer talk to (kill it first if it is still running).
fn reap_child(mut child: Child) {
    if child.try_wait().ok().flatten().is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Clamp a client- or settings-supplied number of seconds into a `Duration` that cannot panic.
pub fn safe_secs(secs: f64, min: f64, max: f64) -> Duration {
    let v = if secs.is_finite() { secs.clamp(min, max) } else { min };
    Duration::from_secs_f64(v)
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn now_timestamp() -> String {
    unsafe {
        let mut t: libc::time_t = 0;
        libc::time(&mut t);
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

/// The log rolls over to `voice.log.1` past this size (it used to grow forever).
const LOG_MAX_BYTES: u64 = 1024 * 1024;

pub fn append_log(msg: &str) {
    let path = wire::log_path();
    append_log_to(&path, msg);
}

fn append_log_to(path: &Path, msg: &str) {
    if let Some(parent) = path.parent() {
        if paths::create_dir_0700(parent).is_err() {
            return;
        }
    }
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return;
        }
        if meta.len() > LOG_MAX_BYTES {
            let mut old = path.as_os_str().to_os_string();
            old.push(".1");
            let _ = fs::rename(path, PathBuf::from(old));
        }
    }
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .mode(0o600)
        .open(path)
    {
        let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
        let _ = writeln!(f, "[{}] {}", now_timestamp(), msg);
    }
}

/// Compute normalized RMS amplitude (`0.0..=1.0`) of an s16le PCM buffer.
pub fn pcm_s16le_rms(bytes: &[u8]) -> f32 {
    let sample_count = bytes.len() / 2;
    if sample_count == 0 {
        return 0.0;
    }
    let mut sum_sq = 0.0f64;
    for chunk in bytes.as_chunks::<2>().0 {
        let s = i16::from_le_bytes([chunk[0], chunk[1]]) as f64 / 32768.0;
        sum_sq += s * s;
    }
    (sum_sq / sample_count as f64).sqrt() as f32
}

/// Encode raw 16 kHz mono s16le PCM bytes into a standard RIFF/WAVE file in memory.
pub fn encode_wav_s16le(pcm: &[u8], sample_rate: u32) -> Vec<u8> {
    let aligned_len = pcm.len() & !1;
    let data_len = aligned_len as u32;
    let channels: u16 = 1;
    let bits_per_sample: u16 = 16;
    let byte_rate = sample_rate * u32::from(channels) * u32::from(bits_per_sample / 8);
    let block_align = channels * (bits_per_sample / 8);
    let riff_size = 36u32.saturating_add(data_len);

    let mut out = Vec::with_capacity(44 + aligned_len);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM format = 1
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(&pcm[..aligned_len]);
    out
}

fn write_private_temp_file(path: &Path, data: &[u8]) -> Result<TempFileGuard, std::io::Error> {
    let mut f = OpenOptions::new()
        .create_new(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .mode(0o600)
        .open(path)?;
    f.write_all(data)?;
    Ok(TempFileGuard(path.to_path_buf()))
}

/// Write a private (`0600`) temporary file inside `$XDG_RUNTIME_DIR` and return an RAII guard.
fn write_runtime_temp(prefix: &str, suffix: &str, data: &[u8]) -> Result<TempFileGuard, String> {
    let rt = wire::runtime_dir();
    paths::create_dir_0700(&rt).map_err(|e| format!("create temp audio dir failed: {e}"))?;
    for _ in 0..16 {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = rt.join(format!("{prefix}-{}-{seq}{suffix}", std::process::id()));
        match write_private_temp_file(&path, data) {
            Ok(guard) => return Ok(guard),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("create temp audio file failed: {e}")),
        }
    }
    Err("create temp audio file failed: could not allocate unique file".into())
}

#[derive(Debug, Clone)]
pub struct VadConfig {
    pub rms_threshold: f32,
    pub end_silence_s: f64,
    pub no_speech_s: f64,
    pub max_s: f64,
}

impl VadConfig {
    fn from_settings() -> Self {
        let rms_threshold = wire::env_var("VAD_RMS")
            .and_then(|s| s.parse::<f32>().ok())
            .filter(|v| v.is_finite() && *v > 0.0 && *v < 1.0)
            .unwrap_or(DEFAULT_VAD_RMS);
        let end_silence_s = wire::env_var("END_SILENCE_S")
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or_else(|| settings::value("end_silence_s").as_f64().unwrap_or(0.8));
        let no_speech_s = wire::env_var("NO_SPEECH_S")
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or_else(|| settings::value("no_speech_s").as_f64().unwrap_or(5.0));
        let max_s = wire::env_var("MAX_S")
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or_else(|| settings::value("max_s").as_f64().unwrap_or(12.0));
        Self {
            rms_threshold,
            end_silence_s: end_silence_s.clamp(0.2, 5.0),
            no_speech_s: no_speech_s.clamp(0.5, 30.0),
            max_s: max_s.clamp(1.0, 60.0),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RecordedAudio {
    pub pcm: Vec<u8>,
    pub speech_seen: bool,
    pub duration_s: f64,
    pub reason: &'static str,
}

/// Process a stream of 16 kHz mono s16le PCM chunks using RMS VAD until speech ends,
/// timeout expires, EOF, or `should_stop()` becomes true.
pub fn capture_pcm_with_vad<R: Read, F: Fn() -> bool>(
    mut reader: R,
    cfg: &VadConfig,
    should_stop: F,
) -> RecordedAudio {
    let mut pcm = Vec::with_capacity(SAMPLE_RATE as usize * 2 * 4);
    let mut buf = [0u8; CHUNK_BYTES];
    let mut speech_chunks = 0usize;
    let mut speech_seen = false;
    let mut trailing_silent_samples = 0usize;
    let mut reason: &'static str = "eof";

    loop {
        if should_stop() {
            reason = "key";
            break;
        }
        let mut filled = 0usize;
        while filled < CHUNK_BYTES {
            match reader.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
            if should_stop() {
                break;
            }
        }
        if filled == 0 {
            break;
        }
        let chunk = &buf[..filled];
        pcm.extend_from_slice(chunk);

        let total_samples = pcm.len() / 2;
        let dur = total_samples as f64 / f64::from(SAMPLE_RATE);
        let rms = pcm_s16le_rms(chunk);

        if rms >= cfg.rms_threshold {
            speech_chunks += 1;
            if speech_chunks >= MIN_SPEECH_CHUNKS {
                speech_seen = true;
            }
            trailing_silent_samples = 0;
        } else if speech_seen {
            trailing_silent_samples += filled / 2;
        } else {
            speech_chunks = 0;
        }

        if should_stop() {
            reason = "key";
            break;
        }
        if dur >= cfg.max_s {
            reason = "max";
            break;
        }
        if speech_seen {
            let silent_s = trailing_silent_samples as f64 / f64::from(SAMPLE_RATE);
            if silent_s >= cfg.end_silence_s {
                reason = "silence";
                break;
            }
        } else if dur >= cfg.no_speech_s {
            reason = "no speech";
            break;
        }
    }

    let aligned = pcm.len() & !1;
    pcm.truncate(aligned);
    let duration_s = (pcm.len() / 2) as f64 / f64::from(SAMPLE_RATE);
    RecordedAudio {
        pcm,
        speech_seen,
        duration_s,
        reason,
    }
}

fn spawn_audio_recorder() -> Result<Child, String> {
    if paths::in_test() {
        if let Some(cmd) = wire::env_var("AUDIO_CMD").filter(|s| !s.trim().is_empty()) {
            return Command::new("/bin/sh")
                .args(["-c", &cmd])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("audio command failed: {e}"));
        }
    }
    if let Some(parec) = wire::find_command("parec") {
        return Command::new(parec)
            .args([
                "--format=s16le",
                &format!("--rate={SAMPLE_RATE}"),
                "--channels=1",
                "--raw",
                "--latency-msec=30",
                &format!("--client-name={}", wire::APP),
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("parec failed: {e}"));
    }
    if let Some(pw) = wire::find_command("pw-record") {
        return Command::new(pw)
            .args([
                "--format=s16",
                &format!("--rate={SAMPLE_RATE}"),
                "--channels=1",
                "-",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("pw-record failed: {e}"));
    }
    Err("No microphone recorder found (install parec or pw-record)".into())
}

fn terminate_child(child: &mut Child) {
    if child.try_wait().ok().flatten().is_some() {
        return;
    }
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let dl = Instant::now() + Duration::from_secs(1);
    while Instant::now() < dl {
        if child.try_wait().ok().flatten().is_some() {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn listen_microphone(shared: &Arc<Mutex<DaemonState>>) -> Result<RecordedAudio, String> {
    let cfg = VadConfig::from_settings();
    let mut child = spawn_audio_recorder()?;
    let Some(stdout) = child.stdout.take() else {
        terminate_child(&mut child);
        return Err("audio recorder stdout unavailable".to_string());
    };
    let t0 = Instant::now();
    let recorded = capture_pcm_with_vad(stdout, &cfg, || {
        lock(shared).stop_now || TERM.load(Ordering::Relaxed)
    });
    terminate_child(&mut child);
    append_log(&format!(
        "listened {:.1}s ({}), speech={}, {} ms after key",
        recorded.duration_s,
        recorded.reason,
        recorded.speech_seen,
        t0.elapsed().as_millis()
    ));
    Ok(recorded)
}

// ------------------------------------------------------------------------- STT backends

fn engine_socket_candidates() -> Vec<PathBuf> {
    if let Some(given) = wire::env_var("ENGINE_SOCK").filter(|s| !s.is_empty()) {
        return vec![PathBuf::from(given)];
    }
    vec![wire::runtime_dir().join(format!("{}.sock", wire::DICTATE))]
}

fn engine_ask_socket(sock: &Path, line: &str, timeout: Duration) -> Option<Value> {
    if !sock.exists() {
        return None;
    }
    let mut stream = UnixStream::connect(sock).ok()?;
    let cred = ipc::peer_cred(&stream).ok()?;
    if cred.uid != paths::effective_uid() {
        return None;
    }
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    stream.write_all(format!("{line}\n").as_bytes()).ok()?;
    let mut reader = BufReader::new(stream);
    let mut resp = String::new();
    reader.read_line(&mut resp).ok()?;
    serde_json::from_str::<Value>(resp.trim()).ok()
}

fn engine_ask(line: &str, timeout: Duration) -> Option<Value> {
    for sock in engine_socket_candidates() {
        if let Some(v) = engine_ask_socket(&sock, line, timeout) {
            return Some(v);
        }
    }
    None
}

fn try_engine_socket_transcribe(
    pcm: &[u8],
    lang: Option<&str>,
    prompt: &str,
    beam_size: i64,
) -> Option<String> {
    let st = engine_ask("status", Duration::from_secs(1))?;
    if st.get("ok").and_then(Value::as_bool) != Some(true)
        || st.get("model_loaded").and_then(Value::as_bool) != Some(true)
        || st.get("busy").and_then(Value::as_bool) == Some(true)
    {
        return None;
    }
    let raw_guard = write_runtime_temp("nfua-voice-raw", ".raw", pcm).ok()?;
    let req = json!({
        "audio": raw_guard.0.to_string_lossy(),
        "language": lang,
        "initial_prompt": prompt,
        "beam_size": beam_size,
        "hotwords": if matches!(lang, None | Some("en")) { Some(HOTWORDS) } else { None::<&str> },
        "vad": true,
    });
    let resp = engine_ask(&format!("transcribe {req}"), Duration::from_secs(60))?;
    if resp.get("ok").and_then(Value::as_bool) == Some(true) {
        Some(
            resp.get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string(),
        )
    } else {
        None
    }
}

fn find_whisper_cli_and_model() -> Option<(PathBuf, PathBuf)> {
    let cli = wire::find_command("whisper-cli")
        .or_else(|| wire::find_command("whisper-cpp"))
        .or_else(|| wire::find_command("whisper"))?;

    if let Some(m) = wire::env_var("WHISPER_MODEL").filter(|s| !s.is_empty()) {
        let p = PathBuf::from(m);
        if p.is_file() {
            return Some((cli, p));
        }
    }

    let data_home = env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| wire::home_dir().join(".local/share"));
    let search_dirs = [
        data_home.join("nfua/speech/models"),
        data_home.join("whisper"),
        wire::home_dir().join(".cache/whisper"),
        PathBuf::from("/usr/share/whisper"),
        PathBuf::from("/usr/local/share/whisper"),
    ];
    for dir in &search_dirs {
        let Ok(rd) = fs::read_dir(dir) else {
            continue;
        };
        let mut bins: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("bin"))
            })
            .collect();
        bins.sort();
        if let Some(first) = bins.into_iter().next() {
            return Some((cli, first));
        }
    }
    None
}

fn transcribe_with_whisper_cli(
    cli: &Path,
    model: &Path,
    wav_path: &Path,
    lang: Option<&str>,
    prompt: &str,
) -> Result<String, String> {
    let mut cmd = Command::new(cli);
    cmd.args(["-m"])
        .arg(model)
        .args(["-f"])
        .arg(wav_path)
        .arg("--no-timestamps");
    if let Some(l) = lang {
        cmd.args(["-l", l]);
    }
    if !prompt.is_empty() {
        cmd.args(["--prompt", prompt]);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("whisper-cli failed: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "whisper-cli exited {}: {}",
            out.status.code().unwrap_or(-1),
            err.trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let cleaned: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('['))
        .collect();
    Ok(cleaned.join(" ").trim().to_string())
}

/// Discover a local Python interpreter with `faster-whisper` installed
/// without hardcoding any user-specific path.
pub fn discover_speech_python() -> Option<PathBuf> {
    if let Some(py) = wire::env_var("PYTHON").filter(|s| !s.is_empty()) {
        let p = PathBuf::from(py);
        if p.is_file() {
            return Some(p);
        }
    }

    let data_home = env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| wire::home_dir().join(".local/share"));

    let mut candidates = vec![
        data_home.join("nfua/speech/venv/bin/python"),
        data_home.join("nfua/speech/venv/bin/python3"),
        data_home.join("nfua/dictate/venv/bin/python"),
    ];

    if let Ok(dir) = env::var("NFUA_DICTATE_DIR") {
        if !dir.is_empty() {
            let base = PathBuf::from(dir);
            candidates.push(base.join("venv/bin/python"));
            candidates.push(base.join(".venv/bin/python"));
        }
    }

    // Resolve installed `nfua-dictate` launcher -> inspect its real parent folder for a venv
    if let Some(bin) = wire::find_command(wire::DICTATE) {
        let resolved = fs::canonicalize(&bin).unwrap_or(bin);
        if let Some(parent) = resolved.parent() {
            candidates.push(parent.join("venv/bin/python"));
            candidates.push(parent.join(".venv/bin/python"));
        }
    }

    candidates.into_iter().find(|cand| cand.is_file())
}

const FASTER_WHISPER_BRIDGE: &str = r#"
import ctypes, glob, json, os, sys
wav_path, model_name, cpu_model, device, lang, beam_s, prompt = sys.argv[1:8]
beam = max(1, int(beam_s))
pat = os.path.join(sys.prefix, "lib", "python*", "site-packages", "nvidia", "*", "lib", "*.so*")
for lib in sorted(glob.glob(pat)):
    try:
        ctypes.CDLL(lib, mode=ctypes.RTLD_GLOBAL)
    except OSError:
        pass
from faster_whisper import WhisperModel
tries = []
if device in ("auto", "cuda"):
    tries.append(("cuda", os.environ.get("NFUA_VOICE_COMPUTE", "float16"), model_name))
if device in ("auto", "cpu"):
    tries.append(("cpu", "int8", cpu_model))
    if cpu_model != model_name:
        tries.append(("cpu", "int8", model_name))
model = None
last_err = None
for dev, comp, name in tries:
    try:
        model = WhisperModel(name, device=dev, compute_type=comp)
        break
    except Exception as exc:
        last_err = exc
if model is None:
    print(json.dumps({"ok": False, "error": str(last_err or "could not load model")}))
    sys.exit(1)
use_lang = lang if lang else None
segments, _info = model.transcribe(
    wav_path,
    language=use_lang,
    beam_size=beam,
    vad_filter=True,
    vad_parameters={"min_silence_duration_ms": 500, "speech_pad_ms": 200},
    condition_on_previous_text=False,
    initial_prompt=prompt or None,
    without_timestamps=True,
    temperature=0.0,
)
text = " ".join(s.text.strip() for s in segments if s.text.strip()).strip()
print(json.dumps({"ok": True, "text": text}))
"#;

/// Whisper transcription model and decoding parameters.
pub struct WhisperOpts<'a> {
    pub model_name: &'a str,
    pub cpu_model: &'a str,
    pub device: &'a str,
    pub lang: Option<&'a str>,
    pub beam_size: i64,
}

fn build_faster_whisper_cmd(
    python: &Path,
    wav_path: &Path,
    opts: &WhisperOpts<'_>,
    prompt: &str,
) -> Command {
    let mut cmd = Command::new(python);
    cmd.current_dir(Path::new("/"));
    for key in [
        "PYTHONPATH",
        "PYTHONHOME",
        "PYTHONSTARTUP",
        "PYTHONUSERBASE",
        "PYTHONINSPECT",
    ] {
        cmd.env_remove(key);
    }
    cmd.args([
        "-I",
        "-c",
        FASTER_WHISPER_BRIDGE,
        &wav_path.to_string_lossy(),
        opts.model_name,
        opts.cpu_model,
        opts.device,
        opts.lang.unwrap_or(""),
        &opts.beam_size.to_string(),
        prompt,
    ]);
    cmd
}

fn transcribe_with_faster_whisper_venv(
    python: &Path,
    wav_path: &Path,
    opts: &WhisperOpts<'_>,
    prompt: &str,
) -> Result<String, String> {
    let out = build_faster_whisper_cmd(python, wav_path, opts, prompt)
        .output()
        .map_err(|e| format!("speech python failed: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    for line in stdout.lines().rev() {
        let trimmed = line.trim();
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            if v.get("ok").and_then(Value::as_bool) == Some(true) {
                return Ok(v
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string());
            }
            if let Some(err) = v.get("error").and_then(Value::as_str) {
                return Err(format!("Whisper error: {err}"));
            }
        }
    }
    let msg = stderr
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("faster-whisper exited without output");
    Err(format!("Whisper failed: {}", msg.trim()))
}

fn build_prompt(cat: &catalog::Catalog, lang: Option<&str>) -> String {
    let words = cat.vocabulary(40);
    let joined = words.join(", ");
    if lang == Some("uk") {
        format!("Голосові команди: Відкрий браузер. Закрий вікно. Гучніше. Тихіше. Гучність 60. Постав таймер на 5 хвилин. Програми: {joined}.")
    } else {
        format!("Voice commands for a desktop PC: Open browser. Close window. Volume up. Louder. Quieter. Set sound to 60. Apps: {joined}.")
    }
}

/// Transcribe recorded 16 kHz mono s16le PCM audio using the best available local speech backend.
pub fn transcribe_pcm(
    pcm: &[u8],
    cat: &catalog::Catalog,
    engine_pref: &str,
    opts: &WhisperOpts<'_>,
) -> Result<(String, &'static str), String> {
    let WhisperOpts {
        lang,
        beam_size,
        ..
    } = *opts;
    let prompt = build_prompt(cat, lang);

    // 1. Shared dictation speech engine socket when engine == "auto"
    if engine_pref == "auto" {
        if let Some(txt) = try_engine_socket_transcribe(pcm, lang, &prompt, beam_size) {
            return Ok((txt, "dictate"));
        }
    }

    // Write clean RIFF/WAVE temp file in $XDG_RUNTIME_DIR (auto-removed on drop)
    let wav_bytes = encode_wav_s16le(pcm, SAMPLE_RATE);
    let wav_guard = write_runtime_temp("nfua-voice", ".wav", &wav_bytes)?;

    // 2. Custom/test STT command override (test-only env hook)
    if paths::in_test() {
        if let Some(stt_cmd) = wire::env_var("STT_CMD").filter(|s| !s.trim().is_empty()) {
            let wav_str = wav_guard.0.to_string_lossy().into_owned();
            let out = if stt_cmd.contains("{wav}") {
                Command::new("/bin/sh")
                    .args(["-c", &stt_cmd.replace("{wav}", "\"$1\""), "--", &wav_str])
                    .output()
            } else {
                Command::new(&stt_cmd).arg(&wav_guard.0).output()
            }
            .map_err(|e| format!("STT command failed: {e}"))?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr);
                return Err(format!("STT command error: {}", err.trim()));
            }
            return Ok((
                String::from_utf8_lossy(&out.stdout).trim().to_string(),
                "custom",
            ));
        }
    }

    // 3. Local whisper-cli / whisper-cpp binary + GGML model
    if let Some((cli, model)) = find_whisper_cli_and_model() {
        let txt = transcribe_with_whisper_cli(&cli, &model, &wav_guard.0, lang, &prompt)?;
        return Ok((txt, "whisper-cli"));
    }

    // 4. Local faster-whisper Python venv
    if let Some(py) = discover_speech_python() {
        let txt = transcribe_with_faster_whisper_venv(&py, &wav_guard.0, opts, &prompt)?;
        return Ok((txt, "faster-whisper"));
    }

    Err(
        "No local Whisper backend found (install whisper-cli with a model or faster-whisper in ~/.local/share/nfua/speech/venv)"
            .into(),
    )
}

struct OsdPipe {
    child: Option<Child>,
}

impl OsdPipe {
    fn new() -> Self {
        Self { child: None }
    }

    fn send(&mut self, line: &str) {
        if wire::env_var("NO_OSD").as_deref() == Some("1")
            || env::var("DISPLAY").unwrap_or_default().is_empty()
        {
            return;
        }
        let need_spawn = match self.child.as_mut() {
            Some(c) => c.try_wait().ok().flatten().is_some(),
            None => true,
        };
        if need_spawn {
            self.child = paths::self_command(wire::APP)
                .arg("--osd")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok();
        }
        if let Some(ref mut c) = self.child {
            if let Some(ref mut stdin) = c.stdin {
                let clean = line.replace('\n', " ");
                if writeln!(stdin, "{clean}").is_err() || stdin.flush().is_err() {
                    // Reap the dead HUD now instead of leaving a zombie for the daemon's life.
                    if let Some(dead) = self.child.take() {
                        reap_child(dead);
                    }
                }
            }
        }
    }

    fn close(&mut self) {
        if let Some(mut c) = self.child.take() {
            // EOF lets the HUD finish its last pill and exit by itself; the daemon exits
            // right after, so the HUD is re-parented and reaped by the session.
            drop(c.stdin.take());
            let _ = c.try_wait();
        }
    }
}

struct PendingOffer {
    text: String,
    until: Instant,
    context: Option<String>,
}

struct DaemonState {
    model_name: String,
    cpu_model: String,
    device: String,
    lang_setting: String,
    engine: String,
    active_backend: String,
    model_error: String,
    beam_size: i64,
    idle_s: f64,
    confirm_s: f64,
    state: String,
    running: bool,
    stop_now: bool,
    last_active: Instant,
    started: Instant,
    sessions: u64,
    /// Clients accepted but not yet answered (the daemon never idle-exits under them).
    clients: usize,
    /// Active blocking `wait` RPC callers (capped at `MAX_WAITERS`).
    waiters: usize,
    last: Value,
    pending: Option<PendingOffer>,
    context: Option<String>,
    osd: OsdPipe,
}

impl DaemonState {
    fn new() -> Self {
        let model_name = settings::value("model")
            .as_str()
            .unwrap_or("large-v3-turbo")
            .to_string();
        let cpu_model = settings::value("cpu_model")
            .as_str()
            .unwrap_or("small")
            .to_string();
        let device = settings::value("device")
            .as_str()
            .unwrap_or("auto")
            .to_string();
        let lang_setting = wire::env_var("LANG").unwrap_or_else(|| {
            settings::value("language")
                .as_str()
                .unwrap_or("layout")
                .to_string()
        });
        let engine = settings::value("engine")
            .as_str()
            .unwrap_or("auto")
            .to_string();
        let beam_size = settings::value("beam_size").as_i64().unwrap_or(5);
        let idle_s = settings::value("idle_s").as_f64().unwrap_or(0.0);
        let confirm_s = settings::value("confirm_s").as_f64().unwrap_or(8.0);
        Self {
            model_name,
            cpu_model,
            device,
            lang_setting,
            engine: engine.clone(),
            active_backend: engine,
            model_error: String::new(),
            beam_size,
            idle_s,
            confirm_s,
            state: "idle".into(),
            running: true,
            stop_now: false,
            last_active: Instant::now(),
            started: Instant::now(),
            sessions: 0,
            clients: 0,
            waiters: 0,
            last: json!({}),
            pending: None,
            context: None,
            osd: OsdPipe::new(),
        }
    }
}

/// End a session: back to "idle", count it, and wake `wait` clients + the serve loop.
fn mark_idle(st: &mut DaemonState) {
    st.sessions += 1;
    st.state = "idle".into();
    st.last_active = Instant::now();
    STATE_CV.notify_all();
    wake_loop();
}

fn finish_session_error(shared: &Arc<Mutex<DaemonState>>, err_msg: &str) {
    let say = format!("Error: {err_msg}");
    let osd_say = crate::i18n::osd_error_line(err_msg);
    append_log(&format!("session error: {err_msg}"));
    let mut st = lock(shared);
    st.model_error = err_msg.to_string();
    st.osd.send(&format!("fail {osd_say}"));
    st.last = json!({ "ok": false, "say": say, "text": "" });
    mark_idle(&mut st);
}

fn run_session(shared: Arc<Mutex<DaemonState>>) {
    crate::i18n::reload();
    let (lang_setting, ctx, confirm_s, engine_pref, model_name, cpu_model, device, beam_size) = {
        let mut st = lock(&shared);
        st.osd.send("listening");
        (
            st.lang_setting.clone(),
            st.context.clone(),
            st.confirm_s,
            st.engine.clone(),
            st.model_name.clone(),
            st.cpu_model.clone(),
            st.device.clone(),
            st.beam_size,
        )
    };
    let (mut lang, allowed) = wire::language_now(Some(&lang_setting));
    if lang.is_none() {
        if let Some(ref al) = allowed {
            if al.len() == 1 {
                lang = Some(al[0].clone());
            }
        }
    }
    append_log(&format!(
        "press: language {} (setting {}, choices {})",
        lang.as_deref().unwrap_or("detect"),
        lang_setting,
        allowed
            .as_ref()
            .map(|v| v.join(","))
            .unwrap_or_else(|| "any".into())
    ));

    let t0 = Instant::now();
    let mut cat = catalog::Catalog::load(None);

    // Deterministic test/no-model bypass OR real mic capture + Whisper STT
    let text = if let Some(fake) = wire::env_var("FAKE_TEXT") {
        let mut st = lock(&shared);
        st.state = "working".into();
        st.osd.send("working");
        fake
    } else if wire::env_var("NO_MODEL").as_deref() == Some("1") {
        let mut st = lock(&shared);
        st.state = "working".into();
        st.osd.send("working");
        String::new()
    } else {
        let rec = match listen_microphone(&shared) {
            Ok(r) => r,
            Err(e) => {
                finish_session_error(&shared, &e);
                return;
            }
        };
        if !rec.speech_seen || rec.pcm.is_empty() {
            let mut st = lock(&shared);
            st.osd.send(&format!("fail {}", crate::i18n::tr("Didn't hear a command")));
            st.last = json!({ "ok": false, "say": "Didn't hear a command", "text": "" });
            mark_idle(&mut st);
            return;
        }
        {
            let mut st = lock(&shared);
            st.state = "working".into();
            st.osd.send("working");
        }
        match transcribe_pcm(
            &rec.pcm,
            &cat,
            &engine_pref,
            &WhisperOpts {
                model_name: &model_name,
                cpu_model: &cpu_model,
                device: &device,
                lang: lang.as_deref(),
                beam_size,
            },
        ) {
            Ok((txt, backend_used)) => {
                if let Ok(mut st) = shared.lock() {
                    st.active_backend = backend_used.to_string();
                    st.model_error.clear();
                }
                txt
            }
            Err(e) => {
                finish_session_error(&shared, &e);
                return;
            }
        }
    };

    let ms = t0.elapsed().as_millis();
    let mut result = json!({ "ok": false, "say": "", "text": text });

    if text.trim().is_empty() {
        result["say"] = json!("Didn't hear a command");
        let mut st = lock(&shared);
        st.osd.send(&format!("fail {}", crate::i18n::tr("Didn't hear a command")));
        st.last = result;
        mark_idle(&mut st);
        return;
    }

    let norm_t = catalog::norm(&text);
    if HALLUCINATIONS.contains(&norm_t.as_str()) && !uk::has_cyrillic(&text) {
        result["say"] = json!("Didn't catch a command");
        append_log(&format!("heard {text:?} in {ms} ms: ignored"));
        let mut st = lock(&shared);
        st.osd.send(&format!("fail {}", crate::i18n::tr("Didn't catch a command")));
        st.last = result;
        mark_idle(&mut st);
        return;
    }

    if ctx.as_deref() == Some("name") {
        let trimmed = text.trim().trim_end_matches('.');
        let say = format!("Heard \"{}\"", text.trim());
        let osd_say = crate::i18n::osd_heard_name(text.trim());
        let ok = !trimmed.is_empty();
        result = json!({
            "ok": ok,
            "text": trimmed,
            "say": say,
            "did": [],
            "lang": lang,
        });
        append_log(&format!("heard a name {text:?} in {ms} ms"));
        let mut st = lock(&shared);
        st.osd.send(&format!("{}{}", if ok { "ok " } else { "fail " }, osd_say));
        st.last = result;
        mark_idle(&mut st);
        return;
    }

    if session_locked() {
        append_log(&format!("heard {text:?} in {ms} ms: blocked (session locked)"));
        let msg = "Screen is locked";
        let mut st = lock(&shared);
        st.pending = None;
        st.osd.send(&format!("fail {}", crate::i18n::tr(msg)));
        st.last = json!({ "ok": false, "say": msg, "text": text, "did": [], "lang": lang });
        mark_idle(&mut st);
        return;
    }

    result = actions::run_text(&text, &mut cat, None, None, ctx.as_deref());
    if let Some(obj) = result.as_object_mut() {
        obj.insert("lang".into(), json!(lang));
    }
    let ok = result.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let say = result
        .get("say")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let fixed_suffix = result
        .get("fixed")
        .and_then(Value::as_str)
        .map(|f| format!(" (fixed: '{f}')"))
        .unwrap_or_default();
    let dry_suffix = if result.get("dry_run").and_then(Value::as_bool) == Some(true) {
        " (dry run)"
    } else {
        ""
    };
    let quoted_text = format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"));
    append_log(&format!(
        "heard {quoted_text} in {ms} ms [{}] -> {}: {say}{fixed_suffix}{dry_suffix}",
        lang.as_deref().unwrap_or("?"),
        if ok { "OK" } else { "NO" }
    ));

    let mut st = lock(&shared);
    if !ok {
        if let Some(sug) = result.get("suggest").and_then(Value::as_str) {
            st.pending = Some(PendingOffer {
                text: sug.to_string(),
                until: Instant::now() + safe_secs(confirm_s, 0.5, 60.0),
                context: ctx,
            });
            st.osd.send(&format!(
                "ask \"{}\"  {say}",
                text.trim().trim_end_matches('.')
            ));
            st.last = result;
            mark_idle(&mut st);
            return;
        }
    }
    st.osd.send(&format!(
        "{}\"{}\"  {say}",
        if ok { "ok " } else { "fail " },
        text.trim().trim_end_matches('.')
    ));
    st.last = result;
    mark_idle(&mut st);
}

fn session_locked() -> bool {
    lockwatch::is_session_locked()
}

fn run_confirm(shared: Arc<Mutex<DaemonState>>, text: String, ctx: Option<String>) {
    if session_locked() {
        append_log(&format!("confirmed {text:?}: blocked (session locked)"));
        let msg = "Screen is locked";
        let mut st = lock(&shared);
        st.osd.send(&format!("fail {}", crate::i18n::tr(msg)));
        st.last = json!({ "ok": false, "say": msg, "text": text, "did": [] });
        mark_idle(&mut st);
        return;
    }
    let mut cat = catalog::Catalog::load(None);
    let result = actions::run_text(&text, &mut cat, None, None, ctx.as_deref());
    let ok = result.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let say = result
        .get("say")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let dry_suffix = if result.get("dry_run").and_then(Value::as_bool) == Some(true) {
        " (dry run)"
    } else {
        ""
    };
    let quoted_text = format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"));
    append_log(&format!(
        "confirmed {quoted_text} -> {}: {say}{dry_suffix}",
        if ok { "OK" } else { "NO" }
    ));
    let mut st = lock(&shared);
    st.osd
        .send(&format!("{}\"{text}\"  {say}", if ok { "ok " } else { "fail " }));
    st.last = result;
    mark_idle(&mut st);
}

fn handle_request(shared: &Arc<Mutex<DaemonState>>, req: &Value) -> Value {
    let cmd = req.get("cmd").and_then(Value::as_str).unwrap_or("");
    match cmd {
        "toggle" => {
            if session_locked() {
                let mut st = lock(shared);
                st.pending = None;
                st.osd
                    .send(&format!("fail {}", crate::i18n::tr("Screen is locked")));
                return json!({ "ok": false, "state": "locked", "say": "Screen is locked" });
            }
            let mut st = lock(shared);
            let offer = st.pending.take();
            if st.state == "idle" {
                if let Some(off) = offer {
                    if Instant::now() < off.until {
                        st.state = "working".into();
                        let text = off.text.clone();
                        let ctx = off.context.clone();
                        let s2 = Arc::clone(shared);
                        thread::spawn(move || run_confirm(s2, text, ctx));
                        return json!({ "ok": true, "state": "confirming", "text": off.text });
                    }
                }
                st.state = "listening".into();
                st.context = match req.get("for").and_then(Value::as_str) {
                    Some("clock") => Some("clock".into()),
                    Some("name") => Some("name".into()),
                    _ => None,
                };
                st.stop_now = false;
                let s2 = Arc::clone(shared);
                thread::spawn(move || run_session(s2));
                json!({ "ok": true, "state": "listening" })
            } else if st.state == "listening" {
                st.stop_now = true;
                json!({ "ok": true, "state": "stopping" })
            } else {
                json!({ "ok": true, "state": st.state })
            }
        }
        "status" => {
            let st = lock(shared);
            let offer = st
                .pending
                .as_ref()
                .filter(|o| Instant::now() < o.until)
                .map(|o| o.text.as_str());
            let has_backend = find_whisper_cli_and_model().is_some()
                || discover_speech_python().is_some()
                || (paths::in_test() && wire::env_var("STT_CMD").is_some());
            json!({
                "ok": true,
                "state": st.state,
                "model": st.model_name,
                "device": st.device,
                "language": st.lang_setting,
                "engine": st.active_backend,
                "model_loaded": has_backend,
                "model_error": st.model_error,
                "idle_s": st.idle_s,
                "pid": std::process::id(),
                "dry_run": wire::forced_dry_run(),
                "last": st.last,
                "offer": offer,
            })
        }
        "wait" => {
            let secs = req.get("timeout").and_then(Value::as_f64).unwrap_or(60.0);
            let deadline = Instant::now() + safe_secs(secs, 0.1, MAX_WAIT_S);
            let mut st = lock(shared);
            if st.waiters >= MAX_WAITERS {
                return json!({ "ok": false, "error": "too many waiters" });
            }
            st.waiters += 1;
            let res = loop {
                if st.state == "idle" {
                    break json!({ "ok": true, "last": st.last });
                }
                let now = Instant::now();
                if now >= deadline {
                    break json!({ "ok": false, "error": "timeout" });
                }
                st = STATE_CV
                    .wait_timeout(st, deadline - now)
                    .map(|(g, _)| g)
                    .unwrap_or_else(|e| e.into_inner().0);
            };
            st.waiters = st.waiters.saturating_sub(1);
            res
        }
        "quit" => {
            let mut st = lock(shared);
            st.stop_now = true;
            st.running = false;
            drop(st);
            wake_loop();
            json!({ "ok": true })
        }
        _ => {
            // Never echo a huge hostile request back in full.
            let shown: String = cmd.chars().take(64).collect();
            json!({ "ok": false, "error": format!("unknown command {shown:?}") })
        }
    }
}

/// Send one JSON request to the daemon socket (verifying peer UID via `SO_PEERCRED`).
pub fn send_request(path: &Path, req: &Value, timeout: Duration) -> Result<Value, String> {
    let mut stream = UnixStream::connect(path).map_err(|e| e.to_string())?;
    let cred = ipc::peer_cred(&stream).map_err(|e| e.to_string())?;
    if cred.uid != paths::effective_uid() {
        return Err("refusing socket owned by another user".into());
    }
    stream.set_read_timeout(Some(timeout)).ok();
    stream.set_write_timeout(Some(timeout)).ok();
    let line = format!("{}\n", req);
    stream.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(stream);
    let mut resp = String::new();
    reader.read_line(&mut resp).map_err(|e| e.to_string())?;
    if resp.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(&resp).map_err(|e| e.to_string())
}

/// Bind a non-blocking AF_UNIX socket with `0600` set BEFORE `bind(2)` (refusing symlinks).
fn bind_unix_0600_nonblocking(path: &Path) -> std::io::Result<UnixListener> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing symlink socket path",
            ));
        }
        fs::remove_file(path)?;
    }
    let bytes = path.as_os_str().as_bytes();
    if bytes.is_empty() || bytes.len() > SUN_PATH_MAX {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid socket path length",
        ));
    }
    // SAFETY: creating a local AF_UNIX non-blocking CLOEXEC stream socket.
    let raw_fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    };
    if raw_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: newly created fd owned here.
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    // Apply 0600 BEFORE bind(2) so the created socket inode is never world-accessible.
    if unsafe { libc::fchmod(owned.as_raw_fd(), 0o600) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (dst, &src) in addr.sun_path.iter_mut().zip(bytes.iter()) {
        *dst = src as libc::c_char;
    }
    let addr_len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1)
        as libc::socklen_t;
    // SAFETY: valid initialized sockaddr_un.
    if unsafe {
        libc::bind(
            owned.as_raw_fd(),
            (&addr as *const libc::sockaddr_un).cast(),
            addr_len,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    let verify = (|| -> std::io::Result<()> {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        let sock_meta = fs::symlink_metadata(path)?;
        if !sock_meta.file_type().is_socket()
            || sock_meta.uid() != paths::effective_uid()
            || (sock_meta.permissions().mode() & 0o777) != 0o600
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "socket inode failed 0600 ownership check",
            ));
        }
        if unsafe { libc::listen(owned.as_raw_fd(), 64) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    })();
    if let Err(e) = verify {
        let _ = fs::remove_file(path);
        return Err(e);
    }
    Ok(UnixListener::from(owned))
}

/// Serve one client: read at most `MAX_REQUEST_BYTES` of one line, answer, close.
fn serve_client(shared: Arc<Mutex<DaemonState>>, stream: UnixStream) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let mut reader = BufReader::new((&stream).take(MAX_REQUEST_BYTES));
    let mut line = String::new();
    if reader.read_line(&mut line).is_ok() {
        let trimmed = line.trim();
        let reply = if trimmed == "PING" {
            "PONG\n".to_string()
        } else {
            let req: Value =
                serde_json::from_str(trimmed).unwrap_or_else(|_| json!({ "cmd": trimmed }));
            let resp = handle_request(&shared, &req);
            format!("{resp}\n")
        };
        let mut w = &stream;
        let _ = w.write_all(reply.as_bytes());
    }
    {
        let mut st = lock(&shared);
        st.clients = st.clients.saturating_sub(1);
        st.last_active = Instant::now();
    }
    wake_loop();
}

/// Why the serve loop should stop now, or how long it may sleep (`None` = until woken).
fn exit_or_sleep(st: &mut DaemonState, now: Instant) -> Result<Option<Duration>, ()> {
    if !st.running || TERM.load(Ordering::Relaxed) {
        return Err(());
    }
    // Negative idle_s = stay forever; a busy daemon is woken by mark_idle().
    if st.idle_s < 0.0 || st.state != "idle" || st.clients > 0 {
        return Ok(None);
    }
    let idle = safe_secs(st.idle_s, 0.0, 3600.0);
    let mut deadline = st.last_active + idle;
    if st.sessions == 0 {
        deadline = deadline.max(st.started + Duration::from_secs(30));
    }
    if let Some(off) = st.pending.as_ref().filter(|o| now < o.until) {
        deadline = deadline.max(off.until);
    }
    if now >= deadline {
        st.running = false;
        return Err(());
    }
    Ok(Some(deadline - now))
}

fn poll_timeout_ms(d: Option<Duration>) -> libc::c_int {
    match d {
        None => -1,
        // Round up so we never wake a hair early and spin.
        Some(d) => d.as_millis().saturating_add(1).min(libc::c_int::MAX as u128) as libc::c_int,
    }
}

fn make_wake_pipe() -> Option<(RawFd, RawFd)> {
    let mut fds = [-1 as RawFd; 2];
    // SAFETY: pipe2 fills two fds we own from here on.
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
    (rc == 0).then_some((fds[0], fds[1]))
}

fn drain_fd(fd: RawFd) {
    let mut buf = [0u8; 64];
    // SAFETY: non-blocking read into a local buffer.
    while unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
}

pub fn serve() -> i32 {
    crate::i18n::reload();
    let path = wire::sock_path();
    if let Some(parent) = path.parent() {
        let _ = fs::DirBuilder::new().recursive(true).mode(0o700).create(parent);
    }
    // A live daemon already answers on this socket: never steal it (a stale file refuses).
    if let Ok(probe) = UnixStream::connect(&path) {
        if ipc::peer_cred(&probe).is_ok_and(|c| c.uid == paths::effective_uid()) {
            append_log("another daemon already listens; this one exits");
            return 0;
        }
    }
    let listener = match bind_unix_0600_nonblocking(&path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("nfua-voice --daemon: bind {} failed: {e}", path.display());
            return 1;
        }
    };
    let Some((wake_r, wake_w)) = make_wake_pipe() else {
        eprintln!("nfua-voice --daemon: cannot create wake pipe");
        let _ = fs::remove_file(&path);
        return 1;
    };
    WAKE_FD.store(wake_w, Ordering::Relaxed);
    install_term_handlers();

    let shared = Arc::new(Mutex::new(DaemonState::new()));
    append_log(&format!(
        "listening on {} (dry run {})",
        path.display(),
        wire::forced_dry_run()
    ));

    loop {
        // Accept everything queued (the listener is non-blocking), enforcing SO_PEERCRED + cap.
        let my_uid = paths::effective_uid();
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    let Ok(cred) = ipc::peer_cred(&stream) else {
                        drop(stream);
                        continue;
                    };
                    if cred.uid != my_uid {
                        drop(stream);
                        continue;
                    }
                    let accepted = {
                        let mut st = lock(&shared);
                        if st.clients >= MAX_ACTIVE_CLIENTS {
                            false
                        } else {
                            st.last_active = Instant::now();
                            st.clients += 1;
                            true
                        }
                    };
                    if !accepted {
                        drop(stream);
                        continue;
                    }
                    let s2 = Arc::clone(&shared);
                    if thread::Builder::new()
                        .name("nfua-voice-client".into())
                        .spawn(move || serve_client(s2, stream))
                        .is_err()
                    {
                        let mut st = lock(&shared);
                        st.clients = st.clients.saturating_sub(1);
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        drain_fd(wake_r);

        let sleep_for = match exit_or_sleep(&mut lock(&shared), Instant::now()) {
            Ok(d) => d,
            Err(()) => break,
        };
        // Zero idle wakeups: sleep until a client connects, a session ends, a quit /
        // signal arrives, or the idle-exit deadline passes.
        let mut fds = [
            libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: wake_r, events: libc::POLLIN, revents: 0 },
        ];
        // SAFETY: poll(2) on two valid fds owned by this function.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, poll_timeout_ms(sleep_for)) };
        if rc < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            // poll itself failed: back off instead of spinning.
            thread::sleep(Duration::from_millis(200));
        }
    }

    {
        let mut st = lock(&shared);
        st.stop_now = true;
        st.osd.close();
    }
    let _ = fs::remove_file(&path);
    WAKE_FD.store(-1, Ordering::Relaxed);
    // SAFETY: closing the two pipe fds we created above.
    unsafe {
        libc::close(wake_w);
        libc::close(wake_r);
    }
    append_log(if TERM.load(Ordering::Relaxed) { "stopped (signal)" } else { "stopped" });
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synth_pcm_chunk(amplitude: i16, samples: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(samples * 2);
        for i in 0..samples {
            let v = if i % 2 == 0 { amplitude } else { -amplitude };
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }

    #[test]
    fn test_wav_header_and_rms_vad_auto_stop_on_silence() {
        // 0.2s quiet -> 0.5s speech -> 1.5s silence
        let mut stream = Vec::new();
        stream.extend(synth_pcm_chunk(20, 3_200));
        stream.extend(synth_pcm_chunk(6_000, 8_000));
        stream.extend(synth_pcm_chunk(10, 24_000));

        assert!(pcm_s16le_rms(&synth_pcm_chunk(6_000, 1_600)) > 0.15);
        assert!(pcm_s16le_rms(&synth_pcm_chunk(10, 1_600)) < 0.001);

        let cfg = VadConfig {
            rms_threshold: 0.015,
            end_silence_s: 0.6,
            no_speech_s: 2.0,
            max_s: 10.0,
        };
        let rec = capture_pcm_with_vad(std::io::Cursor::new(&stream), &cfg, || false);
        assert!(rec.speech_seen);
        assert_eq!(rec.reason, "silence");
        assert!(rec.duration_s >= 1.2 && rec.duration_s < 1.6);

        let wav = encode_wav_s16le(&rec.pcm, SAMPLE_RATE);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(wav.len(), 44 + rec.pcm.len());
    }

    #[test]
    fn test_vad_no_speech_timeout() {
        let quiet = synth_pcm_chunk(15, 48_000); // 3.0s of silence
        let cfg = VadConfig {
            rms_threshold: 0.015,
            end_silence_s: 0.6,
            no_speech_s: 1.0,
            max_s: 5.0,
        };
        let rec = capture_pcm_with_vad(std::io::Cursor::new(&quiet), &cfg, || false);
        assert!(!rec.speech_seen);
        assert_eq!(rec.reason, "no speech");
        assert!(rec.duration_s >= 1.0 && rec.duration_s <= 1.2);
    }

    #[test]
    fn test_transcribe_pcm_via_custom_stt_cmd() {
        let pcm = synth_pcm_chunk(5_000, 8_000);
        let cat = catalog::Catalog::from_apps(Vec::new(), &std::collections::BTreeMap::new());
        // Verify WAV is created and passed to STT_CMD cleanly as positional "$1"
        let prev_harness = env::var_os("NFUA_HARNESS");
        env::set_var("NFUA_HARNESS", "1");
        env::set_var("NFUA_VOICE_STT_CMD", "test -s {wav} && echo 'volume up'");
        let res = transcribe_pcm(
            &pcm,
            &cat,
            "own",
            &WhisperOpts {
                model_name: "base",
                cpu_model: "base",
                device: "cpu",
                lang: Some("en"),
                beam_size: 1,
            },
        );
        env::remove_var("NFUA_VOICE_STT_CMD");
        match prev_harness {
            Some(v) => env::set_var("NFUA_HARNESS", v),
            None => env::remove_var("NFUA_HARNESS"),
        }
        let (txt, backend) = res.expect("custom STT should succeed");
        assert_eq!(txt, "volume up");
        assert_eq!(backend, "custom");
    }

    fn test_state() -> Arc<Mutex<DaemonState>> {
        let mut st = DaemonState::new();
        st.idle_s = 0.0;
        Arc::new(Mutex::new(st))
    }

    #[test]
    fn test_safe_secs_never_panics() {
        assert_eq!(safe_secs(f64::NAN, 0.1, 10.0), Duration::from_secs_f64(0.1));
        assert_eq!(safe_secs(f64::INFINITY, 0.1, 10.0), Duration::from_secs_f64(0.1));
        assert_eq!(safe_secs(1e300, 0.1, 10.0), Duration::from_secs(10));
        assert_eq!(safe_secs(-5.0, 0.5, 60.0), Duration::from_secs_f64(0.5));
        assert_eq!(safe_secs(8.0, 0.5, 60.0), Duration::from_secs(8));
    }

    #[test]
    fn test_hostile_requests_do_not_panic() {
        let shared = test_state();
        // Idle: wait returns at once even with an absurd timeout (used to panic in Duration).
        for t in [json!(1e300), json!(-1), json!("soon"), json!(null)] {
            let r = handle_request(&shared, &json!({ "cmd": "wait", "timeout": t }));
            assert_eq!(r["ok"], json!(true), "{t}");
        }
        // Busy: a negative timeout is clamped and times out quickly.
        lock(&shared).state = "working".into();
        let t0 = Instant::now();
        let r = handle_request(&shared, &json!({ "cmd": "wait", "timeout": -100 }));
        assert_eq!(r["error"], json!("timeout"));
        assert!(t0.elapsed() < Duration::from_secs(2));
        // A waiter is woken by mark_idle() instead of polling.
        let s2 = Arc::clone(&shared);
        let waiter = thread::spawn(move || handle_request(&s2, &json!({ "cmd": "wait", "timeout": 30 })));
        thread::sleep(Duration::from_millis(50));
        mark_idle(&mut lock(&shared));
        let r = waiter.join().unwrap();
        assert_eq!(r["ok"], json!(true));
        // Unknown / non-object requests.
        let long = "x".repeat(10_000);
        let r = handle_request(&shared, &json!({ "cmd": long }));
        assert!(r["error"].as_str().unwrap().len() < 100);
        assert_eq!(handle_request(&shared, &json!([1, 2]))["ok"], json!(false));
        assert_eq!(handle_request(&shared, &json!({ "cmd": 7 }))["ok"], json!(false));
    }

    #[test]
    fn test_serve_client_caps_oversized_request() {
        let shared = test_state();
        let (server, client) = UnixStream::pair().unwrap();
        lock(&shared).clients = 1;
        let s2 = Arc::clone(&shared);
        let h = thread::spawn(move || serve_client(s2, server));
        let writer = {
            let mut c2 = client.try_clone().unwrap();
            thread::spawn(move || {
                let _ = c2.write_all(&vec![b'a'; 512 * 1024]);
            })
        };
        client.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut resp = String::new();
        BufReader::new(&client).read_line(&mut resp).unwrap();
        h.join().unwrap();
        let _ = client.shutdown(std::net::Shutdown::Both);
        let _ = writer.join();
        let v: Value = serde_json::from_str(resp.trim()).unwrap();
        assert_eq!(v["ok"], json!(false));
        assert_eq!(lock(&shared).clients, 0);
    }

    #[test]
    fn test_exit_or_sleep_decisions() {
        let shared = test_state();
        let mut st = lock(&shared);
        let now = Instant::now();
        // Fresh daemon, no session yet: sleeps until the 30 s start grace ends.
        let d = exit_or_sleep(&mut st, now).unwrap().unwrap();
        assert!(d > Duration::from_secs(25) && d <= Duration::from_secs(30));
        // After a session with idle_s = 0 it exits...
        st.sessions = 1;
        st.last_active = now - Duration::from_secs(1);
        assert!(exit_or_sleep(&mut st, now).is_err());
        st.running = true;
        // ...but never while a client is being answered or a session runs.
        st.clients = 1;
        assert_eq!(exit_or_sleep(&mut st, now), Ok(None));
        st.clients = 0;
        st.state = "listening".into();
        assert_eq!(exit_or_sleep(&mut st, now), Ok(None));
        st.state = "idle".into();
        // A pending offer keeps it alive until the offer expires.
        st.pending = Some(PendingOffer { text: "next track".into(), until: now + Duration::from_secs(5), context: None });
        let d = exit_or_sleep(&mut st, now).unwrap().unwrap();
        assert!(d > Duration::from_secs(4));
        st.pending = None;
        // idle_s = -1: stay forever, sleep with no timeout at all.
        st.idle_s = -1.0;
        assert_eq!(exit_or_sleep(&mut st, now), Ok(None));
        assert_eq!(poll_timeout_ms(None), -1);
        assert_eq!(poll_timeout_ms(Some(Duration::from_secs(u64::MAX))), libc::c_int::MAX);
        // quit
        st.running = false;
        assert!(exit_or_sleep(&mut st, now).is_err());
    }

    #[test]
    fn test_faster_whisper_cmd_uses_isolated_python_and_safe_cwd() {
        let opts = WhisperOpts {
            model_name: "base",
            cpu_model: "base",
            device: "cpu",
            lang: Some("en"),
            beam_size: 2,
        };
        let cmd = build_faster_whisper_cmd(
            Path::new("/opt/venv/bin/python"),
            Path::new("/tmp/sample.wav"),
            &opts,
            "Open Chrome.",
        );
        let argv: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(argv.first().map(String::as_str), Some("-I"));
        assert_eq!(argv.get(1).map(String::as_str), Some("-c"));
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/")));
        let envs: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|x| x.to_string_lossy().into_owned()),
                )
            })
            .collect();
        for key in ["PYTHONPATH", "PYTHONHOME", "PYTHONSTARTUP", "PYTHONUSERBASE", "PYTHONINSPECT"] {
            assert!(
                envs.iter().any(|(k, v)| k == key && v.is_none()),
                "expected {key} to be removed"
            );
        }
    }

    #[test]
    fn test_toggle_refuses_when_lockwatch_reports_locked() {
        let prev_test = env::var_os("NFUA_LOCK_TEST");
        let prev_state = env::var_os("NFUA_LOCK_STATE");
        env::set_var("NFUA_LOCK_TEST", "1");
        env::set_var("NFUA_LOCK_STATE", "locked");

        let shared = test_state();
        lock(&shared).pending = Some(PendingOffer {
            text: "open chrome".into(),
            until: Instant::now() + Duration::from_secs(30),
            context: None,
        });
        let resp = handle_request(&shared, &json!({ "cmd": "toggle" }));
        assert_eq!(resp["ok"], json!(false));
        assert_eq!(resp["state"], json!("locked"));
        assert!(lock(&shared).pending.is_none());

        match prev_test {
            Some(v) => env::set_var("NFUA_LOCK_TEST", v),
            None => env::remove_var("NFUA_LOCK_TEST"),
        }
        match prev_state {
            Some(v) => env::set_var("NFUA_LOCK_STATE", v),
            None => env::remove_var("NFUA_LOCK_STATE"),
        }
    }

    #[test]
    fn test_log_and_temp_file_hygiene_and_engine_peer_uid() {
        use std::os::unix::fs::symlink;

        let dir = env::temp_dir().join(format!("nfua-voice-hygiene-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        paths::create_dir_0700(&dir).unwrap();

        // 1. append_log_to creates 0600 file and refuses symlinks
        let log_file = dir.join("voice.log");
        append_log_to(&log_file, "hello");
        let meta = fs::symlink_metadata(&log_file).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert!(fs::read_to_string(&log_file).unwrap().contains("hello"));

        let victim = dir.join("victim.txt");
        fs::write(&victim, "keep").unwrap();
        let sym_log = dir.join("sym.log");
        symlink(&victim, &sym_log).unwrap();
        append_log_to(&sym_log, "injected");
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");

        // 2. write_private_temp_file uses O_CREAT|O_EXCL|O_NOFOLLOW + 0600
        let tmp_ok = dir.join("audio.wav");
        {
            let guard = write_private_temp_file(&tmp_ok, b"RIFF").unwrap();
            let tmeta = fs::symlink_metadata(&guard.0).unwrap();
            assert_eq!(tmeta.permissions().mode() & 0o777, 0o600);
            // Existing path must be refused
            assert!(write_private_temp_file(&tmp_ok, b"overwrite").is_err());
        }
        assert!(!tmp_ok.exists());

        let sym_tmp = dir.join("sym.wav");
        symlink(&victim, &sym_tmp).unwrap();
        assert!(write_private_temp_file(&sym_tmp, b"pwn").is_err());
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");

        // 3. engine_ask_socket verifies same-UID peer and parses JSON response
        let sock_path = dir.join("engine.sock");
        let listener = bind_unix_0600_nonblocking(&sock_path).unwrap();
        let srv = thread::spawn(move || {
            let dl = Instant::now() + Duration::from_secs(2);
            while Instant::now() < dl {
                if let Ok((mut s, _)) = listener.accept() {
                    let mut req = String::new();
                    let _ = BufReader::new(&s).read_line(&mut req);
                    let _ = s.write_all(b"{\"ok\":true,\"model_loaded\":true}\n");
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
        });
        let resp = engine_ask_socket(&sock_path, "status", Duration::from_secs(2))
            .expect("same-uid engine socket responds");
        assert_eq!(resp["ok"], json!(true));
        srv.join().unwrap();

        let _ = fs::remove_dir_all(&dir);
    }
}
