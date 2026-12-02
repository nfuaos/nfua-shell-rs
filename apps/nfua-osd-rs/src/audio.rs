//! Default audio sink volume control (`wpctl` with `pactl` fallback)
//! serialized under `$XDG_RUNTIME_DIR/nfua-osd-volume.lock`.

use nfua_common_rs::paths;
use std::env;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::process::{Command, Stdio};

const WPCTL_SINK: &str = "@DEFAULT_AUDIO_SINK@";
const PACTL_SINK: &str = "@DEFAULT_SINK@";
pub const MAX_VOLUME: i32 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Wpctl,
    Pactl,
}

fn wpctl_bin() -> String {
    env::var("NFUA_OSD_WPCTL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "wpctl".into())
}

fn pactl_bin() -> String {
    env::var("NFUA_OSD_PACTL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "pactl".into())
}

fn run_cmd(exe: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(exe)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        None
    }
}

/// Parse `"Volume: 0.40 [MUTED]"` -> `Some((40, true))`.
pub fn parse_wpctl(text: &str) -> Option<(i32, bool)> {
    let idx = text.find("Volume:")?;
    let after = text[idx + 7..].trim_start();
    let num_str: String = after
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == ',')
        .map(|c| if c == ',' { '.' } else { c })
        .collect();
    if num_str.is_empty() {
        return None;
    }
    let val: f64 = num_str.parse().ok()?;
    let pct = (val * 100.0).round() as i32;
    Some((pct, text.contains("MUTED")))
}

/// Parse `pactl get-sink-volume` + `pactl get-sink-mute` -> averaged `(level, muted)`.
pub fn parse_pactl(vol_text: &str, mute_text: Option<&str>) -> Option<(i32, bool)> {
    let head = vol_text.split("balance").next().unwrap_or(vol_text);
    let mut sum = 0i64;
    let mut count = 0i64;
    for part in head.split('/').skip(1) {
        let trimmed = part.trim();
        if let Some(pct_str) = trimmed.strip_suffix('%') {
            if let Ok(v) = pct_str.trim().parse::<i64>() {
                sum += v;
                count += 1;
            }
        }
    }
    if count == 0 {
        return None;
    }
    let avg = ((sum as f64) / (count as f64)).round() as i32;
    let muted = mute_text
        .map(|m| m.to_ascii_lowercase().contains("yes"))
        .unwrap_or(false);
    Some((avg, muted))
}

fn read_wpctl() -> Option<(i32, bool)> {
    let out = run_cmd(&wpctl_bin(), &["get-volume", WPCTL_SINK])?;
    parse_wpctl(&out)
}

fn read_pactl() -> Option<(i32, bool)> {
    let bin = pactl_bin();
    let v = run_cmd(&bin, &["get-sink-volume", PACTL_SINK])?;
    let m = run_cmd(&bin, &["get-sink-mute", PACTL_SINK]);
    parse_pactl(&v, m.as_deref())
}

fn probe() -> Option<(Backend, (i32, bool))> {
    let forced = env::var("NFUA_OSD_AUDIO").ok();
    let order: &[Backend] = match forced.as_deref() {
        Some("wpctl") => &[Backend::Wpctl],
        Some("pactl") => &[Backend::Pactl],
        _ => &[Backend::Wpctl, Backend::Pactl],
    };
    for &b in order {
        let res = match b {
            Backend::Wpctl => read_wpctl(),
            Backend::Pactl => read_pactl(),
        };
        if let Some(val) = res {
            return Some((b, val));
        }
    }
    None
}

/// Read current `(level, muted)` from the active backend.
pub fn read() -> Option<(i32, bool)> {
    probe().map(|(_, v)| v)
}

/// Classic step rule: snap to the next or previous multiple of `step`.
/// Levels above 100 set externally are never lowered by `up`.
pub fn next_level(level: i32, step: i32, up: bool) -> i32 {
    let step = step.max(1);
    if up {
        if level >= MAX_VOLUME {
            return level;
        }
        ((level / step + 1) * step).min(MAX_VOLUME)
    } else {
        if level <= 0 {
            return 0;
        }
        ((level - 1) / step) * step
    }
}

fn acquire_volume_lock() -> Option<File> {
    let path = paths::runtime_dir().join("nfua-osd-volume.lock");
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
        .ok()?;
    // SAFETY: `f` is a valid open file descriptor.
    unsafe {
        libc::flock(f.as_raw_fd(), libc::LOCK_EX);
    }
    Some(f)
}

fn write_level(backend: Backend, level: i32) {
    let clamped = level.max(0);
    match backend {
        Backend::Wpctl => {
            let val = format!("{:.2}", f64::from(clamped) / 100.0);
            let _ = run_cmd(&wpctl_bin(), &["set-volume", WPCTL_SINK, &val]);
        }
        Backend::Pactl => {
            let val = format!("{clamped}%");
            let _ = run_cmd(&pactl_bin(), &["set-sink-volume", PACTL_SINK, &val]);
        }
    }
}

fn write_mute(backend: Backend, on: bool) {
    let flag = if on { "1" } else { "0" };
    match backend {
        Backend::Wpctl => {
            let _ = run_cmd(&wpctl_bin(), &["set-mute", WPCTL_SINK, flag]);
        }
        Backend::Pactl => {
            let _ = run_cmd(&pactl_bin(), &["set-sink-mute", PACTL_SINK, flag]);
        }
    }
}

/// Apply a sequence of volume actions (`"up"`, `"down"`, `"mute"`) to `(level, muted)`.
pub fn apply_actions(
    now: (i32, bool),
    actions: &[&str],
    step: i32,
) -> (i32, bool) {
    let (mut level, mut muted) = now;
    for &action in actions {
        match action {
            "mute" => muted = !muted,
            "up" => {
                level = next_level(level, step, true);
                if muted {
                    muted = false;
                }
            }
            "down" => {
                level = next_level(level, step, false);
            }
            _ => {}
        }
    }
    (level, muted)
}

/// Execute a coalesced batch of volume key actions under the volume lock.
pub fn key_batch(actions: &[&str], step: i32) -> Option<(i32, bool)> {
    let _lock = acquire_volume_lock();
    let (backend, orig) = probe()?;
    let (level, muted) = apply_actions(orig, actions, step);
    if level != orig.0 {
        write_level(backend, level);
    }
    if muted != orig.1 {
        write_mute(backend, muted);
    }
    Some((level, muted))
}

/// Execute a single volume key action (`"up"`, `"down"`, `"mute"`).
pub fn key(action: &str, step: i32) -> Option<(i32, bool)> {
    key_batch(&[action], step)
}

/// Set volume level directly (`0..=100`); unmutes when `level > 0`.
pub fn set_level(level: i32) -> Option<(i32, bool)> {
    let target = level.clamp(0, MAX_VOLUME);
    let _lock = acquire_volume_lock();
    let (backend, orig) = probe()?;
    write_level(backend, target);
    let muted = if orig.1 && target > 0 {
        write_mute(backend, false);
        false
    } else {
        orig.1 && target == 0
    };
    Some((target, muted))
}

/// Set mute state explicitly.
pub fn set_mute(on: bool) -> Option<(i32, bool)> {
    let _lock = acquire_volume_lock();
    let (backend, orig) = probe()?;
    write_mute(backend, on);
    Some((orig.0, on))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_wpctl_and_pactl() {
        assert_eq!(parse_wpctl("Volume: 0.40"), Some((40, false)));
        assert_eq!(parse_wpctl("Volume: 0.40 [MUTED]"), Some((40, true)));
        assert_eq!(parse_wpctl("Volume: 1,25"), Some((125, false)));
        assert_eq!(parse_wpctl("garbage"), None);

        let pv = "Volume: front-left: 26214 /  40% / -23.88 dB,   front-right: 39321 /  60% / -13.31 dB\n        balance 0.00";
        assert_eq!(parse_pactl(pv, Some("Mute: yes")), Some((50, true)));
        assert_eq!(parse_pactl(pv, Some("Mute: no")), Some((50, false)));
    }

    #[test]
    fn test_next_level_classic_steps() {
        assert_eq!(next_level(40, 2, true), 42);
        assert_eq!(next_level(41, 2, true), 42);
        assert_eq!(next_level(40, 2, false), 38);
        assert_eq!(next_level(41, 2, false), 40);
        assert_eq!(next_level(0, 2, false), 0);
        assert_eq!(next_level(100, 2, true), 100);
        assert_eq!(next_level(120, 2, true), 120); // never lowers >100
    }

    #[test]
    fn test_apply_actions_unmutes_on_up() {
        assert_eq!(apply_actions((40, true), &["up"], 2), (42, false));
        assert_eq!(apply_actions((40, true), &["down"], 2), (38, true));
        assert_eq!(apply_actions((40, false), &["mute"], 2), (40, true));
    }
}
