//! Systemd user timer / drop-in management and next-run calculation mirroring `nfua_backup.schedule`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use nfua_common_rs::{config, i18n, paths};

use crate::conditions::which;
use crate::fmt_util::{now_unix, LocalTm};
use crate::safety;
use crate::settings::{BackupSettings, APP, DAYS, DAY_NAMES, DISPLAY_NAME};

const STATIC_UNIT_DIRS: &[&str] = &["/usr/lib/systemd/user", "/lib/systemd/user"];

pub fn unit_dir() -> PathBuf {
    paths::xdg_base(paths::XdgKind::Config)
        .join("systemd")
        .join("user")
}

pub fn unit_paths() -> (PathBuf, PathBuf) {
    let d = unit_dir();
    (
        d.join(format!("{APP}.service")),
        d.join(format!("{APP}.timer")),
    )
}

pub fn dropin_dir() -> PathBuf {
    unit_dir().join(format!("{APP}.timer.d"))
}

pub fn dropin_path() -> PathBuf {
    dropin_dir().join("schedule.conf")
}

pub fn on_calendar(s: &BackupSettings) -> Option<String> {
    let (hh, mm) = s.schedule_time.split_once(':').unwrap_or(("19", "00"));
    match s.schedule.as_str() {
        "hourly" => Some(format!("*-*-* *:{mm}:00")),
        "daily" => Some(format!("*-*-* {hh}:{mm}:00")),
        "weekly" => {
            let mut chars = s.schedule_day.chars();
            let day = match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => "Mon".to_string(),
            };
            Some(format!("{day} *-*-* {hh}:{mm}:00"))
        }
        _ => None,
    }
}

fn command_argv() -> Vec<String> {
    paths::self_exec_argv(APP)
}

fn unit_texts(exec_argv: &[String]) -> (String, String) {
    let cmd = exec_argv
        .iter()
        .map(|a| {
            if a.contains(' ') {
                format!("\"{a}\"")
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let service = format!(
        "[Unit]\n\
         Description={DISPLAY_NAME}: scheduled backup\n\n\
         [Service]\n\
         Type=oneshot\n\
         ExecStart={cmd}\n\
         Nice=10\n\
         IOSchedulingClass=best-effort\n\
         IOSchedulingPriority=7\n\
         TimeoutStartSec=infinity\n"
    );
    let timer = format!(
        "[Unit]\n\
         Description={DISPLAY_NAME}: when to back up\n\n\
         [Timer]\n\
         OnCalendar=daily\n\
         Persistent=true\n\
         RandomizedDelaySec=60\n\n\
         [Install]\n\
         WantedBy=timers.target\n"
    );
    (service, timer)
}

pub fn user_texts() -> (String, String) {
    let mut argv = command_argv();
    argv.push("--scheduled".to_string());
    unit_texts(&argv)
}

pub fn dropin_text(s: &BackupSettings) -> Option<String> {
    let cal = on_calendar(s)?;
    Some(format!("[Timer]\nOnCalendar=\nOnCalendar={cal}\n"))
}

fn has_static_units() -> bool {
    if let Ok(over) = env::var("NFUA_BACKUP_STATIC_UNIT_DIRS") {
        let dirs: Vec<PathBuf> = env::split_paths(&over)
            .filter(|p| !p.as_os_str().is_empty())
            .collect();
        return dirs.iter().any(|d| {
            d.join(format!("{APP}.service")).is_file() && d.join(format!("{APP}.timer")).is_file()
        });
    }
    if env::var_os("NFUA_BACKUP_SYSTEMCTL").is_some_and(|v| !v.is_empty()) || safety::in_harness() {
        return true;
    }
    STATIC_UNIT_DIRS.iter().any(|d| {
        let p = Path::new(d);
        p.join(format!("{APP}.service")).is_file() && p.join(format!("{APP}.timer")).is_file()
    })
}

fn systemctl_bin() -> Option<PathBuf> {
    if let Some(v) = env::var_os("NFUA_BACKUP_SYSTEMCTL").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(v));
    }
    if safety::in_harness() {
        return None;
    }
    which("systemctl")
}

fn ctl(args: &[&str]) -> Option<String> {
    let Some(sc) = systemctl_bin() else {
        return Some("systemctl is not available here".to_string());
    };
    match Command::new(sc).arg("--user").args(args).output() {
        Ok(out) if out.status.success() => None,
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Some(if err.is_empty() {
                format!(
                    "systemctl failed ({})",
                    out.status.code().unwrap_or(-1)
                )
            } else {
                err
            })
        }
        Err(e) => Some(e.to_string()),
    }
}

fn remove_legacy_units() -> Result<bool, String> {
    let (svc, tmr) = unit_paths();
    let mut removed = false;
    for p in [&svc, &tmr] {
        if fs::symlink_metadata(p).is_ok() {
            safety::check_write(p)?;
            let _ = fs::remove_file(p);
            removed = true;
        }
    }
    Ok(removed)
}

fn rmdir_if_empty(d: &Path) {
    if let Ok(mut rd) = fs::read_dir(d) {
        if rd.next().is_none() {
            let _ = fs::remove_dir(d);
        }
    }
}

/// Migrate legacy user units to drop-in if present.
pub fn migrate_legacy(s: &BackupSettings) -> Result<bool, String> {
    if safety::gate().is_some() {
        return Ok(false);
    }
    let (svc, tmr) = unit_paths();
    if fs::symlink_metadata(&svc).is_err() && fs::symlink_metadata(&tmr).is_err() {
        return Ok(false);
    }
    let enabled = s.schedule != "off";
    if enabled && !has_static_units() {
        return Ok(false);
    }
    safety::require()?;
    let conf = dropin_path();
    let timer_unit = format!("{APP}.timer");
    if enabled {
        let text = dropin_text(s).ok_or_else(|| format!("invalid schedule: {:?}", s.schedule))?;
        safety::check_write(&conf)?;
        fs::create_dir_all(dropin_dir()).map_err(|e| e.to_string())?;
        config::atomic_write_text(&conf, &text).map_err(|e| e.to_string())?;
        let _ = ctl(&["disable", &timer_unit]);
        let _ = remove_legacy_units()?;
        let _ = ctl(&["daemon-reload"]);
        let _ = ctl(&["enable", "--now", &timer_unit]);
    } else {
        let _ = ctl(&["disable", "--now", &timer_unit]);
        let _ = remove_legacy_units()?;
        if fs::symlink_metadata(&conf).is_ok() {
            safety::check_write(&conf)?;
            let _ = fs::remove_file(&conf);
        }
        rmdir_if_empty(&dropin_dir());
        let _ = ctl(&["daemon-reload"]);
    }
    Ok(true)
}

/// Make the systemd user timer + drop-in match `s`. Returns `Ok(None)` or `Ok(Some(err_text))`.
pub fn sync(s: &BackupSettings) -> Result<Option<String>, String> {
    safety::require()?;
    let (svc, tmr) = unit_paths();
    let conf = dropin_path();
    let has_legacy = fs::symlink_metadata(&svc).is_ok() || fs::symlink_metadata(&tmr).is_ok();
    let timer_unit = format!("{APP}.timer");
    if s.schedule == "off" {
        if fs::symlink_metadata(&conf).is_err() && !has_legacy {
            return Ok(None);
        }
        let err = ctl(&["disable", "--now", &timer_unit]);
        let _ = remove_legacy_units()?;
        if fs::symlink_metadata(&conf).is_ok() {
            safety::check_write(&conf)?;
            let _ = fs::remove_file(&conf);
        }
        rmdir_if_empty(&dropin_dir());
        let reload_err = ctl(&["daemon-reload"]);
        if reload_err.is_some() {
            return Ok(reload_err);
        }
        if let Some(ref e) = err {
            if !e.contains("not loaded") && !e.contains("does not exist") {
                return Ok(err);
            }
        }
        return Ok(None);
    }
    let text = dropin_text(s).ok_or_else(|| format!("invalid schedule: {:?}", s.schedule))?;
    safety::check_write(&conf)?;
    fs::create_dir_all(dropin_dir()).map_err(|e| e.to_string())?;
    config::atomic_write_text(&conf, &text).map_err(|e| e.to_string())?;
    if has_static_units() {
        if has_legacy {
            let _ = ctl(&["disable", &timer_unit]);
            let _ = remove_legacy_units()?;
        }
    } else {
        let (service, timer) = user_texts();
        safety::check_write(&svc)?;
        safety::check_write(&tmr)?;
        fs::create_dir_all(unit_dir()).map_err(|e| e.to_string())?;
        config::atomic_write_text(&svc, &service).map_err(|e| e.to_string())?;
        config::atomic_write_text(&tmr, &timer).map_err(|e| e.to_string())?;
    }
    if let Some(e) = ctl(&["daemon-reload"]) {
        return Ok(Some(e));
    }
    Ok(ctl(&["enable", "--now", &timer_unit]))
}

pub fn installed() -> bool {
    dropin_path().exists() || unit_paths().1.exists()
}

/// Compute the next scheduled run as Unix epoch seconds, or `None` when off.
pub fn next_run(s: &BackupSettings, now_opt: Option<f64>) -> Option<f64> {
    if s.schedule == "off" {
        return None;
    }
    let now = now_opt.unwrap_or_else(now_unix);
    let now_i = now.floor() as i64;
    let tm = LocalTm::from_unix(now_i);
    let (hh_s, mm_s) = s.schedule_time.split_once(':').unwrap_or(("19", "00"));
    let hh: u32 = hh_s.parse().unwrap_or(19);
    let mm: u32 = mm_s.parse().unwrap_or(0);
    match s.schedule.as_str() {
        "hourly" => {
            let cand = LocalTm::to_unix(tm.year, tm.month, tm.day, tm.hour, mm, 0)?;
            let next = if (cand as f64) > now { cand } else { cand + 3600 };
            Some(next as f64)
        }
        "daily" => {
            let cand = LocalTm::to_unix(tm.year, tm.month, tm.day, hh, mm, 0)?;
            let next = if (cand as f64) > now {
                cand
            } else {
                cand + 86_400
            };
            Some(next as f64)
        }
        "weekly" => {
            let want = DAYS
                .iter()
                .position(|&d| d == s.schedule_day.as_str())
                .unwrap_or(0) as i64;
            let cur_wday = tm.weekday_mon0() as i64;
            let ahead = (want - cur_wday).rem_euclid(7);
            let base = LocalTm::to_unix(tm.year, tm.month, tm.day, hh, mm, 0)?;
            let cand = base + ahead * 86_400;
            let next = if (cand as f64) > now {
                cand
            } else {
                cand + 7 * 86_400
            };
            Some(next as f64)
        }
        _ => None,
    }
}

pub fn describe(s: &BackupSettings) -> String {
    match s.schedule.as_str() {
        "off" => "Off: back up only when you choose Back up now".to_string(),
        "hourly" => {
            let mm = s.schedule_time.split_once(':').map(|(_, m)| m).unwrap_or("00");
            format!("Every hour (at minute {mm})")
        }
        "daily" => format!("Every day at {}", s.schedule_time),
        "weekly" => {
            let idx = DAYS
                .iter()
                .position(|&d| d == s.schedule_day.as_str())
                .unwrap_or(0);
            format!("Every {} at {}", DAY_NAMES[idx], s.schedule_time)
        }
        _ => "Off: back up only when you choose Back up now".to_string(),
    }
}

/// Localized schedule summary for the GUI. Keeps [`describe`] canonical for CLI/JSON/tests.
pub fn describe_display(s: &BackupSettings) -> String {
    if i18n::current_locale() == "en" {
        return describe(s);
    }
    match s.schedule.as_str() {
        "off" => i18n::tr("Off: back up only when you choose Back up now").to_string(),
        "hourly" => {
            let mm = s.schedule_time.split_once(':').map(|(_, m)| m).unwrap_or("00");
            format!("{} (:{mm})", i18n::tr("Every hour"))
        }
        "daily" => format!("{} · {}", i18n::tr("Daily"), s.schedule_time),
        "weekly" => {
            let idx = DAYS
                .iter()
                .position(|&d| d == s.schedule_day.as_str())
                .unwrap_or(0);
            format!(
                "{} ({}) · {}",
                i18n::tr("Weekly"),
                i18n::tr(DAY_NAMES[idx]),
                s.schedule_time
            )
        }
        _ => i18n::tr("Off: back up only when you choose Back up now").to_string(),
    }
}
