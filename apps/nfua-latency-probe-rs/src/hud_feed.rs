//! Optional 2 Hz heartbeat for `nfua-hud`.
//!
//! While a measurement runs, one line is written atomically (temp file + `rename`, mode 0600) to
//! `$XDG_RUNTIME_DIR/nfua-latency-probe/probe.<pid>` (directory 0700, never a symlink). There is
//! no fallback to a shared directory such as `/tmp`: without a private runtime directory the feed
//! stays off.
//!
//! `v=1 start=<ticks> poll_hz=7998 p99_us=131 miss=0 vbl_miss=0 mono_ns=…`
//!
//! `start` is our start time in clock ticks so the HUD can check the writer is still the same
//! process. The file is removed when the feed is dropped. Nothing is written when the probe is
//! idle, and nothing at all unless the user turned the feed on.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// Minimum spacing between two writes.
pub const MIN_INTERVAL_NS: u64 = 500_000_000;

/// Directory name under `$XDG_RUNTIME_DIR`.
pub const FEED_DIR: &str = "nfua-latency-probe";

/// `$XDG_RUNTIME_DIR/nfua-latency-probe`, or `None` when `XDG_RUNTIME_DIR` is unset, relative,
/// or not a real directory owned by us and closed to others (0700, as systemd creates it).
pub fn feed_dir() -> Option<PathBuf> {
    feed_dir_in(std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from))
}

fn feed_dir_in(runtime: Option<PathBuf>) -> Option<PathBuf> {
    let rt = runtime.filter(|p| p.is_absolute())?;
    let meta = fs::symlink_metadata(&rt).ok()?;
    let private = meta.file_type().is_dir() && meta.uid() == nfua_common_rs::paths::effective_uid() && meta.mode() & 0o077 == 0;
    private.then(|| rt.join(FEED_DIR))
}

/// `/proc/self/stat` field 22.
pub fn self_start_ticks() -> u64 {
    fs::read_to_string("/proc/self/stat")
        .ok()
        .and_then(|s| s.get(s.rfind(')')? + 1..)?.split_whitespace().nth(19)?.parse().ok())
        .unwrap_or(0)
}

/// Values of one heartbeat.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Beat {
    pub poll_hz: u32,
    pub p99_us: u64,
    pub miss: u64,
    pub vbl_miss: u64,
    pub mono_ns: u64,
}

pub fn format_beat(start: u64, b: &Beat) -> String {
    format!(
        "v=1 start={start} poll_hz={} p99_us={} miss={} vbl_miss={} mono_ns={}\n",
        b.poll_hz, b.p99_us, b.miss, b.vbl_miss, b.mono_ns
    )
}

#[derive(Debug)]
pub struct HudFeed {
    path: PathBuf,
    start: u64,
    last_ns: Option<u64>,
}

impl HudFeed {
    /// Open the feed in `dir` (created 0700); `None` if the directory is a symlink or not private
    /// to us.
    pub fn open_in(dir: &Path) -> Option<Self> {
        nfua_common_rs::paths::create_dir_0700(dir).ok()?;
        Some(Self { path: dir.join(format!("probe.{}", std::process::id())), start: self_start_ticks(), last_ns: None })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Write `b` unless the last write was under 500 ms ago. Returns whether it wrote.
    pub fn beat(&mut self, b: &Beat) -> io::Result<bool> {
        if self.last_ns.is_some_and(|l| b.mono_ns.saturating_sub(l) < MIN_INTERVAL_NS) {
            return Ok(false);
        }
        let dir = self.path.parent().unwrap_or(Path::new("."));
        let tmp = dir.join(format!(".probe.{}.tmp", std::process::id()));
        let _ = fs::remove_file(&tmp);
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)?;
        f.write_all(format_beat(self.start, b).as_bytes())?;
        drop(f);
        fs::rename(&tmp, &self.path)?;
        self.last_ns = Some(b.mono_ns);
        Ok(true)
    }
}

impl Drop for HudFeed {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn private_runtime(tag: &str) -> PathBuf {
        let rt = std::env::temp_dir().join(format!("nfua-probe-hud-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&rt);
        fs::create_dir_all(&rt).unwrap();
        fs::set_permissions(&rt, fs::Permissions::from_mode(0o700)).unwrap();
        rt
    }

    #[test]
    fn beats_are_rate_limited_private_and_removed_on_drop() {
        let rt = private_runtime("beat");
        let dir = feed_dir_in(Some(rt.clone())).unwrap();
        assert_eq!(dir, rt.join("nfua-latency-probe"));
        let path;
        {
            let mut f = HudFeed::open_in(&dir).unwrap();
            path = f.path().to_path_buf();
            let b = Beat { poll_hz: 7998, p99_us: 131, miss: 0, vbl_miss: 0, mono_ns: 1_000_000_000 };
            assert!(f.beat(&b).unwrap());
            assert!(!f.beat(&Beat { mono_ns: 1_400_000_000, ..b }).unwrap(), "2 Hz at most");
            assert!(f.beat(&Beat { mono_ns: 1_500_000_000, poll_hz: 8000, ..b }).unwrap());
            let text = fs::read_to_string(&path).unwrap();
            assert!(text.starts_with("v=1 start="), "{text}");
            assert!(text.contains(" poll_hz=8000 p99_us=131 miss=0 vbl_miss=0 mono_ns=1500000000\n"));
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
            assert!(self_start_ticks() > 0);
        }
        assert!(!path.exists());
        let _ = fs::remove_dir_all(&rt);
    }

    #[test]
    fn the_feed_never_lands_in_a_shared_or_redirected_place() {
        assert_eq!(feed_dir_in(None), None, "no XDG_RUNTIME_DIR, no feed (never /tmp)");
        assert_eq!(feed_dir_in(Some(PathBuf::from("relative/run"))), None);
        // A world-readable runtime directory is refused.
        let open = private_runtime("open");
        fs::set_permissions(&open, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(feed_dir_in(Some(open.clone())), None);
        // A symlinked feed directory is refused by open_in.
        let rt = private_runtime("link");
        let elsewhere = rt.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, rt.join(FEED_DIR)).unwrap();
        assert!(HudFeed::open_in(&feed_dir_in(Some(rt.clone())).unwrap()).is_none());
        // The runtime directory itself may not be a symlink either.
        let link_rt = std::env::temp_dir().join(format!("nfua-probe-hud-rtlink-{}", std::process::id()));
        let _ = fs::remove_file(&link_rt);
        std::os::unix::fs::symlink(&rt, &link_rt).unwrap();
        assert_eq!(feed_dir_in(Some(link_rt.clone())), None);
        let _ = fs::remove_file(&link_rt);
        let _ = fs::remove_dir_all(&open);
        let _ = fs::remove_dir_all(&rt);
    }
}
