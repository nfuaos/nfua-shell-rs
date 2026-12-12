//! Instant replay on top of `gpu-screen-recorder`.
//!
//! Frames stay on the graphics card from capture to encoder (NVENC or VAAPI); there is no
//! `XGetImage` / `x11grab` path and no processor-encoding fallback here. This module owns:
//! - the `replay.*` settings and how older flat keys carry over,
//! - finding the recorder and the hardware encoder,
//! - the recorder's command line,
//! - the supervised child process ([`RecorderProcess`]: stopped and reaped on drop),
//! - the save signal, the saved-clip lookup, and the `REPLAY` request / status format.

use std::collections::VecDeque;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use nfua_common_rs::cli::{KeySpec, KeyTable};
use nfua_common_rs::{config, i18n, paths};
use serde_json::{json, Map, Value};

use crate::capture;
use crate::panel::CaptureState;
use crate::settings::OverlaySettings;

pub const RECORDER: &str = "gpu-screen-recorder";
/// Application id of the sandboxed build, which puts no recorder command on `$PATH`.
const SANDBOXED_ID: &str = "com.dec05eba.gpu_screen_recorder";

pub const DEFAULT_SECONDS: i64 = 60;
pub const DEFAULT_DIR: &str = "~/Videos/Replays";
/// Buffer lengths offered in the panel.
pub const PANEL_LENGTHS: [(&str, i64); 3] = [("len30", 30), ("len60", 60), ("len120", 120)];
/// Constant quality up to this buffer length; longer buffers get a fixed bit rate so that the
/// memory they need stays predictable.
const CONSTANT_QUALITY_MAX_SECONDS: i64 = 120;

// ---------------------------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------------------------

pub fn insert_keys(t: &mut KeyTable) {
    t.insert(
        "replay.enabled",
        KeySpec::bool(false, "start the instant replay with the overlay daemon"),
    );
    t.insert(
        "replay.seconds",
        KeySpec::int(
            DEFAULT_SECONDS,
            30,
            1200,
            "length of the instant replay kept in memory (seconds)",
        ),
    );
    t.insert(
        "replay.fps",
        KeySpec::int(60, 15, 240, "frames per second of the instant replay"),
    );
    t.insert(
        "replay.quality",
        KeySpec::word(
            "very_high",
            &["very_high", "high", "medium"],
            "picture quality of the instant replay",
        ),
    );
    t.insert(
        "replay.audio",
        KeySpec::text(
            "default_output",
            256,
            true,
            "sound source of the instant replay ('' = no desktop sound)",
        ),
    );
    t.insert(
        "replay.dir",
        KeySpec::text(DEFAULT_DIR, 512, false, "folder of saved replays"),
    );
    t.insert(
        "replay.target",
        KeySpec::word(
            "auto",
            &["auto", "screen", "focused"],
            "what the instant replay captures: the screen or the focused window",
        ),
    );
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayConfig {
    pub enabled: bool,
    pub seconds: i64,
    pub fps: i64,
    pub quality: String,
    pub audio: String,
    pub dir: String,
    pub target: String,
    pub container: String,
}

impl ReplayConfig {
    /// Effective replay settings. A `replay.*` key that was never stored takes over the older
    /// flat setting when the user had stored one (`replay_seconds`, `fps`, `folder`, ...).
    pub fn resolve(stored: &Map<String, Value>, eff: &Map<String, Value>) -> Self {
        let has = |k: &str| config::get_in(stored, k).is_some();
        let text = |k: &str| eff.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let int = |k: &str, d: i64| eff.get(k).and_then(Value::as_i64).unwrap_or(d);
        let flag = |k: &str, d: bool| eff.get(k).and_then(Value::as_bool).unwrap_or(d);

        let seconds = if !has("replay.seconds") && has("replay_seconds") {
            int("replay_seconds", DEFAULT_SECONDS)
        } else {
            int("replay.seconds", DEFAULT_SECONDS)
        };
        let fps = if !has("replay.fps") && has("fps") {
            text("fps").parse().unwrap_or(60)
        } else {
            int("replay.fps", 60)
        };
        let audio = if has("replay.audio") {
            text("replay.audio")
        } else if !flag("desktop_audio", true) {
            String::new()
        } else if !text("desktop_source").is_empty() {
            text("desktop_source")
        } else {
            text("replay.audio")
        };
        let folder = text("folder");
        let dir = if !has("replay.dir") && !folder.trim().is_empty() {
            format!("{}/Replays", folder.trim().trim_end_matches('/'))
        } else {
            text("replay.dir")
        };
        Self {
            enabled: flag("replay.enabled", false),
            seconds,
            fps,
            quality: text("replay.quality"),
            audio,
            dir,
            target: text("replay.target"),
            container: if has("container") {
                text("container")
            } else {
                "mp4".to_string()
            },
        }
    }

    /// Put the resolved values back into a flat key map, so every reader sees the same numbers.
    pub fn write_into(&self, flat: &mut Map<String, Value>) {
        flat.insert("replay.seconds".into(), json!(self.seconds));
        flat.insert("replay_seconds".into(), json!(self.seconds));
        flat.insert("replay.fps".into(), json!(self.fps));
        flat.insert("replay.audio".into(), json!(self.audio));
        flat.insert("replay.dir".into(), json!(self.dir));
    }

    pub fn dir_path(&self) -> PathBuf {
        let d = self.dir.trim();
        if d == "~" {
            return paths::home_dir();
        }
        // `join` keeps an absolute path as it is.
        paths::home_dir().join(d.strip_prefix("~/").unwrap_or(d))
    }

    /// True when a buffer started with `self` would be started differently with `other`.
    pub fn differs_for_capture(&self, other: &Self) -> bool {
        let mut a = self.clone();
        a.enabled = other.enabled;
        a != *other
    }

    /// Capture targets to try, best first. Screen capture needs a driver feature that consumer
    /// cards with an NVENC driver refuse on X11, so there the focused window comes first.
    pub fn targets(&self, encoder: Option<HwEncoder>) -> &'static [&'static str] {
        match (self.target.as_str(), encoder) {
            ("screen", _) => &["screen"],
            ("focused", _) => &["focused"],
            (_, Some(HwEncoder::Vaapi)) => &["screen", "focused"],
            _ => &["focused"],
        }
    }
}

/// `replay_seconds` (older name, still written by other programs) and `replay.seconds` are one
/// setting: return the pair to store when `changes` holds only one of them.
pub fn mirrored_seconds(changes: &Map<String, Value>) -> Option<(&'static str, Value)> {
    match (changes.get("replay.seconds"), changes.get("replay_seconds")) {
        (Some(v), _) => Some(("replay_seconds", v.clone())),
        (None, Some(v)) => Some(("replay.seconds", v.clone())),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// Recorder and encoder detection
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwEncoder {
    Nvenc,
    Vaapi,
}

impl HwEncoder {
    pub fn label(self) -> &'static str {
        match self {
            Self::Nvenc => "nvenc",
            Self::Vaapi => "vaapi",
        }
    }
}

/// Hardware encoder of the card that drives the display, read from `/sys` and `/proc` below
/// `root`. The card the firmware booted on wins when there are several.
pub fn detect_encoder_in(root: &Path) -> Option<HwEncoder> {
    let nvenc_driver = fs::read_dir(root.join("proc/driver/nvidia/gpus"))
        .map(|mut d| d.next().is_some())
        .unwrap_or(false);
    let read = |p: PathBuf| fs::read_to_string(p).unwrap_or_default().trim().to_string();

    let mut cards: Vec<(bool, String, HwEncoder)> = Vec::new();
    if let Ok(dir) = fs::read_dir(root.join("sys/class/drm")) {
        for entry in dir.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_card = name
                .strip_prefix("card")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
            if !is_card {
                continue;
            }
            let dev = entry.path().join("device");
            let enc = match read(dev.join("vendor")).as_str() {
                "0x10de" if nvenc_driver => HwEncoder::Nvenc,
                "0x1002" | "0x8086" => HwEncoder::Vaapi,
                _ => continue,
            };
            cards.push((read(dev.join("boot_vga")) != "1", name, enc));
        }
    }
    cards.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    cards
        .first()
        .map(|c| c.2)
        .or(nvenc_driver.then_some(HwEncoder::Nvenc))
}

pub fn detect_encoder() -> Option<HwEncoder> {
    detect_encoder_in(Path::new("/"))
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Availability {
    Ready(PathBuf),
    /// Only the sandboxed build is there: no command the overlay could start and signal.
    SandboxedOnly,
    #[default]
    Missing,
}

impl Availability {
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready(_))
    }

    /// Short badge / error text, empty when the recorder can be used.
    pub fn hint(&self) -> &'static str {
        match self {
            Self::Ready(_) => "",
            Self::SandboxedOnly => i18n::tr(
                "Only the sandboxed recorder is installed \u{2014} the gpu-screen-recorder command is needed",
            ),
            Self::Missing => i18n::tr("Not installed \u{2014} Install via App Installer"),
        }
    }
}

pub fn availability_from(recorder: Option<PathBuf>, app_roots: &[PathBuf]) -> Availability {
    match recorder {
        Some(p) => Availability::Ready(p),
        None if app_roots.iter().any(|r| r.join(SANDBOXED_ID).is_dir()) => {
            Availability::SandboxedOnly
        }
        None => Availability::Missing,
    }
}

pub fn availability() -> Availability {
    availability_from(
        capture::gsr_binary(),
        &[
            PathBuf::from("/var/lib/flatpak/app"),
            paths::home_dir().join(".local/share/flatpak/app"),
        ],
    )
}

/// Arguments that open the App Installer's window on the recorder's entry. (`--search` only
/// prints results to a terminal, so a button that started it would show nothing.)
pub const INSTALLER_ARGS: [&str; 2] = ["--entry", RECORDER];

pub fn open_installer() -> Result<(), String> {
    let exe = env::var("NFUA_OVERLAY_INSTALLER")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "nfua-install".to_string());
    let path = capture::which_bin(&exe)
        .ok_or_else(|| i18n::tr("App Installer was not found").to_string())?;
    let mut cmd = Command::new(path);
    cmd.args(INSTALLER_ARGS)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    paths::spawn_reaped(&mut cmd)
        .map(|_| ())
        .map_err(|e| format!("{}: {e}", i18n::tr("App Installer")))
}

// ---------------------------------------------------------------------------------------------
// Command line and save signal
// ---------------------------------------------------------------------------------------------

/// `(bit-rate mode, -q value)`: the recorder's own quality preset for short buffers, a fixed bit
/// rate in kbit/s (scaled with the picture size and frame rate) for long ones.
fn rate_args(cfg: &ReplayConfig, size: (u32, u32)) -> (&'static str, String) {
    if cfg.seconds <= CONSTANT_QUALITY_MAX_SECONDS {
        return ("qp", cfg.quality.clone());
    }
    let mbit_2160p60 = match cfg.quality.as_str() {
        "medium" => 20.0,
        "high" => 35.0,
        _ => 60.0,
    };
    let load = size.0 as f64 * size.1 as f64 * cfg.fps as f64 / (3840.0 * 2160.0 * 60.0);
    let kbit = (mbit_2160p60 * 1000.0 * load).max(6000.0).round() as i64;
    ("cbr", kbit.to_string())
}

/// Bytes the buffer holds after `seconds`; 0 when the rate is not fixed and so not known.
pub fn buffered_bytes(cfg: &OverlaySettings, size: (u32, u32), seconds: i64) -> u64 {
    match rate_args(&cfg.replay, cfg.out_size(size.0, size.1)) {
        ("cbr", kbit) => kbit.parse::<u64>().unwrap_or(0) * 125 * seconds.max(0) as u64,
        _ => 0,
    }
}

/// Recorder command line of a replay buffer. `-encoder gpu` without a processor fallback keeps
/// the frames on the card: the recorder fails visibly rather than silently costing frames.
pub fn build_argv(
    cfg: &OverlaySettings,
    target: &str,
    size: (u32, u32),
    outdir: &Path,
    recdir: &Path,
    tracks: &[String],
) -> Vec<String> {
    let r = &cfg.replay;
    let (w, h) = cfg.out_size(size.0, size.1);
    let (mode, q) = rate_args(r, (w, h));
    let out = outdir.to_string_lossy();
    let rec = recdir.to_string_lossy();
    let size_arg = format!("{w}x{h}");
    let fps = r.fps.to_string();
    let secs = r.seconds.to_string();
    let mut args: Vec<String> = [
        ("-w", target),
        ("-s", &size_arg),
        ("-f", &fps),
        ("-k", &cfg.codec),
        ("-encoder", "gpu"),
        ("-bm", mode),
        ("-q", &q),
        ("-c", &r.container),
        ("-r", &secs),
        ("-o", &out),
        ("-ro", &rec),
        ("-cursor", if cfg.cursor { "yes" } else { "no" }),
        ("-v", "no"),
    ]
    .iter()
    .flat_map(|(k, v)| [k.to_string(), v.to_string()])
    .collect();
    for t in tracks {
        args.extend(["-a".to_string(), t.clone()]);
    }
    if !tracks.is_empty() {
        args.extend(["-ac".to_string(), "aac".to_string()]);
    }
    args
}

/// Signal that saves the last `seconds` (`None` = all) of a `whole`-second buffer, and the
/// length the recorder really saves: it only knows a few fixed lengths.
pub fn save_plan(seconds: Option<i64>, whole: i64) -> (libc::c_int, i64) {
    const FIXED: [(i64, libc::c_int); 6] =
        [(10, 1), (30, 2), (60, 3), (300, 4), (600, 5), (1800, 6)];
    if let Some(s) = seconds {
        if let Some(&(len, n)) = FIXED.iter().find(|&&(len, _)| s <= len && len < whole) {
            return (libc::SIGRTMIN() + n, len);
        }
    }
    (libc::SIGUSR1, whole)
}

/// Newest finished video in `dir` written at or after `since`. "Finished" = untouched for
/// `quiet`. Only used when the recorder did not print the path of the clip it saved.
pub fn newest_clip(dir: &Path, since: SystemTime, quiet: Duration) -> Option<PathBuf> {
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let ext = p.extension()?.to_str()?;
            if !matches!(ext, "mp4" | "mkv") {
                return None;
            }
            let meta = e.metadata().ok()?;
            let t = meta.modified().ok()?;
            let settled = t.elapsed().map(|d| d >= quiet).unwrap_or(false);
            (meta.is_file() && meta.len() > 0 && t >= since && settled).then_some((t, p))
        })
        .max()
        .map(|(_, p)| p)
}

// ---------------------------------------------------------------------------------------------
// Supervised recorder process
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct Shared {
    recording: bool,
    last_err: String,
    saved_files: VecDeque<(PathBuf, bool)>,
}

/// A running recorder. Dropping it stops and reaps the child; the kernel ends the child when
/// the overlay itself dies.
pub struct RecorderProcess {
    child: Child,
    shared: Arc<(Mutex<Shared>, Condvar)>,
    readers: Vec<JoinHandle<()>>,
}

fn lock(shared: &Mutex<Shared>) -> std::sync::MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(|e| e.into_inner())
}

impl RecorderProcess {
    /// Start `exe argv` and watch it for `settle`; a recorder that ends in that time is an error
    /// carrying its last message. Clips whose folder is `recdir` count as recordings.
    ///
    /// Must be called from a thread that lives as long as the child (the parent-death signal
    /// follows the starting thread).
    pub fn spawn(
        exe: &Path,
        argv: &[String],
        display: &str,
        recdir: &Path,
        log_path: &Path,
        settle: Duration,
    ) -> Result<Self, String> {
        if let Some(d) = log_path.parent() {
            let _ = fs::create_dir_all(d);
        }
        if let Ok(mut f) = File::create(log_path) {
            let _ = writeln!(f, "{} {}", exe.display(), argv.join(" "));
        }

        let mut cmd = Command::new(exe);
        cmd.args(argv)
            .env("DISPLAY", display)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let parent = std::process::id() as libc::pid_t;
        // SAFETY: only async-signal-safe calls (signal, prctl, getppid) in the forked child.
        unsafe {
            cmd.pre_exec(move || {
                // An inherited "ignore" would make the recorder deaf to stop and save.
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                libc::signal(libc::SIGUSR1, libc::SIG_DFL);
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                if libc::getppid() != parent {
                    return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to start {}: {e}", exe.display()))?;

        let shared = Arc::new((Mutex::new(Shared::default()), Condvar::new()));
        let mut readers = Vec::new();
        if let Some(out) = child.stdout.take() {
            let sh = Arc::clone(&shared);
            let recdir = recdir.to_path_buf();
            readers.push(thread::spawn(move || {
                for line in BufReader::new(out).lines().map_while(Result::ok) {
                    let p = PathBuf::from(line.trim());
                    if p.is_absolute() {
                        let is_rec = p.parent() == Some(recdir.as_path());
                        lock(&sh.0).saved_files.push_back((p, is_rec));
                    }
                }
            }));
        }
        if let Some(err) = child.stderr.take() {
            const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;
            let sh = Arc::clone(&shared);
            let log_path_t = log_path.to_path_buf();
            let mut log = OpenOptions::new().append(true).open(&log_path_t).ok();
            let mut written: u64 = fs::metadata(&log_path_t).map(|m| m.len()).unwrap_or(0);
            readers.push(thread::spawn(move || {
                for line in BufReader::new(err).lines().map_while(Result::ok) {
                    if log.is_some() {
                        let add = (line.len() as u64).saturating_add(1);
                        if written.saturating_add(add) > MAX_LOG_BYTES {
                            let prev = log_path_t.with_extension("log.1");
                            let _ = fs::rename(&log_path_t, &prev);
                            log = File::create(&log_path_t).ok();
                            written = 0;
                        }
                        if let Some(ref mut f2) = log {
                            if writeln!(f2, "{line}").is_ok() {
                                written = written.saturating_add(add);
                            }
                        }
                    }
                    let t = line.trim();
                    if t.is_empty() {
                        continue;
                    }
                    let mut g = lock(&sh.0);
                    g.last_err = t.to_string();
                    if t.contains("Started recording") {
                        g.recording = true;
                    } else if t.contains("Stopped recording") {
                        g.recording = false;
                    }
                    sh.1.notify_all();
                }
            }));
        }

        let mut me = Self {
            child,
            shared,
            readers,
        };
        let deadline = Instant::now() + settle;
        while Instant::now() < deadline {
            if let Ok(Some(st)) = me.child.try_wait() {
                me.finish_readers();
                let why = me.last_error();
                return Err(if why.is_empty() {
                    format!("{RECORDER} ended at once ({st})")
                } else {
                    format!("{RECORDER} ended at once: {why}")
                });
            }
            thread::sleep(Duration::from_millis(20));
        }
        Ok(me)
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// The pid cannot belong to another process: it stays ours until `try_wait` reaps it.
    pub fn signal(&mut self, sig: libc::c_int) -> bool {
        self.alive() && unsafe { libc::kill(self.child.id() as libc::pid_t, sig) == 0 }
    }

    pub fn is_recording(&self) -> bool {
        lock(&self.shared.0).recording
    }

    /// Wait until the recorder itself reports that recording is `want`.
    pub fn wait_recording(&mut self, want: bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            {
                let g = lock(&self.shared.0);
                if g.recording == want {
                    return true;
                }
                let step = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(100));
                if step.is_zero() {
                    return false;
                }
                let _ = self.shared.1.wait_timeout(g, step);
            }
            if !self.alive() {
                return self.is_recording() == want;
            }
        }
    }

    /// Paths the recorder reported since the last call; `true` = a recording, not a replay.
    pub fn drain_saved(&self) -> Vec<(PathBuf, bool)> {
        lock(&self.shared.0).saved_files.drain(..).collect()
    }

    pub fn last_error(&self) -> String {
        lock(&self.shared.0).last_err.clone()
    }

    /// Join the pipe readers, but never hang on a pipe some grandchild still holds open.
    fn finish_readers(&mut self) {
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline && !self.readers.iter().all(JoinHandle::is_finished) {
            thread::sleep(Duration::from_millis(10));
        }
        for r in self.readers.drain(..) {
            if r.is_finished() {
                let _ = r.join();
            }
        }
    }

    pub fn stop(&mut self) {
        if self.signal(libc::SIGINT) {
            let deadline = Instant::now() + Duration::from_secs(4);
            while self.alive() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            if self.alive() {
                let _ = self.child.kill();
            }
        }
        let _ = self.child.wait();
        self.finish_readers();
    }
}

impl Drop for RecorderProcess {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------------------------------------------------------------------------------------------
// Requests and status
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    Start,
    Stop,
    Toggle,
    Save(Option<i64>),
    Status,
    /// Settings were changed from outside: re-read them and apply.
    Reload,
}

/// Parse what follows `REPLAY` on the control socket.
pub fn parse_request(rest: &str) -> Option<Request> {
    let mut words = rest.split_whitespace();
    let req = match words.next().unwrap_or("toggle") {
        "on" | "start" => Request::Start,
        "off" | "stop" => Request::Stop,
        "toggle" => Request::Toggle,
        "status" => Request::Status,
        "reload" => Request::Reload,
        "save" => match words.next() {
            None => Request::Save(None),
            Some(s) => Request::Save(Some(s.parse::<i64>().ok().filter(|&n| n > 0)?)),
        },
        _ => return None,
    };
    words.next().is_none().then_some(req)
}

/// Socket line for the `--replay-*` command-line options.
pub fn wire_for_cli(args: &[String]) -> Option<String> {
    let verb = match args.first()?.as_str() {
        "--replay-start" => "start",
        "--replay-stop" => "stop",
        "--replay-toggle" => "toggle",
        "--replay-status" => "status",
        "--replay-save" => match args.get(1).filter(|a| !a.starts_with("--")) {
            Some(s) => return Some(format!("REPLAY save {s}")),
            None => "save",
        },
        _ => return None,
    };
    Some(format!("REPLAY {verb}"))
}

pub fn status_json(
    cfg: &OverlaySettings,
    cap: &CaptureState,
    avail: &Availability,
    encoder: Option<HwEncoder>,
    daemon: bool,
) -> Value {
    let r = &cfg.replay;
    let recorder = match avail {
        Availability::Ready(p) => json!(p.to_string_lossy()),
        _ => Value::Null,
    };
    json!({
        "daemon": daemon,
        "installed": avail.is_ready(),
        "recorder": recorder,
        "hint": avail.hint(),
        "active": cap.replay && cap.capturing,
        "saving": cap.busy,
        "buffered_seconds": cap.ring_seconds,
        "pid": cap.recorder_pid,
        "encoder": encoder.map(HwEncoder::label),
        "enabled": r.enabled,
        "seconds": r.seconds,
        "fps": r.fps,
        "quality": r.quality,
        "audio": r.audio,
        "dir": r.dir_path().to_string_lossy(),
        "target": r.target,
        "container": r.container,
        "last_saved": cap.last_saved,
        "last_error": cap.last_error,
    })
}

/// One line for people (`--replay-status` without `--json`).
pub fn status_line(st: &Value) -> String {
    let secs = st["seconds"].as_i64().unwrap_or(0);
    if st["active"] == true {
        if i18n::current_locale() == "en" {
            format!("Instant Replay: ON \u{b7} {secs}s")
        } else {
            format!(
                "{}: {} \u{b7} {secs}{}",
                i18n::tr("Instant Replay"),
                i18n::tr("On"),
                i18n::tr("s")
            )
        }
    } else if st["installed"] == true {
        i18n::tr("Instant Replay: OFF").to_string()
    } else {
        format!(
            "{}: {}",
            i18n::tr("Instant Replay"),
            st["hint"].as_str().unwrap_or("")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let p = env::temp_dir().join(format!(
                "nfua-replay-test-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }

        fn file(&self, rel: &str, text: &str) -> PathBuf {
            let p = self.0.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, text).unwrap();
            p
        }

        fn script(&self, text: &str) -> PathBuf {
            let p = self.file("recorder", text);
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            p
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn settings(json_text: &str) -> OverlaySettings {
        let t = TempDir::new();
        OverlaySettings::from_path(&t.file("settings.json", json_text))
    }

    fn pair(argv: &[String], k: &str, v: &str) -> bool {
        argv.windows(2).any(|w| w[0] == k && w[1] == v)
    }

    fn argv_for(cfg: &OverlaySettings, enc: HwEncoder) -> Vec<String> {
        build_argv(
            cfg,
            cfg.replay.targets(Some(enc))[0],
            (3840, 2160),
            Path::new("/clips/in"),
            Path::new("/clips/rec"),
            std::slice::from_ref(&cfg.replay.audio),
        )
    }

    /// Stand-in recorder: SIGUSR1 writes a clip and prints its path, SIGINT ends it.
    fn fake_recorder(t: &TempDir) -> PathBuf {
        t.script(&format!(
            "#!/bin/sh\ntrap 'echo x > {0}/out/Replay.mp4; echo {0}/out/Replay.mp4' USR1\n\
             trap 'exit 0' INT\nmkdir -p {0}/out\necho ready >&2\n\
             while :; do sleep 0.01; done\n",
            t.0.display()
        ))
    }

    fn start(t: &TempDir, exe: &Path) -> Result<RecorderProcess, String> {
        RecorderProcess::spawn(
            exe,
            &[],
            ":999",
            &t.0.join("rec"),
            &t.0.join("capture.log"),
            Duration::from_millis(200),
        )
    }

    fn until(limit_ms: u64, mut f: impl FnMut() -> bool) -> bool {
        let end = Instant::now() + Duration::from_millis(limit_ms);
        while Instant::now() < end {
            if f() {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        f()
    }

    #[test]
    fn defaults_match_the_documented_values() {
        let r = settings("{}").replay;
        assert_eq!((r.seconds, r.fps), (60, 60));
        assert_eq!(r.quality, "very_high");
        assert_eq!(r.audio, "default_output");
        assert_eq!(r.container, "mp4");
        assert!(!r.enabled);
        assert!(r.dir_path().ends_with("Videos/Replays"));
    }

    #[test]
    fn nvenc_command_captures_the_focused_window_on_the_gpu() {
        let argv = argv_for(&settings("{}"), HwEncoder::Nvenc);
        for (k, v) in [
            ("-w", "focused"),
            ("-s", "3840x2160"),
            ("-f", "60"),
            ("-encoder", "gpu"),
            ("-bm", "qp"),
            ("-q", "very_high"),
            ("-c", "mp4"),
            ("-r", "60"),
            ("-o", "/clips/in"),
            ("-ro", "/clips/rec"),
            ("-a", "default_output"),
        ] {
            assert!(pair(&argv, k, v), "{k} {v} missing in {argv:?}");
        }
        assert!(!argv.iter().any(|a| a.contains("x11grab") || a == "cpu"));
    }

    #[test]
    fn vaapi_command_captures_the_screen_first() {
        let cfg = settings("{}");
        assert!(pair(&argv_for(&cfg, HwEncoder::Vaapi), "-w", "screen"));
        assert_eq!(
            cfg.replay.targets(Some(HwEncoder::Vaapi)),
            &["screen", "focused"]
        );
        let fixed = settings(r#"{"replay": {"target": "focused"}}"#);
        assert!(pair(&argv_for(&fixed, HwEncoder::Vaapi), "-w", "focused"));
        let fixed = settings(r#"{"replay": {"target": "screen"}}"#);
        assert!(pair(&argv_for(&fixed, HwEncoder::Nvenc), "-w", "screen"));
    }

    #[test]
    fn long_buffers_use_a_fixed_bit_rate() {
        let cfg = settings(r#"{"replay": {"seconds": 1200, "quality": "high"}}"#);
        let argv = argv_for(&cfg, HwEncoder::Nvenc);
        assert!(pair(&argv, "-bm", "cbr") && pair(&argv, "-q", "35000"));
        assert_eq!(buffered_bytes(&cfg, (3840, 2160), 10), 43_750_000);
        assert_eq!(buffered_bytes(&settings("{}"), (3840, 2160), 10), 0);
    }

    #[test]
    fn no_sound_source_means_no_sound_arguments() {
        let cfg = settings(r#"{"replay": {"audio": ""}}"#);
        let argv = build_argv(
            &cfg,
            "focused",
            (1920, 1080),
            Path::new("/a"),
            Path::new("/b"),
            &[],
        );
        assert!(!argv.iter().any(|a| a == "-a" || a == "-ac"));
    }

    #[test]
    fn encoder_detection_by_card() {
        let none = TempDir::new();
        assert_eq!(detect_encoder_in(&none.0), None);

        for (vendor, want) in [
            ("0x1002", Some(HwEncoder::Vaapi)),
            ("0x8086", Some(HwEncoder::Vaapi)),
            // Without its own driver this card has no NVENC.
            ("0x10de", None),
            ("0x1a03", None),
        ] {
            let t = TempDir::new();
            t.file("sys/class/drm/card0/device/vendor", vendor);
            t.file("sys/class/drm/card0-DP-1/status", "connected");
            assert_eq!(detect_encoder_in(&t.0), want, "{vendor}");
        }

        let t = TempDir::new();
        t.file("proc/driver/nvidia/gpus/0000:01:00.0/information", "x");
        t.file("sys/class/drm/card1/device/vendor", "0x10de\n");
        assert_eq!(detect_encoder_in(&t.0), Some(HwEncoder::Nvenc));
        // Two cards: the one the display was booted on wins.
        t.file("sys/class/drm/card2/device/vendor", "0x8086\n");
        t.file("sys/class/drm/card2/device/boot_vga", "1\n");
        assert_eq!(detect_encoder_in(&t.0), Some(HwEncoder::Vaapi));
    }

    #[test]
    fn missing_recorder_is_reported_not_fatal() {
        let _guard = crate::test_locale_guard("en");
        let t = TempDir::new();
        let missing = availability_from(None, std::slice::from_ref(&t.0));
        assert_eq!(missing, Availability::Missing);
        assert!(missing.hint().contains("Install via App Installer"));

        fs::create_dir_all(t.0.join(SANDBOXED_ID)).unwrap();
        let boxed = availability_from(None, std::slice::from_ref(&t.0));
        assert_eq!(boxed, Availability::SandboxedOnly);
        assert!(!boxed.is_ready() && !boxed.hint().is_empty());

        let st = status_json(
            &settings("{}"),
            &CaptureState::default(),
            &missing,
            None,
            false,
        );
        assert_eq!(st["installed"], false);
        assert_eq!(st["active"], false);
        assert!(st["recorder"].is_null() && st["encoder"].is_null());
        assert!(status_line(&st).contains("Not installed"));

        let err = start(&t, &t.0.join("no-such-program")).err().unwrap();
        assert!(err.contains("failed to start"), "{err}");
    }

    #[test]
    fn save_signals_and_real_lengths() {
        let rt = libc::SIGRTMIN();
        assert_eq!(save_plan(None, 60), (libc::SIGUSR1, 60));
        assert_eq!(save_plan(Some(60), 60), (libc::SIGUSR1, 60));
        assert_eq!(save_plan(Some(30), 60), (rt + 2, 30));
        assert_eq!(save_plan(Some(60), 120), (rt + 3, 60));
        // No two-minute signal: the next longer one, reported as what it is.
        assert_eq!(save_plan(Some(120), 600), (rt + 4, 300));
        assert_eq!(save_plan(Some(120), 200), (libc::SIGUSR1, 200));
    }

    #[test]
    fn sigusr1_saves_and_reports_the_clip() {
        let t = TempDir::new();
        let exe = fake_recorder(&t);
        let mut p = start(&t, &exe).unwrap();
        let t0 = Instant::now();
        assert!(p.signal(save_plan(None, 60).0));
        assert!(t0.elapsed() < Duration::from_millis(100));
        let mut got = Vec::new();
        assert!(until(3000, || {
            got.extend(p.drain_saved());
            !got.is_empty()
        }));
        assert_eq!(got, [(t.0.join("out/Replay.mp4"), false)]);
        assert!(p.alive(), "a save must not end the buffer");
    }

    #[test]
    fn drop_stops_and_reaps_the_child() {
        let t = TempDir::new();
        let exe = fake_recorder(&t);
        let p = start(&t, &exe).unwrap();
        let proc_dir = PathBuf::from(format!("/proc/{}", p.pid()));
        assert!(proc_dir.exists());
        drop(p);
        // A zombie would still have its /proc entry.
        assert!(!proc_dir.exists());
    }

    #[test]
    fn recorder_that_ends_at_once_gives_its_reason() {
        let t = TempDir::new();
        let exe = t.script("#!/bin/sh\necho 'no encoder found' >&2\nexit 3\n");
        let err = start(&t, &exe).err().unwrap();
        assert!(err.contains("no encoder found"), "{err}");
    }

    #[test]
    fn signalling_a_dead_recorder_is_refused() {
        let t = TempDir::new();
        let exe = t.script("#!/bin/sh\nsleep 0.4\n");
        let mut p = start(&t, &exe).unwrap();
        assert!(until(3000, || !p.alive()));
        assert!(!p.signal(libc::SIGUSR1));
    }

    #[test]
    fn newest_clip_skips_old_unfinished_and_foreign_files() {
        let t = TempDir::new();
        let start = SystemTime::now() - Duration::from_secs(60);
        let set = |name: &str, age: u64| {
            let p = t.file(name, "video");
            let f = File::options().write(true).open(&p).unwrap();
            f.set_modified(SystemTime::now() - Duration::from_secs(age))
                .unwrap();
            p
        };
        assert_eq!(newest_clip(&t.0, start, Duration::from_secs(1)), None);
        set("old.mp4", 600);
        set("notes.txt", 5);
        set("first.mp4", 30);
        let want = set("second.mp4", 10);
        set("being-written.mp4", 0);
        assert_eq!(
            newest_clip(&t.0, start, Duration::from_secs(5)),
            Some(want)
        );
    }

    #[test]
    fn key_table_checks_replay_values() {
        let t = crate::settings::key_table();
        let ok = |k: &str, v: &str| t.parse(k, &json!(v)).is_ok();
        for (k, v) in [
            ("replay.enabled", "on"),
            ("replay.seconds", "30"),
            ("replay.fps", "120"),
            ("replay.quality", "medium"),
            ("replay.audio", ""),
            ("replay.dir", "/mnt/clips"),
            ("replay.target", "screen"),
        ] {
            assert!(ok(k, v), "{k}={v} refused");
        }
        for (k, v) in [
            ("replay.enabled", "maybe"),
            ("replay.seconds", "5"),
            ("replay.seconds", "99999"),
            ("replay.fps", "0"),
            ("replay.quality", "potato"),
            ("replay.dir", ""),
            ("replay.audio", "a\nb"),
            ("replay.target", "camera"),
        ] {
            assert!(!ok(k, v), "{k}={v} accepted");
        }
    }

    #[test]
    fn older_settings_carry_over_until_a_replay_key_is_stored() {
        let old = settings(
            r#"{"replay_seconds": 300, "fps": "120", "folder": "/data/clips/",
                "desktop_source": "sink.monitor", "container": "mkv"}"#,
        );
        assert_eq!((old.replay.seconds, old.replay_seconds), (300, 300));
        assert_eq!(old.replay.fps, 120);
        assert_eq!(old.replay.dir_path(), Path::new("/data/clips/Replays"));
        assert_eq!(old.replay.audio, "sink.monitor");
        assert_eq!(old.replay.container, "mkv");
        assert_eq!(old.raw["replay.seconds"], 300);

        let new = settings(
            r#"{"replay_seconds": 300, "fps": "120", "replay": {"seconds": 30, "fps": 60}}"#,
        );
        assert_eq!((new.replay.seconds, new.replay_seconds), (30, 30));
        assert_eq!(new.replay.fps, 60);
        assert_eq!(settings(r#"{"desktop_audio": false}"#).replay.audio, "");
    }

    #[test]
    fn both_length_keys_stay_the_same() {
        let one = |k: &str, v: i64| Map::from_iter([(k.to_string(), json!(v))]);
        assert_eq!(
            mirrored_seconds(&one("replay.seconds", 30)),
            Some(("replay_seconds", json!(30)))
        );
        assert_eq!(
            mirrored_seconds(&one("replay_seconds", 120)),
            Some(("replay.seconds", json!(120)))
        );
        assert_eq!(mirrored_seconds(&one("fps", 60)), None);
    }

    #[test]
    fn only_capture_settings_restart_the_buffer() {
        let a = settings("{}").replay;
        let mut b = a.clone();
        b.enabled = true;
        assert!(!a.differs_for_capture(&b));
        b.seconds = 120;
        assert!(a.differs_for_capture(&b));
    }

    #[test]
    fn requests_and_command_line_agree() {
        assert_eq!(parse_request(""), Some(Request::Toggle));
        assert_eq!(parse_request("on"), Some(Request::Start));
        assert_eq!(parse_request("off"), Some(Request::Stop));
        assert_eq!(parse_request("save 30"), Some(Request::Save(Some(30))));
        assert_eq!(parse_request("reload"), Some(Request::Reload));
        for bad in ["save x", "save -5", "save 30 40", "on now", "bogus"] {
            assert_eq!(parse_request(bad), None, "{bad}");
        }
        for (args, want) in [
            (vec!["--replay-start"], Request::Start),
            (vec!["--replay-stop"], Request::Stop),
            (vec!["--replay-toggle"], Request::Toggle),
            (vec!["--replay-save"], Request::Save(None)),
            (vec!["--replay-save", "30"], Request::Save(Some(30))),
            (vec!["--replay-status", "--json"], Request::Status),
        ] {
            let args: Vec<String> = args.into_iter().map(String::from).collect();
            let wire = wire_for_cli(&args).unwrap();
            assert_eq!(parse_request(wire.strip_prefix("REPLAY ").unwrap()), Some(want));
        }
        assert_eq!(wire_for_cli(&["--replay".to_string()]), None);
    }
}
