//! Names, paths, request validation, formatting, and automation-session safety gate.
//!
//! Mirrors `nfua_restore/names.py`, `nfua_restore/gate.py`, and `nfua_common/fmt.py`.

use std::env;
use std::fs;
use std::path::PathBuf;

use nfua_common_rs::paths;

pub const APP: &str = "nfua-restore";
pub const NAME: &str = "Restore points";
pub const WIZARD: &str = "System Restore";
pub const VERSION: &str = "0.1.0";

pub const STATE_DIR: &str = "/var/lib/nfua-restore";
pub const POINTS_DIR: &str = "/var/lib/nfua-restore/points";
pub const CONF_FILE: &str = "/etc/nfua-restore/restore.json";
/// Written by the initramfs when a snapshot runs as a read-only trial.
pub const TRIAL_FILE: &str = "/run/nfua-snap/active.json";

pub const GB: u64 = 1024 * 1024 * 1024;
pub const MANUAL: &str = "Manual";
pub const DESC_MAX: usize = 120;

pub const GATE_WORDS: &str = "Started from an automation session: restore points can only be looked at here (--list, --status, --scan, --plan). Open System Protection from the Start menu to create, delete or restore points.";

/// Validation error (maps to CLI exit code 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invalid(pub String);

impl std::fmt::Display for Invalid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Invalid {}

/// Validate restore point ID (`^\d{8}-\d{6}(-\d{1,3})?$`).
pub fn check_id(v: &str) -> Result<String, Invalid> {
    if is_valid_id(v) {
        Ok(v.to_string())
    } else {
        let preview: String = v.chars().take(40).collect();
        Err(Invalid(format!("not a restore point id: '{preview}'")))
    }
}

pub fn is_valid_id(v: &str) -> bool {
    let bytes = v.as_bytes();
    if bytes.len() < 15 {
        return false;
    }
    if !bytes[0..8].iter().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if bytes[8] != b'-' {
        return false;
    }
    if !bytes[9..15].iter().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if bytes.len() == 15 {
        return true;
    }
    if bytes[15] != b'-' {
        return false;
    }
    let suffix = &bytes[16..];
    !suffix.is_empty() && suffix.len() <= 3 && suffix.iter().all(|b| b.is_ascii_digit())
}

/// Clean description: one line of plain text, control characters stripped, max 120 chars.
pub fn clean_description(v: &str) -> Result<String, Invalid> {
    let replaced: String = v
        .chars()
        .map(|c| {
            let code = c as u32;
            if code <= 0x1f || code == 0x7f {
                ' '
            } else {
                c
            }
        })
        .collect();
    let collapsed = replaced.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return Err(Invalid("the restore point needs a description".into()));
    }
    Ok(collapsed.chars().take(DESC_MAX).collect())
}

/// Normalize restore point type string (case-insensitive, excluding Undo).
pub fn parse_create_type(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "manual" => Some("Manual"),
        "install" => Some("Install"),
        "update" => Some("Update"),
        "driver" => Some("Driver"),
        "settings" => Some("Settings"),
        "scheduled" => Some("Scheduled"),
        _ => None,
    }
}

/// Load automation marker prefixes from `automation.txt` in standard NFUA locations.
fn load_automation_prefixes() -> Vec<String> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(over) = env::var("NFUA_AUTOMATION_FILE") {
        if !over.is_empty() {
            candidates.push(PathBuf::from(over));
        }
    }
    if let Ok(common) = env::var("NFUA_COMMON") {
        if !common.is_empty() {
            candidates.push(PathBuf::from(common).join("nfua_common/data/automation.txt"));
        }
    }
    candidates.push(PathBuf::from("/usr/share/nfua/automation.txt"));
    candidates.push(PathBuf::from(
        "/usr/lib/python3/dist-packages/nfua_common/data/automation.txt",
    ));
    candidates.push(PathBuf::from(
        "/usr/local/lib/python3/dist-packages/nfua_common/data/automation.txt",
    ));
    if let Ok(exe) = env::current_exe() {
        for anc in exe.ancestors().take(6) {
            candidates.push(anc.join("nfua-common/nfua_common/data/automation.txt"));
            candidates.push(anc.join("nfua-common-dev/nfua_common/data/automation.txt"));
        }
    }

    let mut prefixes = Vec::new();
    for cand in candidates {
        if let Ok(text) = fs::read_to_string(&cand) {
            for line in text.lines() {
                let body = line.split('#').next().unwrap_or("").trim();
                if let Some(rest) = body.strip_prefix("prefix ") {
                    let p = rest.trim();
                    if !p.is_empty() && !prefixes.iter().any(|x| x == p) {
                        prefixes.push(p.to_string());
                    }
                }
            }
            if !prefixes.is_empty() {
                break;
            }
        }
    }
    prefixes
}

/// Check if this process is running inside an automated agent session.
///
/// Mirrors `nfua_restore/gate.py` + `nfua_common_rs::paths::in_automation()`.
pub fn gate_refusal() -> Option<&'static str> {
    if paths::in_automation() {
        return Some(GATE_WORDS);
    }
    let prefixes = load_automation_prefixes();
    if !prefixes.is_empty()
        && env::vars().any(|(k, v)| {
            !v.is_empty() && prefixes.iter().any(|p| k.starts_with(p.as_str()))
        })
    {
        return Some(GATE_WORDS);
    }
    None
}

/// Format byte size with 3 significant digits (cut off, matching `nfua_common.fmt.size`).
pub fn fmt_size(bytes: Option<u64>, missing: &str) -> String {
    let Some(n) = bytes else {
        return missing.to_string();
    };
    const UNITS: &[&str] = &["bytes", "KB", "MB", "GB", "TB", "PB"];
    const STEP: u64 = 1024;
    if n < STEP {
        return format!("{n} {}", UNITS[0]);
    }
    let mut div = STEP;
    for (idx, &unit) in UNITS[1..].iter().enumerate() {
        let is_last = idx + 2 == UNITS.len();
        if n < 1000 * div || is_last {
            let h = (n as u128 * 100) / (div as u128);
            let num = if h >= 10000 {
                format!("{}", h / 100)
            } else if h >= 1000 {
                format!("{}.{}", h / 100, (h % 100) / 10)
            } else {
                format!("{}.{:02}", h / 100, h % 100)
            };
            return format!("{num} {unit}");
        }
        div = div.saturating_mul(STEP);
    }
    format!("{n} bytes")
}

/// Format Unix epoch timestamp in local time as `MM/DD/YYYY HH:MM` (matching `nfua_common.fmt.datetime`).
pub fn fmt_datetime(epoch: Option<f64>, created: Option<&str>) -> String {
    if let Some(t) = epoch {
        if t.is_finite() && t > 0.0 {
            let secs = t as libc::time_t;
            let mut tm: libc::tm = unsafe { std::mem::zeroed() };
            let ptr = unsafe { libc::localtime_r(&secs, &mut tm) };
            if !ptr.is_null() {
                return format!(
                    "{:02}/{:02}/{:04} {:02}:{:02}",
                    tm.tm_mon + 1,
                    tm.tm_mday,
                    tm.tm_year + 1900,
                    tm.tm_hour,
                    tm.tm_min
                );
            }
        }
    }
    created.unwrap_or("").replace('T', " ")
}

/// Short CLI date/time (`YYYY-MM-DD HH:MM`), matching `cli.py:when()`.
pub fn fmt_cli_when(created: Option<&str>) -> String {
    let s = created.unwrap_or("").replace('T', " ");
    s.chars().take(16).collect()
}

/// Local timezone abbreviation (e.g. `EET`, `UTC`, or `local time`).
pub fn local_tz_name() -> String {
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ptr = unsafe { libc::localtime_r(&now, &mut tm) };
    if !ptr.is_null() && !tm.tm_zone.is_null() {
        let s = unsafe { std::ffi::CStr::from_ptr(tm.tm_zone) }
            .to_string_lossy()
            .trim()
            .to_string();
        if !s.is_empty() {
            return s;
        }
    }
    "local time".to_string()
}

/// Generate a random 32-hex-character request token.
pub fn new_token() -> String {
    let mut buf = [0u8; 16];
    let mut ok = false;
    if let Ok(mut f) = fs::File::open("/dev/urandom") {
        use std::io::Read;
        if f.read_exact(&mut buf).is_ok() {
            ok = true;
        }
    }
    if !ok {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id() as u128;
        let mix = now ^ (pid << 64) ^ 0x517c_c1b7_2722_0a95;
        buf.copy_from_slice(&mix.to_le_bytes());
    }
    let mut out = String::with_capacity(32);
    for b in buf {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_id_validation() {
        assert!(check_id("20260921-181300").is_ok());
        assert!(check_id("20260921-181300-1").is_ok());
        assert!(check_id("20260921-181300-123").is_ok());
        assert!(check_id("20260921-181300-1234").is_err());
        assert!(check_id("../etc/passwd").is_err());
        assert!(check_id("").is_err());
    }

    #[test]
    fn test_clean_description() {
        assert_eq!(clean_description("  Before\n\tupdate  ").unwrap(), "Before update");
        assert!(clean_description("   \x00\x1f  ").is_err());
        let long = "a".repeat(200);
        assert_eq!(clean_description(&long).unwrap().len(), DESC_MAX);
    }

    #[test]
    fn test_fmt_size_matches_nfua_common() {
        assert_eq!(fmt_size(None, "not measured yet"), "not measured yet");
        assert_eq!(fmt_size(Some(0), ""), "0 bytes");
        assert_eq!(fmt_size(Some(307_200), ""), "300 KB");
        assert_eq!(fmt_size(Some(15 * GB), ""), "15.0 GB");
        assert_eq!(fmt_size(Some(1_213_486_160), ""), "1.13 GB");
    }
}
