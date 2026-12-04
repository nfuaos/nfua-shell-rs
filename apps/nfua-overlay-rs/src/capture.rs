//! Native Rust capture controller matching `nfua_overlay/{gsr,plan,engine,hotkeys,bench}.py`:
//! - `gpu-screen-recorder` (with `$NFUA_OVERLAY_RECORDER` / `$NFUA_OVERLAY_GSR` test hooks,
//!   exact CLI flags, `SIGRTMIN` / `SIGUSR1` / `SIGINT` protocol, `pw-loopback` + `pactl` mic node)
//! - Automatic `ffmpeg` (`x11grab` + NVENC / software fallback) when GSR is unavailable or
//!   cannot capture the focused desktop window
//! - Atomic `$XDG_RUNTIME_DIR/nfua/overlay/state.json` writer + `last-clip` persistence
//! - Full-screen `snip --full --output <path>` screenshot runner & `bench.json` state manager.

use std::collections::VecDeque;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nfua_common_rs::paths;
use serde_json::{json, Value};

use crate::panel::CaptureState;
use crate::replay::{self, RecorderProcess, ReplayConfig};
use crate::settings::{self, BenchSettings, OverlaySettings};

pub const MIC_NODE: &str = "nfua-overlay-mic";

/// Longest game folder / file-name prefix in chars (a file name must stay under 255 bytes).
const GAME_NAME_MAX: usize = 64;

/// Turn a window class (or any caller-given game name) into one safe path component:
/// separators, control and reserved characters become `_`, leading dots are dropped so
/// `.` / `..` can never climb out of the clips folder, and the length is capped.
pub fn safe_game_name(raw: &str) -> String {
    let mapped: String = raw
        .chars()
        .map(|c| {
            if c.is_control()
                || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = mapped.trim().trim_start_matches('.').trim();
    let capped: String = trimmed.chars().take(GAME_NAME_MAX).collect();
    let capped = capped.trim_end();
    if capped.is_empty() {
        "Desktop".to_string()
    } else {
        capped.to_string()
    }
}

/// A duration in seconds from an env test hook; garbage, `nan` and `inf` fall back to
/// `default` (`Duration::from_secs_f64` panics on NaN, and `NaN.clamp()` stays NaN).
fn env_secs(name: &str, default: f64, lo: f64, hi: f64) -> f64 {
    secs_or(env::var(name).ok().as_deref(), default, lo, hi)
}

fn secs_or(raw: Option<&str>, default: f64, lo: f64, hi: f64) -> f64 {
    raw.and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(default)
        .clamp(lo, hi)
}

struct InflightGuard(Arc<AtomicUsize>);

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Events emitted asynchronously by background capture/screenshot threads for the UI loop.
#[derive(Debug, Clone)]
pub enum CaptureEvent {
    RecordingSaved {
        path: String,
        seconds: i64,
        game: String,
    },
    ReplaySaved {
        path: String,
        seconds: Option<i64>,
        game: String,
    },
    ScreenshotSaved {
        path: String,
    },
    Error {
        title: String,
        message: String,
    },
}

fn unix_now_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn local_stamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as libc::time_t)
        .unwrap_or(0);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&secs, &mut tm);
    }
    format!(
        "{:04}-{:02}-{:02} {:02}-{:02}-{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

pub fn unique_path(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    for n in 2..10_000 {
        let name = if ext.is_empty() {
            format!("{stem} ({n})")
        } else {
            format!("{stem} ({n}).{ext}")
        };
        let cand = parent.join(name);
        if !cand.exists() {
            return cand;
        }
    }
    path.to_path_buf()
}

fn is_executable(p: &Path) -> bool {
    fs::metadata(p)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

pub fn which_bin(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        let p = PathBuf::from(name);
        return if is_executable(&p) { Some(p) } else { None };
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(name);
        if is_executable(&cand) {
            return Some(cand);
        }
    }
    None
}

/// Resolve recorder binary: `$NFUA_OVERLAY_RECORDER` -> `$NFUA_OVERLAY_GSR` ->
/// `gpu-screen-recorder` in `$PATH` or `~/.local/bin/gpu-screen-recorder`.
pub fn gsr_binary() -> Option<PathBuf> {
    for var in ["NFUA_OVERLAY_RECORDER", "NFUA_OVERLAY_GSR"] {
        if let Ok(val) = env::var(var) {
            if !val.is_empty() {
                let p = PathBuf::from(&val);
                return if is_executable(&p) { Some(p) } else { None };
            }
        }
    }
    if let Some(p) = which_bin("gpu-screen-recorder") {
        return Some(p);
    }
    let local = paths::home_dir()
        .join(".local")
        .join("bin")
        .join("gpu-screen-recorder");
    if is_executable(&local) {
        Some(local)
    } else {
        None
    }
}

pub fn ffmpeg_binary() -> Option<PathBuf> {
    if let Ok(val) = env::var("NFUA_OVERLAY_FFMPEG") {
        if !val.is_empty() {
            let p = PathBuf::from(&val);
            return if is_executable(&p) { Some(p) } else { None };
        }
    }
    which_bin("ffmpeg")
}

pub fn snip_binary() -> Option<PathBuf> {
    if let Ok(val) = env::var("NFUA_OVERLAY_SNIP") {
        if !val.is_empty() {
            let p = PathBuf::from(&val);
            return if is_executable(&p) { Some(p) } else { None };
        }
    }
    which_bin("nfua-snip")
        .or_else(|| which_bin("snip"))
        .or_else(|| {
            let local = paths::home_dir().join(".local").join("bin").join("snip");
            if is_executable(&local) {
                Some(local)
            } else {
                None
            }
        })
}

/// Build the exact `gpu-screen-recorder` argv matching `nfua_overlay/gsr.py::argv()`.
pub fn build_gsr_argv(
    cfg: &OverlaySettings,
    size: (u32, u32),
    outdir: &Path,
    recdir: &Path,
    tracks: &[String],
    replay_seconds: i64,
) -> Vec<String> {
    let (w, h) = cfg.out_size(size.0, size.1);
    let codec = match cfg.codec.as_str() {
        "h264" => "h264",
        "av1" => "av1",
        _ => "hevc",
    };
    let mut args = vec![
        "-w".to_string(),
        "focused".to_string(),
        "-s".to_string(),
        format!("{w}x{h}"),
        "-f".to_string(),
        cfg.fps.to_string(),
        "-k".to_string(),
        codec.to_string(),
        "-bm".to_string(),
        "cbr".to_string(),
        "-q".to_string(),
        (cfg.bitrate_now() * 1000).to_string(),
        "-c".to_string(),
        cfg.container.clone(),
        "-r".to_string(),
        replay_seconds.max(2).to_string(),
        "-o".to_string(),
        outdir.to_string_lossy().into_owned(),
        "-ro".to_string(),
        recdir.to_string_lossy().into_owned(),
        "-cursor".to_string(),
        if cfg.cursor { "yes" } else { "no" }.to_string(),
        "-v".to_string(),
        "no".to_string(),
    ];
    for t in tracks {
        args.push("-a".to_string());
        args.push(t.clone());
    }
    if !tracks.is_empty() {
        args.push("-ac".to_string());
        args.push("aac".to_string());
    }
    args
}

/// Build an `ffmpeg` `x11grab` recording command matching `nfua_overlay/plan.py`.
pub fn build_ffmpeg_record_argv(
    cfg: &OverlaySettings,
    display: &str,
    scr: (i32, i32, u32, u32),
    out_path: &Path,
) -> Vec<String> {
    let (sx, sy, sw, sh) = scr;
    let (ow, oh) = cfg.out_size(sw, sh);
    let enc = choose_ffmpeg_encoder(&cfg.codec);
    let br = cfg.bitrate_now();
    let fps = cfg.fps.clamp(15, 120);
    let mut args = vec![
        "-hide_banner".to_string(),
        "-loglevel".to_string(),
        "warning".to_string(),
        "-y".to_string(),
    ];
    if enc.ends_with("_nvenc") {
        args.extend([
            "-init_hw_device".to_string(),
            "cuda=cu".to_string(),
            "-filter_hw_device".to_string(),
            "cu".to_string(),
        ]);
    }
    args.extend([
        "-thread_queue_size".to_string(),
        "64".to_string(),
        "-f".to_string(),
        "x11grab".to_string(),
        "-framerate".to_string(),
        fps.to_string(),
        "-draw_mouse".to_string(),
        if cfg.cursor { "1" } else { "0" }.to_string(),
        "-video_size".to_string(),
        format!("{sw}x{sh}"),
        "-i".to_string(),
        format!("{display}+{sx},{sy}"),
    ]);
    let scaled = (ow, oh) != (sw, sh);
    if enc.ends_with("_nvenc") {
        let vf = if scaled {
            format!("hwupload_cuda,scale_cuda={ow}:{oh}")
        } else {
            "hwupload_cuda".to_string()
        };
        args.extend([
            "-vf".to_string(),
            vf,
            "-c:v".to_string(),
            enc.clone(),
            "-preset".to_string(),
            "p4".to_string(),
            "-tune".to_string(),
            "ll".to_string(),
        ]);
    } else {
        let vf = if scaled {
            format!("scale={ow}:{oh},format=yuv420p")
        } else {
            "format=yuv420p".to_string()
        };
        args.extend(["-vf".to_string(), vf, "-c:v".to_string(), enc.clone()]);
        if enc == "libx264" || enc == "libx265" {
            args.extend([
                "-preset".to_string(),
                "ultrafast".to_string(),
                "-tune".to_string(),
                "zerolatency".to_string(),
            ]);
        }
    }
    args.extend([
        "-g".to_string(),
        (fps * 2).to_string(),
        "-bf".to_string(),
        "0".to_string(),
        "-b:v".to_string(),
        format!("{br}M"),
        "-maxrate".to_string(),
        format!("{br}M"),
        "-bufsize".to_string(),
        format!("{}M", br * 2),
        out_path.to_string_lossy().into_owned(),
    ]);
    args
}

fn choose_ffmpeg_encoder(codec: &str) -> String {
    if let Ok(forced) = env::var("NFUA_OVERLAY_ENCODER") {
        if !forced.is_empty() {
            return forced;
        }
    }
    let nvidia_ok = Path::new("/proc/driver/nvidia/gpus").is_dir();
    if nvidia_ok {
        let hw = match codec {
            "h264" => "h264_nvenc",
            "av1" => "av1_nvenc",
            _ => "hevc_nvenc",
        };
        if let Some(ff) = ffmpeg_binary() {
            if let Ok(out) = Command::new(ff)
                .args(["-hide_banner", "-encoders"])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
            {
                let text = String::from_utf8_lossy(&out.stdout);
                if text.lines().any(|l| l.split_whitespace().nth(1) == Some(hw)) {
                    return hw.to_string();
                }
            }
        }
    }
    "libx264".to_string()
}

fn set_pdeathsig_cmd(cmd: &mut Command) {
    // SAFETY: `prctl(PR_SET_PDEATHSIG, SIGTERM)` is async-signal-safe in the forked child.
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
}

/// Overlay's virtual PipeWire microphone loopback (`pw-loopback` + `pactl`).
struct MicLoopback {
    child: Option<Child>,
    pactl: Option<PathBuf>,
}

impl MicLoopback {
    fn start(source: &str, gain_db: i64, muted: bool) -> Option<Self> {
        let loop_bin = env::var("NFUA_OVERLAY_PW_LOOPBACK")
            .ok()
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| is_executable(p))
            .or_else(|| {
                if paths::in_test() || settings::has_recorder_override() {
                    None
                } else {
                    which_bin("pw-loopback")
                }
            })?;
        let pactl = env::var("NFUA_OVERLAY_PACTL")
            .ok()
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| is_executable(p))
            .or_else(|| which_bin("pactl"));

        let cap = if source.is_empty() {
            "node.passive=true stream.dont-remix=true".to_string()
        } else {
            format!("node.passive=true stream.dont-remix=true target.object={source}")
        };
        let play = format!(
            "media.class=Audio/Source node.name={MIC_NODE} node.virtual=true node.description=\"NFUA Overlay microphone\""
        );
        let mut cmd = Command::new(loop_bin);
        cmd.args([
            "-n",
            MIC_NODE,
            &format!("--capture-props={cap}"),
            &format!("--playback-props={play}"),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        set_pdeathsig_cmd(&mut cmd);
        let mut child = cmd.spawn().ok()?;
        thread::sleep(Duration::from_millis(250));
        if child.try_wait().ok().flatten().is_some() {
            return None;
        }
        let me = Self {
            child: Some(child),
            pactl,
        };
        if gain_db != 0 {
            me.set_gain(gain_db);
        }
        if muted {
            me.set_muted(true);
        }
        Some(me)
    }

    fn set_gain(&self, db: i64) -> bool {
        let Some(ref pactl) = self.pactl else {
            return false;
        };
        Command::new(pactl)
            .args(["set-source-volume", MIC_NODE, &format!("{db}dB")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    fn set_muted(&self, muted: bool) -> bool {
        let Some(ref pactl) = self.pactl else {
            return false;
        };
        Command::new(pactl)
            .args(["set-source-mute", MIC_NODE, if muted { "1" } else { "0" }])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    fn stop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let pid = c.id() as libc::pid_t;
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if c.try_wait().ok().flatten().is_some() {
                    return;
                }
                thread::sleep(Duration::from_millis(30));
            }
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for MicLoopback {
    fn drop(&mut self) {
        self.stop();
    }
}

struct GsrBackend {
    proc: RecorderProcess,
    mic: Option<MicLoopback>,
    mic_open: bool,
    buffer_seconds: i64,
    size: (u32, u32),
    /// Where the recorder drops replays before they are moved to their final name.
    replay_incoming: PathBuf,
    /// Settings the buffer was started with; `None` when it was started for a recording only.
    replay: Option<ReplayConfig>,
}

impl GsrBackend {
    fn start(
        exe: &Path,
        cfg: &OverlaySettings,
        display: &str,
        size: (u32, u32),
        mic_muted: bool,
        replay_target: Option<&str>,
    ) -> Result<Self, String> {
        // Inside the final folders, so that moving a finished clip is a rename.
        let replay_incoming = cfg.replay.dir_path().join(".nfua-overlay-incoming");
        let recdir = settings::clips_root(cfg)
            .join(".nfua-overlay-incoming")
            .join("recording");
        fs::create_dir_all(&replay_incoming).map_err(|e| format!("create replay dir: {e}"))?;
        fs::create_dir_all(&recdir).map_err(|e| format!("create rec dir: {e}"))?;

        let mut tracks: Vec<String> = Vec::new();
        let mut mic_loop: Option<MicLoopback> = None;
        let mut mic_open = false;
        if replay_target.is_some() {
            if !cfg.replay.audio.is_empty() {
                tracks.push(cfg.replay.audio.clone());
            }
        } else if cfg.desktop_audio {
            tracks.push(if cfg.desktop_source.is_empty() {
                "default_output".to_string()
            } else {
                cfg.desktop_source.clone()
            });
        }
        if cfg.mic {
            mic_loop = MicLoopback::start(&cfg.mic_source, cfg.mic_gain_db, mic_muted);
            if mic_loop.is_some() {
                tracks.push(MIC_NODE.to_string());
            } else {
                tracks.push(if cfg.mic_source.is_empty() {
                    "default_input".to_string()
                } else {
                    cfg.mic_source.clone()
                });
            }
            mic_open = true;
        }
        if tracks.len() == 2 {
            let mixed = format!("{}|{}", tracks[0], tracks[1]);
            if cfg.separate_tracks {
                tracks = vec![mixed, tracks[0].clone(), tracks[1].clone()];
            } else {
                tracks = vec![mixed];
            }
        }

        let buffer_seconds = cfg.replay_seconds.max(2);
        let argv = match replay_target {
            Some(target) => {
                replay::build_argv(cfg, target, size, &replay_incoming, &recdir, &tracks)
            }
            None => build_gsr_argv(cfg, size, &replay_incoming, &recdir, &tracks, buffer_seconds),
        };

        let default_settle = if settings::has_recorder_override() {
            0.15f64
        } else {
            1.5f64
        };
        let settle_secs = env_secs("NFUA_OVERLAY_GSR_SETTLE", default_settle, 0.05, 5.0);
        let proc = RecorderProcess::spawn(
            exe,
            &argv,
            display,
            &recdir,
            &settings::state_dir().join("capture.log"),
            Duration::from_secs_f64(settle_secs),
        )?;

        Ok(Self {
            proc,
            mic: mic_loop,
            mic_open,
            buffer_seconds,
            size,
            replay_incoming,
            replay: replay_target.map(|_| cfg.replay.clone()),
        })
    }

    fn alive(&mut self) -> bool {
        self.proc.alive()
    }

    fn toggle_record(&mut self, want: bool) -> bool {
        if self.proc.is_recording() == want {
            return true;
        }
        if !self.proc.signal(libc::SIGRTMIN()) {
            return false;
        }
        let confirm_secs = env_secs("NFUA_OVERLAY_GSR_CONFIRM", 3.0, 0.3, 15.0);
        self.proc
            .wait_recording(want, Duration::from_secs_f64(confirm_secs))
    }

    /// Returns the length the recorder saves, or `None` when it is not running.
    fn save_replay(&mut self, seconds: Option<i64>) -> Option<i64> {
        let (sig, secs) = replay::save_plan(seconds, self.buffer_seconds);
        self.proc.signal(sig).then_some(secs)
    }

    fn set_mic_muted(&self, muted: bool) {
        if let Some(ref m) = self.mic {
            m.set_muted(muted);
        }
    }

    fn set_mic_gain(&self, db: i64) {
        if let Some(ref m) = self.mic {
            let _ = m.set_gain(db);
        }
    }

    fn last_error(&self) -> String {
        self.proc.last_error()
    }
}

struct FfmpegBackend {
    child: Child,
    out_path: PathBuf,
}

impl FfmpegBackend {
    fn start(
        exe: &Path,
        cfg: &OverlaySettings,
        display: &str,
        scr: (i32, i32, u32, u32),
        out_path: PathBuf,
    ) -> Result<Self, String> {
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create clips dir: {e}"))?;
        }
        let argv = build_ffmpeg_record_argv(cfg, display, scr, &out_path);
        let log_dir = settings::state_dir();
        let _ = fs::create_dir_all(&log_dir);
        let log_path = log_dir.join("capture.log");
        if let Ok(mut f) = File::create(&log_path) {
            let _ = writeln!(f, "{} {}", exe.display(), argv.join(" "));
        }
        let err_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .map(Stdio::from)
            .unwrap_or_else(|_| Stdio::null());

        let mut cmd = Command::new(exe);
        cmd.args(&argv)
            .env("DISPLAY", display)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(err_file);
        set_pdeathsig_cmd(&mut cmd);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn {}: {e}", exe.display()))?;

        thread::sleep(Duration::from_millis(250));
        if let Ok(Some(st)) = child.try_wait() {
            let tail = fs::read_to_string(&log_path)
                .ok()
                .and_then(|s| s.lines().rev().find(|l| !l.trim().is_empty()).map(str::to_string))
                .unwrap_or_else(|| format!("exit {st}"));
            return Err(format!("ffmpeg stopped at once: {tail}"));
        }

        Ok(Self { child, out_path })
    }

    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn stop(&mut self) -> PathBuf {
        if self.alive() {
            if let Some(ref mut stdin) = self.child.stdin {
                let _ = stdin.write_all(b"q\n");
                let _ = stdin.flush();
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut exited = false;
            while Instant::now() < deadline {
                if matches!(self.child.try_wait(), Ok(Some(_))) {
                    exited = true;
                    break;
                }
                thread::sleep(Duration::from_millis(40));
            }
            if !exited {
                let pid = self.child.id() as libc::pid_t;
                unsafe {
                    libc::kill(pid, libc::SIGINT);
                }
                thread::sleep(Duration::from_millis(400));
                if self.alive() {
                    let _ = self.child.kill();
                }
                let _ = self.child.wait();
            }
        }
        self.out_path.clone()
    }
}

impl Drop for FfmpegBackend {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

enum ActiveBackend {
    Gsr(GsrBackend),
    Ffmpeg(FfmpegBackend),
}

struct PendingClip {
    kind: String,
    out_path: PathBuf,
    game: String,
    seconds: Option<i64>,
    started: Instant,
    started_wall: SystemTime,
}

/// Native capture engine owned by `nfua-overlay-rs` (handles real recording, instant replay,
/// replay clip saving, mic mute, screenshots, and `state.json` synchronization).
pub struct CaptureController {
    backend: Option<ActiveBackend>,
    replay_on: bool,
    recording: bool,
    rec_start_mono: Option<Instant>,
    rec_start_wall: f64,
    rec_out_path: Option<PathBuf>,
    rec_game: String,
    capture_start_mono: Option<Instant>,
    mic_muted: bool,
    last_saved: Option<String>,
    last_error: Option<String>,
    pending: Vec<PendingClip>,
    stop_when_idle: bool,
    seq: i64,
    events: Arc<Mutex<VecDeque<CaptureEvent>>>,
    /// Screenshot worker threads still running. They report through `events`, which has no
    /// wake-up fd, so the daemon loop must keep a finite poll timeout until they are done.
    shots_inflight: Arc<AtomicUsize>,
}

impl CaptureController {
    pub fn new() -> Self {
        Self {
            backend: None,
            replay_on: false,
            recording: false,
            rec_start_mono: None,
            rec_start_wall: 0.0,
            rec_out_path: None,
            rec_game: "Desktop".to_string(),
            capture_start_mono: None,
            mic_muted: settings::mic_muted(),
            last_saved: settings::last_clip_on_disk(),
            last_error: None,
            pending: Vec::new(),
            stop_when_idle: false,
            seq: 0,
            events: Arc::new(Mutex::new(VecDeque::new())),
            shots_inflight: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn is_busy(&self) -> bool {
        self.recording
            || self.replay_on
            || self.backend.is_some()
            || !self.pending.is_empty()
            || self.has_async_work()
    }

    /// A screenshot thread is still running or left an event for the UI loop. The thread
    /// pushes its event before it drops its in-flight count, so checking both never misses one.
    pub fn has_async_work(&self) -> bool {
        self.shots_inflight.load(Ordering::Acquire) > 0
            || self.events.lock().map(|q| !q.is_empty()).unwrap_or(false)
    }

    fn clip_path(cfg: &OverlaySettings, game: &str, kind: &str) -> PathBuf {
        let game = safe_game_name(game);
        let game = game.as_str();
        let stamp = local_stamp();
        if kind == "replay" {
            let name = format!("{game} {stamp} replay.{}", cfg.replay.container);
            return unique_path(&cfg.replay.dir_path().join(name));
        }
        let name = format!("{game} {stamp}.{}", cfg.container);
        unique_path(&settings::clips_root(cfg).join(game).join(name))
    }

    fn ensure_gsr_or_ffmpeg(
        &mut self,
        cfg: &OverlaySettings,
        display: &str,
        scr: (i32, i32, u32, u32),
        out_path: PathBuf,
    ) -> Result<(), String> {
        if let Some(ref mut b) = self.backend {
            let alive = match b {
                ActiveBackend::Gsr(g) => g.alive(),
                ActiveBackend::Ffmpeg(f) => f.alive(),
            };
            if alive {
                return Ok(());
            }
            self.backend = None;
        }

        let explicit_override = settings::has_recorder_override();
        let want_gsr = explicit_override || cfg.backend != "ffmpeg";
        let mut gsr_err: Option<String> = None;

        if want_gsr {
            if let Some(exe) = gsr_binary() {
                match GsrBackend::start(&exe, cfg, display, (scr.2, scr.3), self.mic_muted, None) {
                    Ok(g) => {
                        self.backend = Some(ActiveBackend::Gsr(g));
                        self.capture_start_mono = Some(Instant::now());
                        self.stop_when_idle = false;
                        return Ok(());
                    }
                    Err(e) => {
                        if explicit_override || cfg.backend == "gsr" {
                            return Err(e);
                        }
                        gsr_err = Some(e);
                    }
                }
            } else if explicit_override || cfg.backend == "gsr" {
                return Err("gpu-screen-recorder is not installed".to_string());
            }
        }

        // Automatic ffmpeg x11grab fallback for desktop / non-GSR recordings
        let ff = ffmpeg_binary().ok_or_else(|| {
            gsr_err.unwrap_or_else(|| "neither gpu-screen-recorder nor ffmpeg is installed".into())
        })?;
        let fb = FfmpegBackend::start(&ff, cfg, display, scr, out_path)?;
        self.backend = Some(ActiveBackend::Ffmpeg(fb));
        self.capture_start_mono = Some(Instant::now());
        self.stop_when_idle = false;
        Ok(())
    }

    /// Make sure a replay buffer runs. Never uses ffmpeg: its screen grab reads every frame back
    /// to main memory.
    fn ensure_replay_buffer(
        &mut self,
        cfg: &OverlaySettings,
        display: &str,
        size: (u32, u32),
    ) -> Result<(), String> {
        let alive = match self.backend {
            Some(ActiveBackend::Gsr(ref mut g)) => g.alive(),
            Some(ActiveBackend::Ffmpeg(ref mut f)) => f.alive(),
            None => false,
        };
        if alive {
            if matches!(self.backend, Some(ActiveBackend::Ffmpeg(_))) {
                return Err("Stop the running recording first".to_string());
            }
            self.stop_when_idle = false;
            return Ok(());
        }
        self.backend = None;
        let avail = replay::availability();
        let replay::Availability::Ready(exe) = avail else {
            return Err(avail.hint().to_string());
        };
        let mut why = String::new();
        for target in cfg.replay.targets(replay::detect_encoder()) {
            match GsrBackend::start(&exe, cfg, display, size, self.mic_muted, Some(target)) {
                Ok(g) => {
                    self.backend = Some(ActiveBackend::Gsr(g));
                    self.capture_start_mono = Some(Instant::now());
                    self.stop_when_idle = false;
                    return Ok(());
                }
                Err(e) => why = e,
            }
        }
        Err(why)
    }

    /// The running buffer was started with other settings and can be replaced right now.
    pub fn replay_outdated(&self, cfg: &OverlaySettings) -> bool {
        if !self.replay_on || self.recording || !self.pending.is_empty() {
            return false;
        }
        match self.backend {
            Some(ActiveBackend::Gsr(ref g)) => g
                .replay
                .as_ref()
                .is_none_or(|r| r.differs_for_capture(&cfg.replay)),
            _ => false,
        }
    }

    pub fn restart_replay(
        &mut self,
        cfg: &OverlaySettings,
        display: &str,
        size: (u32, u32),
    ) -> Result<(), String> {
        self.backend = None;
        self.capture_start_mono = None;
        let res = self.ensure_replay_buffer(cfg, display, size);
        if let Err(ref e) = res {
            self.replay_on = false;
            self.last_error = Some(e.clone());
        }
        self.seq += 1;
        self.write_state(cfg);
        res
    }

    pub fn saving(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn toggle_record(
        &mut self,
        cfg: &OverlaySettings,
        display: &str,
        scr: (i32, i32, u32, u32),
        game: &str,
    ) -> Result<(bool, Value), String> {
        if self.recording {
            self.stop_record(cfg)
        } else {
            self.start_record(cfg, display, scr, game)
        }
    }

    pub fn start_record(
        &mut self,
        cfg: &OverlaySettings,
        display: &str,
        scr: (i32, i32, u32, u32),
        game: &str,
    ) -> Result<(bool, Value), String> {
        if self.recording {
            return Ok((
                true,
                json!({
                    "recording": true,
                    "file": self.rec_out_path.as_ref().map(|p| p.to_string_lossy().into_owned()),
                    "game": self.rec_game,
                }),
            ));
        }
        let game_name = if game.is_empty() { "Desktop" } else { game };
        let out_path = Self::clip_path(cfg, game_name, "recording");
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("cannot create clips folder: {e}"))?;
        }

        self.ensure_gsr_or_ffmpeg(cfg, display, scr, out_path.clone())?;

        match self.backend {
            Some(ActiveBackend::Gsr(ref mut g)) => {
                if !g.toggle_record(true) {
                    let why = g.last_error();
                    if !self.replay_on {
                        self.backend = None;
                        self.capture_start_mono = None;
                    }
                    let msg = if why.is_empty() {
                        "gpu-screen-recorder did not start recording".to_string()
                    } else {
                        format!("gpu-screen-recorder did not start recording: {why}")
                    };
                    self.last_error = Some(msg.clone());
                    self.write_state(cfg);
                    return Err(msg);
                }
            }
            Some(ActiveBackend::Ffmpeg(_)) => {
                // FfmpegBackend starts recording immediately on spawn.
            }
            None => {
                return Err("capture backend did not start".to_string());
            }
        }

        self.recording = true;
        self.rec_start_mono = Some(Instant::now());
        self.rec_start_wall = unix_now_f64();
        self.rec_out_path = Some(out_path.clone());
        self.rec_game = game_name.to_string();
        self.last_error = None;
        self.seq += 1;
        self.write_state(cfg);

        Ok((
            true,
            json!({
                "recording": true,
                "file": out_path.to_string_lossy(),
                "path": out_path.to_string_lossy(),
                "game": game_name,
            }),
        ))
    }

    pub fn stop_record(&mut self, cfg: &OverlaySettings) -> Result<(bool, Value), String> {
        if !self.recording {
            return Ok((false, json!({"recording": false})));
        }
        let took = self
            .rec_start_mono
            .map(|t| t.elapsed().as_secs() as i64)
            .unwrap_or(0);
        let out_path = self
            .rec_out_path
            .take()
            .unwrap_or_else(|| Self::clip_path(cfg, &self.rec_game, "recording"));
        let game = self.rec_game.clone();

        self.recording = false;
        self.rec_start_mono = None;
        self.rec_start_wall = 0.0;
        self.seq += 1;

        match self.backend {
            Some(ActiveBackend::Gsr(ref mut g)) => {
                self.pending.push(PendingClip {
                    kind: "recording".to_string(),
                    out_path: out_path.clone(),
                    game: game.clone(),
                    seconds: Some(took),
                    started: Instant::now(),
                    started_wall: SystemTime::now(),
                });
                let _ = g.toggle_record(false);
                if !self.replay_on {
                    self.stop_when_idle = true;
                }
                // Give GSR up to 1.5s to flush the saved file path on stdout right away
                let wait_until = Instant::now() + Duration::from_millis(1500);
                while Instant::now() < wait_until && !self.pending.is_empty() {
                    self.drain_backend_files(cfg);
                    if self.pending.is_empty() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(40));
                }
                if self.stop_when_idle && self.pending.is_empty() && !self.replay_on {
                    self.backend = None;
                    self.capture_start_mono = None;
                    self.stop_when_idle = false;
                }
            }
            Some(ActiveBackend::Ffmpeg(ref mut f)) => {
                let saved = f.stop();
                self.backend = None;
                self.capture_start_mono = None;
                if saved.is_file() {
                    let s = saved.to_string_lossy().into_owned();
                    settings::remember_last_clip(&s);
                    self.last_saved = Some(s);
                }
            }
            None => {}
        }

        self.write_state(cfg);
        Ok((
            false,
            json!({
                "recording": false,
                "file": out_path.to_string_lossy(),
                "path": out_path.to_string_lossy(),
                "seconds": took,
                "game": game,
            }),
        ))
    }

    pub fn toggle_replay(
        &mut self,
        cfg: &OverlaySettings,
        display: &str,
        scr: (i32, i32, u32, u32),
    ) -> Result<(bool, Value), String> {
        if self.replay_on {
            self.replay_on = false;
            if !self.recording {
                if self.pending.is_empty() {
                    self.backend = None;
                    self.capture_start_mono = None;
                } else {
                    self.stop_when_idle = true;
                }
            }
            self.seq += 1;
            self.write_state(cfg);
            Ok((false, json!({"replay": false})))
        } else {
            self.ensure_replay_buffer(cfg, display, (scr.2, scr.3))?;
            self.replay_on = true;
            self.last_error = None;
            self.seq += 1;
            self.write_state(cfg);
            Ok((
                true,
                json!({
                    "replay": true,
                    "waiting": false,
                    "seconds": cfg.replay_seconds,
                    "effective_replay_seconds": cfg.replay_seconds,
                }),
            ))
        }
    }

    pub fn save_replay(
        &mut self,
        cfg: &OverlaySettings,
        secs: Option<i64>,
        game: &str,
    ) -> Result<Value, String> {
        if !self.replay_on {
            return Err("Instant Replay is off".to_string());
        }
        if self.pending.iter().any(|p| p.kind == "replay") {
            return Err("The last replay is still being saved".to_string());
        }
        let buffered = self
            .capture_start_mono
            .map(|t| (t.elapsed().as_secs() as i64).max(1))
            .unwrap_or(1);
        let game_name = if game.is_empty() { "Desktop" } else { game };
        let out_path = Self::clip_path(cfg, game_name, "replay");
        let Some(ActiveBackend::Gsr(ref mut g)) = self.backend else {
            return Err("Instant Replay capture backend is not running".to_string());
        };
        let started_wall = SystemTime::now();
        let Some(saved) = g.save_replay(secs) else {
            return Err("gpu-screen-recorder is not running".to_string());
        };
        // Never claim more than the buffer held at this moment.
        let seconds = saved.min(buffered);
        self.pending.push(PendingClip {
            kind: "replay".to_string(),
            out_path: out_path.clone(),
            game: game_name.to_string(),
            seconds: Some(seconds),
            started: Instant::now(),
            started_wall,
        });
        self.write_state(cfg);
        Ok(json!({
            "saving": out_path.to_string_lossy(),
            "path": out_path.to_string_lossy(),
            "seconds": seconds,
            "game": game_name,
        }))
    }

    pub fn toggle_mic(&mut self, cfg: &OverlaySettings) -> bool {
        let next = !self.mic_muted;
        self.mic_muted = next;
        settings::set_mic_muted(next);
        if let Some(ActiveBackend::Gsr(ref g)) = self.backend {
            g.set_mic_muted(next);
        }
        self.seq += 1;
        self.write_state(cfg);
        next
    }

    pub fn set_mic_gain(&self, db: i64) {
        if let Some(ActiveBackend::Gsr(ref g)) = self.backend {
            g.set_mic_gain(db);
        }
    }

    /// Spawn a background full-screen screenshot using `snip --full --output <path>`.
    pub fn spawn_screenshot(&self, cfg: &OverlaySettings, game: &str) -> Result<(), String> {
        let Some(cmd) = snip_binary() else {
            return Err("Snip is not installed".to_string());
        };
        let game_name = safe_game_name(game);
        let folder = settings::clips_root(cfg)
            .join(&game_name)
            .join("Screenshots");
        let out_path = unique_path(&folder.join(format!("{game_name} {}.png", local_stamp())));
        let events = Arc::clone(&self.events);
        let inflight = Arc::clone(&self.shots_inflight);
        inflight.fetch_add(1, Ordering::AcqRel);

        thread::spawn(move || {
            // Dropped after the event is queued, also on every early return.
            let _inflight = InflightGuard(inflight);
            // Wait 150ms so the overlay panel is completely unmapped before capture.
            thread::sleep(Duration::from_millis(150));
            let supports_full = Command::new(&cmd)
                .arg("--help")
                .stdin(Stdio::null())
                .output()
                .map(|o| {
                    let s = format!(
                        "{}{}",
                        String::from_utf8_lossy(&o.stdout),
                        String::from_utf8_lossy(&o.stderr)
                    );
                    s.contains("--full")
                })
                .unwrap_or(false);

            if !supports_full {
                let mut c = Command::new(&cmd);
                c.stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                let _ = nfua_common_rs::paths::spawn_reaped(&mut c);
                return;
            }
            if let Err(e) = fs::create_dir_all(&folder) {
                if let Ok(mut q) = events.lock() {
                    q.push_back(CaptureEvent::Error {
                        title: "Screenshot failed".into(),
                        message: e.to_string(),
                    });
                }
                return;
            }
            match Command::new(&cmd)
                .args(["--full", "--output"])
                .arg(&out_path)
                .stdin(Stdio::null())
                .output()
            {
                Ok(out) if out.status.success() && out_path.is_file() => {
                    let path_str = out_path.to_string_lossy().into_owned();
                    settings::remember_last_clip(&path_str);
                    if let Ok(mut q) = events.lock() {
                        q.push_back(CaptureEvent::ScreenshotSaved { path: path_str });
                    }
                }
                Ok(out) => {
                    let err = String::from_utf8_lossy(&out.stderr)
                        .lines()
                        .last()
                        .unwrap_or("Snip failed")
                        .trim()
                        .to_string();
                    if let Ok(mut q) = events.lock() {
                        q.push_back(CaptureEvent::Error {
                            title: "Screenshot failed".into(),
                            message: err,
                        });
                    }
                }
                Err(e) => {
                    if let Ok(mut q) = events.lock() {
                        q.push_back(CaptureEvent::Error {
                            title: "Screenshot failed".into(),
                            message: e.to_string(),
                        });
                    }
                }
            }
        });
        Ok(())
    }

    fn move_clip(src: &Path, dst: &Path) -> Result<PathBuf, String> {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        // Replay and recording share one recorder, so the real file type is the source's.
        let final_dst = unique_path(&match src.extension() {
            Some(ext) => dst.with_extension(ext),
            None => dst.to_path_buf(),
        });
        if fs::rename(src, &final_dst).is_ok() {
            return Ok(final_dst);
        }
        fs::copy(src, &final_dst).map_err(|e| e.to_string())?;
        let _ = fs::remove_file(src);
        Ok(final_dst)
    }

    fn drain_backend_files(&mut self, cfg: &OverlaySettings) {
        let Some(ActiveBackend::Gsr(ref g)) = self.backend else {
            return;
        };
        let mut files = g.proc.drain_saved();
        if files.is_empty() {
            // The recorder names each clip it saved; look in its folder when it stays silent.
            let late = self
                .pending
                .iter()
                .find(|p| p.kind == "replay" && p.started.elapsed() > Duration::from_secs(3));
            files.extend(
                late.and_then(|p| {
                    replay::newest_clip(&g.replay_incoming, p.started_wall, Duration::from_secs(2))
                })
                .map(|p| (p, false)),
            );
        }
        for (src, is_recording) in files {
            if !src.is_file() {
                continue; // already taken by the folder lookup
            }
            let kind = if is_recording { "recording" } else { "replay" };
            let idx = self.pending.iter().position(|p| p.kind == kind);
            let (dst, game, secs) = if let Some(i) = idx {
                let item = self.pending.remove(i);
                (item.out_path, item.game, item.seconds)
            } else {
                let dst = Self::clip_path(cfg, &self.rec_game, kind);
                (dst, self.rec_game.clone(), None)
            };
            match Self::move_clip(&src, &dst) {
                Ok(final_path) => {
                    let path_str = final_path.to_string_lossy().into_owned();
                    settings::remember_last_clip(&path_str);
                    self.last_saved = Some(path_str.clone());
                    self.seq += 1;
                    if let Ok(mut q) = self.events.lock() {
                        if kind == "replay" {
                            q.push_back(CaptureEvent::ReplaySaved {
                                path: path_str,
                                seconds: secs,
                                game,
                            });
                        } else {
                            q.push_back(CaptureEvent::RecordingSaved {
                                path: path_str,
                                seconds: secs.unwrap_or(0),
                                game,
                            });
                        }
                    }
                }
                Err(e) => {
                    self.last_error = Some(format!("Saving failed: {e}"));
                    if let Ok(mut q) = self.events.lock() {
                        q.push_back(CaptureEvent::Error {
                            title: "Saving failed".into(),
                            message: e,
                        });
                    }
                }
            }
        }
    }

    /// Periodic non-blocking tick: reaps saved files, checks backend health, returns UI events.
    pub fn tick(&mut self, cfg: &OverlaySettings) -> Vec<CaptureEvent> {
        self.drain_backend_files(cfg);

        // A save that never arrived is an error, not a silent no-op
        let before = self.pending.len();
        self.pending
            .retain(|p| p.started.elapsed() < Duration::from_secs(30));
        if self.pending.len() < before {
            if let Ok(mut q) = self.events.lock() {
                q.push_back(CaptureEvent::Error {
                    title: "Clip not saved".into(),
                    message: "gpu-screen-recorder did not write the file".into(),
                });
            }
        }

        // Stop GSR if no longer needed and all pending saves landed
        if self.stop_when_idle && !self.recording && !self.replay_on && self.pending.is_empty() {
            self.backend = None;
            self.capture_start_mono = None;
            self.stop_when_idle = false;
            self.write_state(cfg);
        }

        // Detect unexpected recorder exit
        let died = match self.backend {
            Some(ActiveBackend::Gsr(ref mut g)) => !g.alive(),
            Some(ActiveBackend::Ffmpeg(ref mut f)) => !f.alive(),
            None => false,
        };
        if died {
            let err = match self.backend {
                Some(ActiveBackend::Gsr(ref g)) => g.last_error(),
                _ => String::new(),
            };
            self.backend = None;
            self.capture_start_mono = None;
            self.pending.clear();
            if self.recording || self.replay_on {
                self.recording = false;
                self.replay_on = false;
                self.rec_start_mono = None;
                self.rec_start_wall = 0.0;
                let msg = if err.is_empty() {
                    "Capture process exited unexpectedly".to_string()
                } else {
                    err
                };
                self.last_error = Some(msg.clone());
                if let Ok(mut q) = self.events.lock() {
                    q.push_back(CaptureEvent::Error {
                        title: "Capture stopped".into(),
                        message: msg,
                    });
                }
                self.write_state(cfg);
            }
        }

        let mut out = Vec::new();
        if let Ok(mut q) = self.events.lock() {
            out.extend(q.drain(..));
        }
        out
    }

    pub fn snapshot(&self, cfg: &OverlaySettings) -> CaptureState {
        let capturing = self.backend.is_some();
        let backend_name = match self.backend {
            Some(ActiveBackend::Gsr(_)) => "gsr".to_string(),
            Some(ActiveBackend::Ffmpeg(_)) => "ffmpeg".to_string(),
            None => String::new(),
        };
        let mic_open = match self.backend {
            Some(ActiveBackend::Gsr(ref g)) => g.mic_open,
            _ => false,
        };
        let gsr = match self.backend {
            Some(ActiveBackend::Gsr(ref g)) => Some(g),
            _ => None,
        };
        let buffer_seconds = gsr.map_or(cfg.replay_seconds, |g| g.buffer_seconds);
        let rec_secs = self
            .rec_start_mono
            .map(|t| t.elapsed().as_secs() as i64)
            .unwrap_or(0);
        let ring_secs = if self.replay_on && capturing {
            self.capture_start_mono
                .map(|t| (t.elapsed().as_secs() as i64).min(buffer_seconds))
                .unwrap_or(0)
        } else {
            0
        };
        let ring_bytes = match gsr {
            Some(g) if g.replay.is_some() => replay::buffered_bytes(cfg, g.size, ring_secs),
            _ => (ring_secs.max(0) as u64) * (cfg.bitrate_now() as u64) * 1_000_000 / 8,
        };

        CaptureState {
            replay: self.replay_on,
            waiting: false,
            capturing,
            recording: self.recording,
            record_seconds: rec_secs,
            ring_seconds: ring_secs,
            ring_bytes,
            backend: backend_name,
            mic_muted: self.mic_muted,
            mic_open,
            busy: !self.pending.is_empty(),
            last_saved: self.last_saved.clone(),
            last_error: self.last_error.clone(),
            buffer_seconds,
            recorder_pid: gsr.map(|g| g.proc.pid()),
        }
    }

    pub fn write_state(&self, cfg: &OverlaySettings) {
        let p = settings::state_json_path();
        if let Some(parent) = p.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let capturing = self.backend.is_some();
        let mic_open = match self.backend {
            Some(ActiveBackend::Gsr(ref g)) => g.mic_open,
            _ => false,
        };
        let payload = json!({
            "replay": self.replay_on,
            "recording": self.recording,
            "capturing": capturing,
            "mic_open": mic_open,
            "rec_since": if self.recording { self.rec_start_wall } else { 0.0 },
            "replay_seconds": cfg.replay_seconds,
            "hotkeys_enabled": cfg.hotkeys_enabled,
            "mic_muted": self.mic_muted,
            "pid": std::process::id(),
            "seq": self.seq,
            "event": Value::Null,
        });
        let tmp = p.with_extension("json.tmp");
        if fs::write(&tmp, payload.to_string()).is_ok() {
            let _ = fs::rename(&tmp, &p);
        }
    }

    pub fn shutdown(&mut self, cfg: &OverlaySettings) {
        if self.recording {
            let _ = self.stop_record(cfg);
        }
        // A replay saved just before quitting still gets its name
        let until = Instant::now() + Duration::from_millis(1500);
        while !self.pending.is_empty() && self.backend.is_some() && Instant::now() < until {
            self.drain_backend_files(cfg);
            thread::sleep(Duration::from_millis(20));
        }
        self.replay_on = false;
        self.backend = None;
        self.capture_start_mono = None;
        self.pending.clear();
        let _ = fs::remove_file(settings::state_json_path());
    }
}

impl Drop for CaptureController {
    fn drop(&mut self) {
        if self.recording || self.backend.is_some() {
            let cfg = OverlaySettings::load();
            self.shutdown(&cfg);
        }
    }
}

/// Check whether a MangoHud benchmark run is currently marked active (`bench.json`).
pub fn bench_is_running() -> bool {
    settings::bench_state_path().is_file()
}

/// Toggle benchmark state file `$XDG_RUNTIME_DIR/nfua/overlay/bench.json` + sync `MangoHud.conf`.
pub fn toggle_bench_state(bench_cfg: &BenchSettings, game: &str) -> (bool, String) {
    let p = settings::bench_state_path();
    if p.is_file() {
        let _ = fs::remove_file(&p);
        (false, "Run saved to Benchmarks".to_string())
    } else {
        let _ = settings::write_mango_conf(Some(bench_cfg));
        let mut bits = Vec::new();
        if bench_cfg.fps_limit > 0 {
            bits.push(format!("cap {}", bench_cfg.fps_limit));
        } else {
            bits.push("no cap".to_string());
        }
        if bench_cfg.vsync == "on" || bench_cfg.vsync == "off" {
            bits.push(format!("V-Sync {}", bench_cfg.vsync));
        }
        let label = bits.join(" \u{00b7} ");
        let st = json!({
            "since": unix_now_f64(),
            "game": if game.is_empty() { "Desktop" } else { game },
            "label": label,
            "settings": {
                "fps_limit": bench_cfg.fps_limit,
                "vsync": bench_cfg.vsync,
            }
        });
        if let Some(parent) = p.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(&p, st.to_string());
        (true, label)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_safe_game_name_never_leaves_the_clips_folder() {
        for bad in ["..", ".", "...", " .. ", "../..", "/", "", "   ", "\n\t"] {
            let n = safe_game_name(bad);
            assert!(!n.contains('/') && !n.starts_with('.'), "{bad:?} -> {n:?}");
            assert!(n != ".." && n != ".", "{bad:?} -> {n:?}");
            let joined = Path::new("/clips").join(&n);
            assert_eq!(joined.parent(), Some(Path::new("/clips")), "{bad:?} -> {n:?}");
        }
        assert_eq!(safe_game_name(""), "Desktop");
        assert_eq!(safe_game_name(".."), "Desktop");
        assert_eq!(safe_game_name("../etc"), "_etc");
        assert_eq!(safe_game_name(".hidden"), "hidden");
        assert_eq!(safe_game_name("a/b\\c:d"), "a_b_c_d");
        assert_eq!(safe_game_name("line\nbreak"), "line_break");
        assert_eq!(safe_game_name("  Steam  "), "Steam");
        assert_eq!(safe_game_name("Гра 2"), "Гра 2");
    }

    #[test]
    fn test_safe_game_name_caps_length_on_char_boundary() {
        let long = "ї".repeat(500);
        let n = safe_game_name(&long);
        assert_eq!(n.chars().count(), GAME_NAME_MAX);
        // `<name> <stamp> replay.mkv` must stay a valid file name (< 255 bytes).
        assert!(n.len() + 40 < 255);
    }

    #[test]
    fn test_env_secs_rejects_nan_inf_and_garbage() {
        assert_eq!(secs_or(Some("nan"), 1.5, 0.05, 5.0), 1.5);
        assert_eq!(secs_or(Some("NaN"), 3.0, 0.3, 15.0), 3.0);
        assert_eq!(secs_or(Some("inf"), 1.5, 0.05, 5.0), 1.5);
        assert_eq!(secs_or(Some("-inf"), 1.5, 0.05, 5.0), 1.5);
        assert_eq!(secs_or(Some("abc"), 1.5, 0.05, 5.0), 1.5);
        assert_eq!(secs_or(None, 1.5, 0.05, 5.0), 1.5);
        assert_eq!(secs_or(Some(" 99 "), 1.5, 0.05, 5.0), 5.0);
        assert_eq!(secs_or(Some("-1"), 1.5, 0.05, 5.0), 0.05);
        // Every result is safe for `Duration::from_secs_f64`.
        for raw in ["nan", "inf", "1e308", "-0", ""] {
            let _ = Duration::from_secs_f64(secs_or(Some(raw), 1.0, 0.05, 5.0));
        }
    }

    #[test]
    fn test_pending_screenshot_event_keeps_loop_busy() {
        let ctl = CaptureController::new();
        assert!(!ctl.has_async_work());
        ctl.shots_inflight.fetch_add(1, Ordering::AcqRel);
        assert!(ctl.is_busy(), "a running screenshot thread needs a finite poll timeout");
        {
            let _g = InflightGuard(Arc::clone(&ctl.shots_inflight));
            ctl.events
                .lock()
                .unwrap()
                .push_back(CaptureEvent::ScreenshotSaved { path: "x.png".into() });
        }
        assert_eq!(ctl.shots_inflight.load(Ordering::Acquire), 0);
        assert!(ctl.is_busy(), "a queued event must still wake the loop");
        ctl.events.lock().unwrap().clear();
        assert!(!ctl.has_async_work());
    }
}
