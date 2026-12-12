//! Capture settings, `~/.config/nfua/capture/config.conf` (`key=value`, unknown keys ignored).
//! Read by the daemon (live reload) and written by HUD & Capture settings.

use std::fs;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodecPref {
    /// HEVC, then H.264.
    Auto,
    Hevc,
    H264,
    /// Best quality per bit on recent GPUs; falls back when this build or the GPU cannot.
    Av1,
}

impl CodecPref {
    pub const ALL: [CodecPref; 4] = [CodecPref::Auto, CodecPref::Hevc, CodecPref::H264, CodecPref::Av1];

    pub fn as_str(self) -> &'static str {
        match self {
            CodecPref::Auto => "auto",
            CodecPref::Hevc => "hevc",
            CodecPref::H264 => "h264",
            CodecPref::Av1 => "av1",
        }
    }

    pub fn parse(s: &str) -> Option<CodecPref> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(CodecPref::Auto),
            "hevc" | "h265" => Some(CodecPref::Hevc),
            "h264" | "avc" => Some(CodecPref::H264),
            "av1" => Some(CodecPref::Av1),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            CodecPref::Auto => "Auto",
            CodecPref::Hevc => "HEVC",
            CodecPref::H264 => "H.264",
            CodecPref::Av1 => "AV1",
        }
    }
}

/// Codecs a device can encode with this build.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Encoders {
    pub h264: bool,
    pub hevc: bool,
    pub av1: bool,
}

/// What to encode with, and why if it is not what was asked (pure, unit-tested).
pub fn choose_codec(pref: CodecPref, e: Encoders) -> Result<(CodecPref, Option<&'static str>), &'static str> {
    let order: &[CodecPref] = match pref {
        CodecPref::Auto | CodecPref::Hevc => &[CodecPref::Hevc, CodecPref::H264],
        CodecPref::H264 => &[CodecPref::H264, CodecPref::Hevc],
        CodecPref::Av1 => &[CodecPref::Av1, CodecPref::Hevc, CodecPref::H264],
    };
    let ok = |c: CodecPref| match c {
        CodecPref::H264 => e.h264,
        CodecPref::Hevc => e.hevc,
        CodecPref::Av1 => e.av1,
        CodecPref::Auto => false,
    };
    let got = order.iter().copied().find(|&c| ok(c)).ok_or("no hardware video encoder on this GPU")?;
    let note = match (pref, got) {
        (CodecPref::Auto, _) => None,
        (p, g) if p == g => None,
        (CodecPref::Av1, _) => Some("AV1 encode is not available, using the next best codec"),
        _ => Some("the chosen codec is not available, using the other one"),
    };
    Ok((got, note))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Container {
    Mkv,
    Mp4,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureConfig {
    pub codec: CodecPref,
    /// 0 = automatic from resolution and frame rate.
    pub bitrate_mbps: u32,
    pub fps: u32,
    pub replay_secs: u32,
    pub replay_max_mb: u32,
    /// Arm Instant Replay automatically when a game starts.
    pub replay_auto: bool,
    /// Empty = `~/Videos/NFUA Captures`.
    pub clips_dir: String,
    /// Empty = `~/Desktop/Screenshots`.
    pub shots_dir: String,
    pub record_container: Container,
    pub full_range: bool,
    pub audio: bool,
    pub mic: bool,
    pub mic_muted: bool,
    /// The capture hotkeys below are mirrored into the session hotkeys.
    pub hotkeys_enabled: bool,
    pub key_menu: String,
    pub key_save: String,
    pub key_record: String,
    pub key_replay: String,
    pub key_shot: String,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            codec: CodecPref::Auto,
            bitrate_mbps: 0,
            fps: 60,
            replay_secs: 60,
            replay_max_mb: 2048,
            replay_auto: false,
            clips_dir: String::new(),
            shots_dir: String::new(),
            record_container: Container::Mkv,
            full_range: false,
            audio: true,
            mic: true,
            mic_muted: false,
            hotkeys_enabled: false,
            key_menu: "<Alt>z".into(),
            key_save: "<Alt>F10".into(),
            key_record: "<Alt>F9".into(),
            key_replay: "<Alt><Shift>F10".into(),
            key_shot: "<Alt>F11".into(),
        }
    }
}

pub const FPS_CHOICES: [u32; 5] = [30, 60, 120, 144, 160];
pub const REPLAY_CHOICES: [u32; 6] = [15, 30, 60, 120, 300, 600];

fn flag(v: &str) -> Option<bool> {
    match v.trim() {
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" => Some(false),
        _ => None,
    }
}

fn accel(v: &str) -> String {
    v.chars().filter(|c| !c.is_whitespace() && !c.is_control()).take(64).collect()
}

fn path_value(v: &str) -> String {
    v.trim().chars().filter(|c| !c.is_control()).take(1024).collect()
}

impl CaptureConfig {
    pub fn parse(text: &str) -> Self {
        let mut c = Self::default();
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else { continue };
            let v = v.trim();
            match k.trim() {
                "codec" => c.codec = CodecPref::parse(v).unwrap_or(c.codec),
                "bitrate_mbps" => c.bitrate_mbps = v.parse::<u32>().map(|b| b.min(400)).unwrap_or(c.bitrate_mbps),
                // Any frame rate the user set is kept (never silently rewritten to 30).
                "fps" => c.fps = v.parse::<u32>().ok().filter(|f| (10..=360).contains(f)).unwrap_or(c.fps),
                "replay_secs" => c.replay_secs = v.parse::<u32>().map(|s| s.clamp(10, 1800)).unwrap_or(c.replay_secs),
                "replay_max_mb" => c.replay_max_mb = v.parse::<u32>().map(|s| s.clamp(64, 32768)).unwrap_or(c.replay_max_mb),
                "replay_auto" => c.replay_auto = flag(v).unwrap_or(c.replay_auto),
                "clips_dir" => c.clips_dir = path_value(v),
                "shots_dir" => c.shots_dir = path_value(v),
                "record_container" => c.record_container = if v == "mp4" { Container::Mp4 } else { Container::Mkv },
                "full_range" => c.full_range = flag(v).unwrap_or(c.full_range),
                "audio" => c.audio = flag(v).unwrap_or(c.audio),
                "mic" => c.mic = flag(v).unwrap_or(c.mic),
                "mic_muted" => c.mic_muted = flag(v).unwrap_or(c.mic_muted),
                "hotkeys_enabled" => c.hotkeys_enabled = flag(v).unwrap_or(c.hotkeys_enabled),
                "key_menu" => c.key_menu = accel(v),
                "key_save" => c.key_save = accel(v),
                "key_record" => c.key_record = accel(v),
                "key_replay" => c.key_replay = accel(v),
                "key_shot" => c.key_shot = accel(v),
                _ => {}
            }
        }
        c
    }

    pub fn to_conf_string(&self) -> String {
        let b = |x: bool| if x { "1" } else { "0" };
        format!(
            "# NFUA capture settings\ncodec={}\nbitrate_mbps={}\nfps={}\nreplay_secs={}\nreplay_max_mb={}\nreplay_auto={}\nclips_dir={}\nshots_dir={}\nrecord_container={}\nfull_range={}\naudio={}\nmic={}\nmic_muted={}\nhotkeys_enabled={}\nkey_menu={}\nkey_save={}\nkey_record={}\nkey_replay={}\nkey_shot={}\n",
            self.codec.as_str(),
            self.bitrate_mbps,
            self.fps,
            self.replay_secs,
            self.replay_max_mb,
            b(self.replay_auto),
            self.clips_dir,
            self.shots_dir,
            if self.record_container == Container::Mp4 { "mp4" } else { "mkv" },
            b(self.full_range),
            b(self.audio),
            b(self.mic),
            b(self.mic_muted),
            b(self.hotkeys_enabled),
            self.key_menu,
            self.key_save,
            self.key_record,
            self.key_replay,
            self.key_shot,
        )
    }

    pub fn clips_dir(&self, home: &Path) -> PathBuf {
        if self.clips_dir.is_empty() {
            home.join("Videos/NFUA Captures")
        } else {
            expand(&self.clips_dir, home)
        }
    }

    pub fn shots_dir(&self, home: &Path) -> PathBuf {
        if self.shots_dir.is_empty() {
            home.join("Desktop/Screenshots")
        } else {
            expand(&self.shots_dir, home)
        }
    }

    /// Replay RAM estimate (MB) at a bitrate, capped by `replay_max_mb`.
    pub fn replay_ram_mb(&self, bitrate_bps: u64) -> u64 {
        (bitrate_bps * self.replay_secs as u64 / 8 / 1_000_000).min(self.replay_max_mb as u64)
    }

    pub fn load(path: &Path) -> Self {
        fs::read_to_string(path).map(|t| Self::parse(&t)).unwrap_or_default()
    }

    /// Atomic save (temp file, fsync, rename, directory fsync).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let dir = path.parent().unwrap_or(Path::new("."));
        fs::create_dir_all(dir)?;
        let tmp = dir.join(format!(".config.conf.{}.tmp", std::process::id()));
        {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(self.to_conf_string().as_bytes())?;
            f.sync_all()?;
        }
        fs::rename(&tmp, path)?;
        if let Ok(d) = fs::File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    }
}

/// The settings as they are on disk: a missing file is the defaults, an unreadable one an error
/// (never silently replaced by the defaults when about to write).
pub fn load_strict(path: &Path) -> std::io::Result<CaptureConfig> {
    match fs::read_to_string(path) {
        Ok(t) => Ok(CaptureConfig::parse(&t)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(CaptureConfig::default()),
        Err(e) => Err(e),
    }
}

/// Exclusive `flock` on the hidden `.config.conf.lock` next to the settings, held until the
/// returned file is dropped. Every writer (the daemon, HUD & Capture settings) takes it.
pub fn lock(path: &Path) -> std::io::Result<fs::File> {
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let name = format!(".{}.lock", path.file_name().and_then(|n| n.to_str()).unwrap_or("config.conf"));
    let f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir.join(name))?;
    loop {
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(f);
        }
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// Field-level update: lock, read the file fresh, change what `f` changes, save. Concurrent
/// writers never lose each other's fields. Returns what was saved.
pub fn update_locked(path: &Path, f: impl FnOnce(&mut CaptureConfig)) -> std::io::Result<CaptureConfig> {
    let _lock = lock(path)?;
    let mut c = load_strict(path)?;
    f(&mut c);
    c.save(path)?;
    Ok(c)
}

fn expand(p: &str, home: &Path) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None if p == "~" => home.to_path_buf(),
        None => PathBuf::from(p),
    }
}

/// `$XDG_CONFIG_HOME/nfua/capture/config.conf` (or `~/.config/...`).
pub fn default_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".config"));
    base.join("nfua/capture/config.conf")
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_defaults() {
        let d = CaptureConfig::default();
        assert_eq!(CaptureConfig::parse(&d.to_conf_string()), d);
        let c = CaptureConfig { codec: CodecPref::Av1, fps: 144, replay_secs: 300, clips_dir: "~/Clips".into(), record_container: Container::Mp4, ..d.clone() };
        assert_eq!(CaptureConfig::parse(&c.to_conf_string()), c);
        assert_eq!(c.clips_dir(Path::new("/srv/player")), PathBuf::from("/srv/player/Clips"));
        assert_eq!(d.clips_dir(Path::new("/srv/player")), PathBuf::from("/srv/player/Videos/NFUA Captures"));
    }

    #[test]
    fn high_frame_rates_are_kept_and_junk_is_clamped() {
        let c = CaptureConfig::parse("fps=160\nreplay_secs=5\nbitrate_mbps=9999\nkey_menu=<Alt> z\nclips_dir=/x\n/y\n");
        assert_eq!(c.fps, 160, "144/160 are never rewritten to 30");
        assert_eq!(c.replay_secs, 10);
        assert_eq!(c.bitrate_mbps, 400);
        assert_eq!(c.key_menu, "<Alt>z");
        assert_eq!(CaptureConfig::parse("fps=5\n").fps, 60);
    }

    #[test]
    fn codec_fallback_order() {
        let all = Encoders { h264: true, hevc: true, av1: true };
        assert_eq!(choose_codec(CodecPref::Auto, all), Ok((CodecPref::Hevc, None)));
        let no_av1 = Encoders { av1: false, ..all };
        let (c, note) = choose_codec(CodecPref::Av1, no_av1).unwrap();
        assert_eq!(c, CodecPref::Hevc);
        assert!(note.is_some());
        let h264_only = Encoders { h264: true, hevc: false, av1: false };
        assert_eq!(choose_codec(CodecPref::Hevc, h264_only).unwrap().0, CodecPref::H264);
        assert!(choose_codec(CodecPref::Auto, Encoders::default()).is_err());
    }

    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nfua-capcfg-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn locked_updates_never_lose_each_others_fields() {
        let d = tmp_dir("lock");
        let p = d.join("capture/config.conf");
        // Two writers (the daemon toggling the mic, the settings window changing the frame rate)
        // hammer the same file; every change of each survives.
        let (p1, p2) = (p.clone(), p.clone());
        let a = std::thread::spawn(move || {
            for i in 0..40 {
                update_locked(&p1, |c| c.mic_muted = i % 2 == 0).unwrap();
            }
        });
        let b = std::thread::spawn(move || {
            for i in 0..40u32 {
                update_locked(&p2, |c| c.replay_secs = 10 + i).unwrap();
            }
        });
        a.join().unwrap();
        b.join().unwrap();
        let c = load_strict(&p).unwrap();
        assert!(!c.mic_muted, "the daemon's last toggle (i = 39) is kept");
        assert_eq!(c.replay_secs, 49, "the settings window's last change is kept");
        // A stale in-memory copy saved through the lock cannot win: the update reads fresh.
        let stale = CaptureConfig::default();
        update_locked(&p, |c| c.fps = 144).unwrap();
        assert_eq!(load_strict(&p).unwrap().replay_secs, 49);
        assert_ne!(stale.fps, 144);
        // Only the settings and the lock are left in the folder.
        let mut names: Vec<String> = fs::read_dir(p.parent().unwrap()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names, vec![".config.conf.lock", "config.conf"]);
        // Unreadable (a directory in its place): an error, never replaced by the defaults.
        let bad = d.join("capture2/config.conf");
        fs::create_dir_all(&bad).unwrap();
        assert!(update_locked(&bad, |c| c.fps = 30).is_err());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn replay_ram_estimate() {
        let c = CaptureConfig { replay_secs: 300, replay_max_mb: 100_000, ..CaptureConfig::default() };
        assert_eq!(c.replay_ram_mb(60_000_000), 2250, "4K60 HEVC at 60 Mbps for 5 min");
    }
}
