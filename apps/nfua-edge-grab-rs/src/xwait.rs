//! Bounded wait for an X11 display at startup, matching `xwait.h` 1:1.
//!
//! - Retries `RustConnection::connect(None)` every 0.25 s up to `NFUA_DISPLAY_WAIT` seconds
//!   (default 8; 0 = one try).
//! - Fails immediately with exit code 75 (`EX_TEMPFAIL`) when `DISPLAY` is unset, invalid,
//!   or `< :100` while `$NFUA_HARNESS` is set.
//! - Retries `NFUA_EDGE_GRAB_DISPLAY_TRIES` (default 5) additional waits spaced
//!   `NFUA_EDGE_GRAB_DISPLAY_PAUSE` seconds apart (default 2), then exits 0 so
//!   `Restart=on-failure` does not spin-loop. With tries = 0, exits 75 after the first wait.

use std::env;
use std::process;
use std::thread;
use std::time::{Duration, Instant};

use x11rb::rust_connection::RustConnection;

pub const EX_TEMPFAIL: i32 = 75;
pub const DEFAULT_WAIT_SECS: f64 = 8.0;
pub const FIRST_TEST_DISPLAY: i32 = 100;

pub fn env_seconds(name: &str, default: f64) -> f64 {
    let Ok(v) = env::var(name) else {
        return default;
    };
    if v.is_empty() {
        return default;
    }
    match v.parse::<f64>() {
        Ok(s) if s.is_finite() => s.clamp(0.0, 86_400.0),
        _ => default,
    }
}

pub fn env_count(name: &str, default: i32) -> i32 {
    let Ok(v) = env::var(name) else {
        return default;
    };
    if v.is_empty() {
        return default;
    }
    match v.parse::<i64>() {
        Ok(n) if n >= 0 => n.min(1000) as i32,
        _ => default,
    }
}

/// Check if retrying cannot possibly help. Returns `Some(reason)` when fatal.
pub fn check_fatal_display(display: Option<&str>, harness: Option<&str>) -> Option<String> {
    let name = match display {
        Some(s) if !s.is_empty() => s,
        _ => return Some("no DISPLAY".to_string()),
    };
    if name.starts_with('/') {
        return None;
    }
    let bytes = name.as_bytes();
    let colon = match name.rfind(':') {
        Some(idx) => idx,
        None => return Some(format!("cannot read DISPLAY {:.200}", name)),
    };
    if colon + 1 >= bytes.len() || !bytes[colon + 1].is_ascii_digit() {
        return Some(format!("cannot read DISPLAY {:.200}", name));
    }
    if colon > 0 && bytes[colon - 1] == b':' {
        return Some(format!("cannot read DISPLAY {:.200}", name));
    }
    if let Some(h) = harness {
        if !h.is_empty() {
            let num_str: String = name[colon + 1..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            let dnum: i32 = num_str.parse().unwrap_or(0);
            if dnum < FIRST_TEST_DISPLAY {
                return Some(format!(
                    "a test never connects to {:.200} (only :{} and up)",
                    name, FIRST_TEST_DISPLAY
                ));
            }
        }
    }
    None
}

fn fmt_g(v: f64) -> String {
    // Match C `%g` formatting cleanly for common durations (0, 0.2, 0.3, 1, 2, 8).
    let s = format!("{:.6}", v);
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "-0" {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

/// One bounded wait for `$DISPLAY`.
/// Returns `Ok((conn, screen_num))` or `Err((why, fatal))`.
pub fn open_once(secs: f64) -> Result<(RustConnection, usize), (String, bool)> {
    let display = env::var("DISPLAY").ok();
    let harness = env::var("NFUA_HARNESS").ok();
    if let Some(why) = check_fatal_display(display.as_deref(), harness.as_deref()) {
        return Err((why, true));
    }
    let start = Instant::now();
    let deadline = start + Duration::from_secs_f64(secs.max(0.0));
    let mut tries: u32 = 0;
    loop {
        tries += 1;
        if let Ok(pair) = RustConnection::connect(None) {
            return Ok(pair);
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let left = deadline.saturating_duration_since(now);
        let step = left.min(Duration::from_millis(250));
        thread::sleep(step);
    }
    let why = format!(
        "{} connection attempt{}, none accepted",
        tries,
        if tries == 1 { "" } else { "s" }
    );
    Err((why, false))
}

/// Resident start path: returns connected `(RustConnection, screen_num)` or exits cleanly
/// with `75` (`EX_TEMPFAIL`) or `0` (after exhausting retries, so `Restart=on-failure` stops).
pub fn start_connect(app: &str, tries_env: &str, pause_env: &str) -> (RustConnection, usize) {
    let secs = env_seconds("NFUA_DISPLAY_WAIT", DEFAULT_WAIT_SECS);
    let tries = env_count(tries_env, 5);
    let pause = env_seconds(pause_env, 2.0);
    let name = env::var("DISPLAY").unwrap_or_default();

    let mut n: i32 = 0;
    loop {
        match open_once(secs) {
            Ok(pair) => {
                if n > 0 {
                    eprintln!("{}: display {} answered at try {}", app, name, n + 1);
                }
                return pair;
            }
            Err((why, true)) => {
                eprintln!("{}: no X display ({}); exit {}", app, why, EX_TEMPFAIL);
                process::exit(EX_TEMPFAIL);
            }
            Err((why, false)) => {
                if tries == 0 {
                    eprintln!(
                        "{}: no X display {} after {} s ({}); exit {} so it can be started again",
                        app,
                        name,
                        fmt_g(secs),
                        why,
                        EX_TEMPFAIL
                    );
                    process::exit(EX_TEMPFAIL);
                }
                if n >= tries {
                    eprintln!(
                        "{}: no X display {} after {} s ({}); {} tries in a row, giving up (exit 0, no restart)",
                        app,
                        name,
                        fmt_g(secs),
                        why,
                        n + 1
                    );
                    process::exit(0);
                }
                eprintln!(
                    "{}: no X display {} after {} s ({}); try {} of {} in {} s",
                    app,
                    name,
                    fmt_g(secs),
                    why,
                    n + 2,
                    tries + 1,
                    fmt_g(pause)
                );
                if pause > 0.0 {
                    thread::sleep(Duration::from_secs_f64(pause));
                }
            }
        }
        n += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fatal_display_checks() {
        assert_eq!(check_fatal_display(None, None).as_deref(), Some("no DISPLAY"));
        assert_eq!(
            check_fatal_display(Some(""), None).as_deref(),
            Some("no DISPLAY")
        );
        assert!(check_fatal_display(Some("bogus"), None)
            .unwrap()
            .contains("cannot read DISPLAY"));
        assert!(check_fatal_display(Some("::1"), None)
            .unwrap()
            .contains("cannot read DISPLAY"));
        assert!(check_fatal_display(Some("/tmp/x.sock"), None).is_none());
        assert!(check_fatal_display(Some(":0"), None).is_none());
        assert!(check_fatal_display(Some(":0"), Some("test"))
            .unwrap()
            .contains("only :100 and up"));
        assert!(check_fatal_display(Some(":99"), Some("1"))
            .unwrap()
            .contains("only :100 and up"));
        assert!(check_fatal_display(Some(":100"), Some("test")).is_none());
        assert!(check_fatal_display(Some(":470.0"), Some("test")).is_none());
    }

    #[test]
    fn test_fmt_g() {
        assert_eq!(fmt_g(8.0), "8");
        assert_eq!(fmt_g(0.2), "0.2");
        assert_eq!(fmt_g(0.3), "0.3");
        assert_eq!(fmt_g(1.0), "1");
        assert_eq!(fmt_g(0.0), "0");
    }
}
