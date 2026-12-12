//! "Smooth Gaming" switch: the global frame limiter's config file (`~/.config/framepace/config`).
//!
//! The limiter re-reads the file every 250 ms, so a change reaches running games at once. Only
//! `fps_limit`, `mode` and `vsync` are ever touched; comments and every other key stay as they are.

use std::fs;
use std::path::{Path, PathBuf};

use nfua_common_rs::paths::{self, XdgKind};

use crate::{adv_display, backends};

const MIN_CAP: i64 = 30;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Config {
    pub fps_limit: f64,
    pub mode: String,
    pub vsync: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct State {
    /// Refresh rate of the primary monitor, rounded; `None` without a display.
    pub hz: Option<i64>,
    pub config: Config,
}

impl State {
    pub fn cap(&self) -> Option<i64> {
        self.hz.map(cap_for)
    }

    pub fn on(&self) -> bool {
        self.cap().is_some_and(|c| self.config.fps_limit == c as f64)
            && self.config.mode == "early"
            && matches!(self.config.vsync.as_str(), "mailbox" | "fast")
    }

    pub fn status_line(&self) -> String {
        let limit = self.config.fps_limit;
        match (self.hz, self.cap()) {
            (None, _) if limit <= 0.0 => {
                "Unavailable — no active monitor refresh rate detected (needed for Hz − 3 FPS cap)".to_string()
            }
            (None, _) => format!(
                "Unavailable — no active monitor refresh rate detected (custom {limit} FPS cap in config)"
            ),
            (Some(hz), Some(cap)) if self.on() => {
                format!("Active: {hz} Hz display → {cap} FPS cap + Smooth VSync (live hot-reload)")
            }
            _ if limit <= 0.0 => "Off — Uncapped FPS (fps_limit=0)".to_string(),
            (_, Some(cap)) => format!("Off — your own cap of {limit} FPS is set; switch on for {cap} FPS"),
            _ => format!("Off — your own cap of {limit} FPS is set"),
        }
    }
}

/// Three frames below the refresh rate, never below 30.
pub fn cap_for(hz: i64) -> i64 {
    (hz - 3).max(MIN_CAP)
}

pub fn config_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config).join("framepace").join("config")
}

/// Byte range of the value of an active `key=value` line (the part before any `#`).
fn value_range(line: &str, keys: &[&str]) -> Option<std::ops::Range<usize>> {
    let code = &line[..line.find('#').unwrap_or(line.len())];
    let (key, val) = code.split_once('=')?;
    if !keys.contains(&key.trim()) {
        return None;
    }
    let lead = key.len() + 1 + (val.len() - val.trim_start().len());
    Some(lead..lead + val.trim().len())
}

/// The limiter takes the last line of a key; `present_mode` is another name for `vsync`.
const VSYNC_KEYS: [&str; 2] = ["vsync", "present_mode"];

pub fn parse(text: &str) -> Config {
    let get = |keys: &[&str]| {
        text.lines()
            .rev()
            .find_map(|l| value_range(l, keys).map(|r| l[r].to_string()))
    };
    Config {
        fps_limit: get(&["fps_limit"]).and_then(|v| v.parse().ok()).unwrap_or(0.0),
        mode: get(&["mode"]).unwrap_or_else(|| "early".into()),
        vsync: get(&VSYNC_KEYS).unwrap_or_default(),
    }
}

fn set_key(text: &mut String, keys: &[&str], value: &str) {
    let mut out = String::with_capacity(text.len() + 24);
    let mut found = false;
    for line in text.split_inclusive('\n') {
        match value_range(line, keys) {
            Some(r) => {
                found = true;
                out.push_str(&line[..r.start]);
                out.push_str(value);
                out.push_str(&line[r.end..]);
            }
            None => out.push_str(line),
        }
    }
    if !found {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format!("{}={value}\n", keys[0]));
    }
    *text = out;
}

/// `Some(cap)` switches smooth gaming on; `None` removes the frame cap and nothing else.
pub fn updated(text: &str, cap: Option<i64>) -> String {
    let mut out = text.to_string();
    if out.is_empty() {
        out.push_str("# Frame limiter settings (re-read every 250 ms, also by running games)\n");
    }
    set_key(&mut out, &["fps_limit"], &cap.unwrap_or(0).to_string());
    if cap.is_some() {
        set_key(&mut out, &["mode"], "early");
        set_key(&mut out, &VSYNC_KEYS, "mailbox");
    }
    out
}

pub fn write_at(path: &Path, cap: Option<i64>) -> Result<(), String> {
    let path = &fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let old = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("could not read the frame limiter settings: {e}")),
    };
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("could not create directory: {e}"))?;
    }
    // Replaced in one step: a game may read the file at any moment.
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    fs::write(&tmp, updated(&old, cap))
        .and_then(|()| fs::rename(&tmp, path))
        .map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("could not save the frame limiter settings: {e}")
        })
}

pub fn load() -> State {
    State {
        hz: adv_display::primary_refresh_hz(),
        config: parse(&fs::read_to_string(config_path()).unwrap_or_default()),
    }
}

/// Switch smooth gaming on or off; returns the line for the status banner.
pub fn set(on: bool) -> Result<String, String> {
    let cap = if on {
        Some(load().cap().ok_or("The monitor's refresh rate could not be read.")?)
    } else {
        None
    };
    let path = config_path();
    if !path.starts_with("/tmp") && backends::is_sandboxed() {
        return Ok(format!("Dry-run: would set fps_limit={} in {}", cap.unwrap_or(0), path.display()));
    }
    write_at(&path, cap)?;
    Ok(match cap {
        Some(c) => format!("Smooth gaming is on: {c} FPS cap with VSync. Running games follow at once."),
        None => "Smooth gaming is off: no FPS cap. Running games follow at once.".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "# my notes\nfps_limit=0\nmode=late\nvsync = off  # tearing\ncushion_us=500\n\
                          exclude=browser,player\n#fps_limit=99\nspin_us=500";

    fn state(hz: i64, text: &str) -> State {
        State { hz: Some(hz), config: parse(text) }
    }

    #[test]
    fn cap_is_three_below_refresh_and_clamped() {
        for (hz, cap) in [(144, 141), (160, 157), (240, 237), (60, 57), (33, 30), (30, 30), (24, 30)] {
            assert_eq!(cap_for(hz), cap);
        }
    }

    #[test]
    fn on_keeps_comments_and_other_keys() {
        let t = updated(SAMPLE, Some(141));
        assert_eq!(
            t,
            "# my notes\nfps_limit=141\nmode=early\nvsync = mailbox  # tearing\ncushion_us=500\n\
             exclude=browser,player\n#fps_limit=99\nspin_us=500"
        );
        assert!(state(144, &t).on());
        assert_eq!(updated(&t, Some(141)), t);
    }

    #[test]
    fn off_only_removes_the_cap() {
        let on = updated(SAMPLE, Some(141));
        assert_eq!(updated(&on, None), on.replace("fps_limit=141", "fps_limit=0"));
        assert_eq!(updated("mode=late", None), "mode=late\nfps_limit=0\n");
    }

    #[test]
    fn last_line_and_alias_win() {
        let c = parse("fps_limit=60\nfps_limit=90\nvsync=mailbox\npresent_mode=off\n");
        assert_eq!((c.fps_limit, c.vsync.as_str()), (90.0, "off"));
        let t = updated("fps_limit=60\nfps_limit=90\nvsync=off\npresent_mode=off\n", Some(57));
        assert!(state(60, &t).on(), "{t}");
        assert_eq!(parse("fps_limit=x"), Config { mode: "early".into(), ..Default::default() });
    }

    #[test]
    fn status_line_says_what_is_active() {
        assert_eq!(
            state(144, &updated("", Some(141))).status_line(),
            "Active: 144 Hz display → 141 FPS cap + Smooth VSync (live hot-reload)"
        );
        assert_eq!(state(144, "").status_line(), "Off — Uncapped FPS (fps_limit=0)");
        let own = state(160, &updated("", Some(141)));
        assert!(!own.on());
        assert!(own.status_line().contains("141 FPS") && own.status_line().contains("157 FPS"));
        assert!(!State { hz: None, config: parse("fps_limit=60") }.on());
    }

    #[test]
    fn file_is_created_and_updated_in_place() {
        let dir = std::env::temp_dir().join(format!("nfua-framepace-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let f = dir.join("framepace/config");
        write_at(&f, Some(157)).unwrap();
        assert!(state(160, &fs::read_to_string(&f).unwrap()).on());
        // A linked file stays a link.
        let link = dir.join("link");
        std::os::unix::fs::symlink(&f, &link).unwrap();
        write_at(&link, None).unwrap();
        assert!(link.is_symlink());
        assert_eq!(parse(&fs::read_to_string(&f).unwrap()).fps_limit, 0.0);
        assert_eq!(fs::read_dir(f.parent().unwrap()).unwrap().count(), 1, "no temporary file left");
        fs::remove_dir_all(&dir).unwrap();
    }
}
