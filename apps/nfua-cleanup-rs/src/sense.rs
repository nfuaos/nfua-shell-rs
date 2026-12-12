//! Storage Sense (opt-in automatic Recycle Bin cleanup >30 days + low-space notice).
//!
//! Direct 1:1 port of `nfua_cleanup/sense.py`:
//! - Off by default (`storage_sense = false`).
//! - Persisted atomically in `$XDG_CONFIG_HOME/nfua/cleanup/settings.json`.
//! - All deletions go through `guard::Fence`.
//! - Agent sessions (`gate::refusal`) always dry-run/plan and refuse setting changes.

use std::collections::HashMap;
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::gate;
use crate::guard;
use crate::model::{Ctx, DAY};

pub const TIMER_UNIT: &str = "nfua-cleanup-sense";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SenseSettings {
    pub storage_sense: bool,
    pub trash_days: i64,
    pub low_space_percent: i64,
}

impl Default for SenseSettings {
    fn default() -> Self {
        Self {
            storage_sense: false,
            trash_days: 30,
            low_space_percent: 10,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimerStatus {
    pub unit: String,
    pub installed: bool,
    pub enabled: bool,
    pub active: bool,
    pub simulated: bool,
}

pub fn keys_json() -> Value {
    json!({
        "storage_sense": {
            "type": "bool",
            "default": false,
            "allowed": [true, false],
            "about": "automatically empty Recycle Bin items older than 30 days and notify on low disk space",
        },
        "trash_days": {
            "type": "int",
            "default": 30,
            "min": 1,
            "max": 365,
            "about": "age in days before Recycle Bin items are automatically removed",
        },
        "low_space_percent": {
            "type": "int",
            "default": 10,
            "min": 1,
            "max": 50,
            "about": "notify in Action Center when free space on / drops below this percent",
        }
    })
}

pub fn settings_path(ctx: &Ctx) -> String {
    format!("{}/nfua/cleanup/settings.json", ctx.config_home())
}

pub fn parse_bool_val(key: &str, raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(format!("{key}: expected true or false")),
    }
}

pub fn parse_int_val(key: &str, raw: &str, min: i64, max: i64) -> Result<i64, String> {
    let s = raw.trim();
    if matches!(s.to_ascii_lowercase().as_str(), "true" | "false") {
        return Err(format!("{key}: expected an integer"));
    }
    let n: i64 = s
        .parse()
        .map_err(|_| format!("{key}: expected an integer"))?;
    if !(min..=max).contains(&n) {
        return Err(format!("{key}: must be {min}..{max}"));
    }
    Ok(n)
}

pub fn load_settings(ctx: &Ctx) -> SenseSettings {
    let mut out = SenseSettings::default();
    let Ok(text) = fs::read_to_string(settings_path(ctx)) else {
        return out;
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) else {
        return out;
    };
    if let Some(v) = map.get("storage_sense") {
        if let Some(b) = v.as_bool() {
            out.storage_sense = b;
        } else if let Some(s) = v.as_str() {
            if let Ok(b) = parse_bool_val("storage_sense", s) {
                out.storage_sense = b;
            }
        }
    }
    if let Some(v) = map.get("trash_days") {
        if let Some(n) = v.as_i64() {
            if (1..=365).contains(&n) {
                out.trash_days = n;
            }
        } else if let Some(s) = v.as_str() {
            if let Ok(n) = parse_int_val("trash_days", s, 1, 365) {
                out.trash_days = n;
            }
        }
    }
    if let Some(v) = map.get("low_space_percent") {
        if let Some(n) = v.as_i64() {
            if (1..=50).contains(&n) {
                out.low_space_percent = n;
            }
        } else if let Some(s) = v.as_str() {
            if let Ok(n) = parse_int_val("low_space_percent", s, 1, 50) {
                out.low_space_percent = n;
            }
        }
    }
    out
}

fn write_json_atomic(path: &str, data: &SenseSettings) -> Result<(), String> {
    let p = Path::new(path);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    let tmp = format!("{path}.tmp.{}", std::process::id());
    let mut txt = serde_json::to_string_pretty(data).map_err(|e| e.to_string())?;
    txt.push('\n');
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .map_err(|e| e.to_string())?;
        f.write_all(txt.as_bytes()).map_err(|e| e.to_string())?;
        f.flush().map_err(|e| e.to_string())?;
        let _ = f.sync_all();
    }
    fs::rename(&tmp, path).map_err(|e| e.to_string())
}

fn in_harness(env: &HashMap<String, String>) -> bool {
    [
        "NFUA_HARNESS",
        "NFUA_HIDDEN_DISPLAY",
        "NFUA_COMMON_RESTART_TEST",
        "NFUA_TEST_NO_ROOT",
    ]
    .iter()
    .any(|k| env.get(*k).map(|v| !v.is_empty()).unwrap_or(false))
}

pub fn unit_dir(ctx: &Ctx) -> String {
    format!("{}/systemd/user", ctx.config_home())
}

pub fn timer_paths(ctx: &Ctx) -> (String, String) {
    let d = unit_dir(ctx);
    (
        format!("{d}/{TIMER_UNIT}.service"),
        format!("{d}/{TIMER_UNIT}.timer"),
    )
}

/// Quote one argument for a systemd `ExecStart=` line.
///
/// Escapes `%` specifiers (`%%`) and `$` variable expansion (`$$`) always, and
/// double-quotes the word (with C-style escapes) whenever it holds whitespace,
/// quotes, backslashes or `;`, so an unusual install path can never split into
/// extra arguments, expand a variable or start a second command line.
pub(crate) fn exec_quote(a: &str) -> String {
    let base = a.replace('%', "%%").replace('$', "$$");
    let needs_quotes = base.is_empty()
        || base
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | ';'));
    if !needs_quotes {
        return base;
    }
    let mut out = String::with_capacity(base.len() + 2);
    out.push('"');
    for c in base.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn unit_texts() -> (String, String) {
    let argv = nfua_common_rs::paths::self_exec_argv("nfua-cleanup");
    let exe_part = argv.iter().map(|a| exec_quote(a)).collect::<Vec<_>>().join(" ");
    let cmd = format!("{exe_part} --storage-sense");
    let service = format!(
        "[Unit]\n\
         Description=Disk Cleanup: Storage Sense automatic Recycle Bin cleanup\n\n\
         [Service]\n\
         Type=oneshot\n\
         ExecStart={cmd}\n\
         Nice=10\n\
         IOSchedulingClass=best-effort\n\
         IOSchedulingPriority=7\n"
    );
    let timer = "[Unit]\n\
        Description=Disk Cleanup: daily Storage Sense schedule\n\n\
        [Timer]\n\
        OnCalendar=daily\n\
        Persistent=true\n\
        RandomizedDelaySec=1h\n\n\
        [Install]\n\
        WantedBy=timers.target\n"
        .to_string();
    (service, timer)
}

fn systemctl_bin(ctx: &Ctx) -> Option<String> {
    if let Some(v) = ctx.env.get("NFUA_CLEANUP_SYSTEMCTL").filter(|s| !s.is_empty()) {
        return Some(v.clone());
    }
    if in_harness(&ctx.env) {
        return None;
    }
    let path_var = ctx.env.get("PATH").map(String::as_str).unwrap_or("/usr/bin:/bin");
    for dir in path_var.split(':') {
        let cand = Path::new(dir).join("systemctl");
        if cand.is_file() {
            return Some(cand.to_string_lossy().into_owned());
        }
    }
    None
}

fn ctl(ctx: &Ctx, args: &[&str]) -> (Option<bool>, String) {
    let Some(sc) = systemctl_bin(ctx) else {
        return if in_harness(&ctx.env) {
            (None, String::new())
        } else {
            (Some(false), "systemctl is not available".to_string())
        };
    };
    let mut argv = vec![sc, "--user".to_string()];
    for a in args {
        argv.push((*a).to_string());
    }
    let (rc, out, err) = ctx.run_owned(&argv, 30);
    if rc == 0 {
        (Some(true), out.trim().to_string())
    } else {
        let msg = if !err.trim().is_empty() {
            err.trim().to_string()
        } else if !out.trim().is_empty() {
            out.trim().to_string()
        } else {
            format!("systemctl failed ({rc})")
        };
        (Some(false), msg)
    }
}

pub fn sync_timer(ctx: &Ctx, enabled: bool) -> Result<Option<String>, String> {
    if let Some(why) = gate::refusal(Some(&ctx.env)) {
        return Err(why.to_string());
    }
    let d = unit_dir(ctx);
    let home = ctx.home.as_deref().unwrap_or("");
    if home.is_empty() || !guard::inside(&d, home) || d == home {
        return Err(format!("outside user config home: {d}"));
    }
    let (svc, tmr) = timer_paths(ctx);
    let unit_name = format!("{TIMER_UNIT}.timer");
    if enabled {
        fs::create_dir_all(&d).map_err(|e| e.to_string())?;
        if guard::has_link(&d) {
            return Err(format!("symlink in systemd user dir: {d}"));
        }
        let (svc_txt, tmr_txt) = unit_texts();
        for (p, text) in [(&svc, &svc_txt), (&tmr, &tmr_txt)] {
            if fs::symlink_metadata(p).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
                return Err(format!("refusing symlink unit path: {p}"));
            }
            let tmp = format!("{p}.tmp.{}", std::process::id());
            fs::write(&tmp, text).map_err(|e| e.to_string())?;
            fs::rename(&tmp, p).map_err(|e| e.to_string())?;
        }
        let (ok, msg) = ctl(ctx, &["daemon-reload"]);
        if ok == Some(false) {
            return Ok(Some(msg));
        }
        let (ok, msg) = ctl(ctx, &["enable", "--now", &unit_name]);
        if ok == Some(false) {
            return Ok(Some(msg));
        }
        return Ok(None);
    }

    if fs::symlink_metadata(&tmr).is_err() && fs::symlink_metadata(&svc).is_err() {
        return Ok(None);
    }
    if guard::has_link(&d) {
        return Err(format!("symlink in systemd user dir: {d}"));
    }
    let (ok, msg) = ctl(ctx, &["disable", "--now", &unit_name]);
    for p in [&tmr, &svc] {
        if fs::symlink_metadata(p).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
            return Err(format!("refusing symlink unit path: {p}"));
        }
        if Path::new(p).exists() {
            let _ = fs::remove_file(p);
        }
    }
    let (ok2, msg2) = ctl(ctx, &["daemon-reload"]);
    if ok2 == Some(false) {
        return Ok(Some(msg2));
    }
    if ok == Some(false)
        && !msg.contains("not loaded")
        && !msg.contains("does not exist")
        && !msg.contains("No such file")
    {
        return Ok(Some(msg));
    }
    Ok(None)
}

pub fn timer_status(ctx: &Ctx) -> TimerStatus {
    let unit = format!("{TIMER_UNIT}.timer");
    let (svc, tmr) = timer_paths(ctx);
    let is_real_file = |p: &str| {
        fs::symlink_metadata(p)
            .map(|m| m.is_file() && !m.file_type().is_symlink())
            .unwrap_or(false)
    };
    let installed = is_real_file(&svc) && is_real_file(&tmr);
    if !installed {
        return TimerStatus {
            unit,
            installed: false,
            enabled: false,
            active: false,
            simulated: false,
        };
    }
    if systemctl_bin(ctx).is_none() {
        return TimerStatus {
            unit,
            installed: true,
            enabled: true,
            active: true,
            simulated: true,
        };
    }
    let (ok_en, out_en) = ctl(ctx, &["is-enabled", &unit]);
    let (ok_ac, out_ac) = ctl(ctx, &["is-active", &unit]);
    let enabled = ok_en == Some(true)
        && matches!(
            out_en.trim(),
            "enabled" | "enabled-runtime" | "static"
        );
    let active = ok_ac == Some(true) && out_ac.trim() == "active";
    TimerStatus {
        unit,
        installed: true,
        enabled,
        active,
        simulated: false,
    }
}

pub fn save_setting(ctx: &Ctx, key: &str, raw_val: &str) -> Result<(SenseSettings, Value), String> {
    if let Some(why) = gate::refusal(Some(&ctx.env)) {
        return Err(why.to_string());
    }
    let prev = load_settings(ctx);
    let mut cur = prev.clone();
    let val_json = match key {
        "storage_sense" => {
            let b = parse_bool_val(key, raw_val)?;
            cur.storage_sense = b;
            json!(b)
        }
        "trash_days" => {
            let n = parse_int_val(key, raw_val, 1, 365)?;
            cur.trash_days = n;
            json!(n)
        }
        "low_space_percent" => {
            let n = parse_int_val(key, raw_val, 1, 50)?;
            cur.low_space_percent = n;
            json!(n)
        }
        _ => return Err(format!("unknown setting {key:?}")),
    };
    let path = settings_path(ctx);
    write_json_atomic(&path, &cur)?;
    if key == "storage_sense" {
        if let Some(err) = sync_timer(ctx, cur.storage_sense)? {
            let _ = write_json_atomic(&path, &prev);
            return Err(err);
        }
    }
    Ok((cur, val_json))
}

pub fn trash_root(ctx: &Ctx) -> String {
    format!("{}/Trash", ctx.data_home())
}

/// Parse ISO local datetime `YYYY-MM-DDTHH:MM:SS` to Unix epoch seconds using `libc::mktime`.
fn parse_trash_deletion_time(info_path: &str) -> Option<f64> {
    let text = fs::read_to_string(info_path).ok()?;
    let mut in_section = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            in_section = line == "[Trash Info]";
            continue;
        }
        if in_section {
            if let Some(val) = line.strip_prefix("DeletionDate=") {
                let v = val.trim();
                let (date_part, time_part) = v.split_once('T')?;
                let d: Vec<&str> = date_part.split('-').collect();
                let time_clean = time_part
                    .split(&['Z', '+', '-', '.'][..])
                    .next()
                    .unwrap_or(time_part);
                let t: Vec<&str> = time_clean.split(':').collect();
                if d.len() != 3 || t.len() < 3 {
                    return None;
                }
                let year: i32 = d[0].parse().ok()?;
                let mon: i32 = d[1].parse().ok()?;
                let mday: i32 = d[2].parse().ok()?;
                let hour: i32 = t[0].parse().ok()?;
                let min: i32 = t[1].parse().ok()?;
                let sec: i32 = t[2].parse().ok()?;
                let mut tm: libc::tm = unsafe { std::mem::zeroed() };
                tm.tm_year = year - 1900;
                tm.tm_mon = mon - 1;
                tm.tm_mday = mday;
                tm.tm_hour = hour;
                tm.tm_min = min;
                tm.tm_sec = sec;
                tm.tm_isdst = -1;
                let epoch = unsafe { libc::mktime(&mut tm) };
                if epoch == -1 {
                    return None;
                }
                return Some(epoch as f64);
            }
        }
    }
    None
}

fn entry_size(entry_path: &str, trash_dev: u64, mountpoints: &std::collections::HashSet<String>) -> Option<u64> {
    if mountpoints.contains(entry_path) {
        return None;
    }
    let md = fs::symlink_metadata(entry_path).ok()?;
    if md.dev() != trash_dev {
        return None;
    }
    let mut total = guard::allocated(&md);
    if !md.is_dir() {
        return Some(total);
    }
    for (top, dirs, files) in guard::walk_guarded(entry_path, Some(trash_dev), mountpoints) {
        for name in dirs.into_iter().chain(files) {
            let p = format!("{top}/{name}");
            if let Ok(cmd) = fs::symlink_metadata(&p) {
                if cmd.dev() == trash_dev && !cmd.is_dir() {
                    total += guard::allocated(&cmd);
                }
            }
        }
    }
    Some(total)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OldTrashItem {
    pub name: String,
    pub path: String,
    pub info: String,
    pub size: u64,
    pub age_days: f64,
}

pub fn scan_old_trash(ctx: &Ctx, days: i64) -> Vec<OldTrashItem> {
    if ctx.home.is_none() {
        return Vec::new();
    }
    let mountpoints = guard::mountpoints_from_proc(&ctx.proc, &ctx.root);
    let root = trash_root(ctx);
    let files_dir = format!("{root}/files");
    let info_dir = format!("{root}/info");
    if !Path::new(&files_dir).is_dir()
        || !Path::new(&info_dir).is_dir()
        || guard::has_link(&root)
        || guard::has_link(&files_dir)
        || guard::has_link(&info_dir)
    {
        return Vec::new();
    }
    let Ok(f_md) = fs::symlink_metadata(&files_dir) else {
        return Vec::new();
    };
    let Ok(i_md) = fs::symlink_metadata(&info_dir) else {
        return Vec::new();
    };
    let trash_dev = f_md.dev();
    if i_md.dev() != trash_dev {
        return Vec::new();
    }
    let cutoff = (days as f64) * DAY;
    let Ok(rd) = fs::read_dir(&files_dir) else {
        return Vec::new();
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    let now = ctx.now();
    let mut out = Vec::new();
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        let info_p = format!("{info_dir}/{name}.trashinfo");
        let Ok(ist) = fs::symlink_metadata(&info_p) else {
            continue;
        };
        if !ist.is_file() || ist.dev() != trash_dev {
            continue;
        }
        let Some(deleted_at) = parse_trash_deletion_time(&info_p) else {
            continue;
        };
        let age_s = now - deleted_at;
        if age_s < cutoff {
            continue;
        }
        let entry_path = entry.path().to_string_lossy().into_owned();
        let Some(size) = entry_size(&entry_path, trash_dev, &mountpoints) else {
            continue;
        };
        out.push(OldTrashItem {
            name,
            path: entry_path,
            info: info_p,
            size,
            age_days: ((age_s / DAY) * 10.0).round() / 10.0,
        });
    }
    out
}

pub fn check_low_space(ctx: &Ctx, threshold_pct: i64) -> Value {
    if ctx.env.get("NFUA_HARNESS").map(|v| !v.is_empty()).unwrap_or(false) {
        if let Some(raw) = ctx.env.get("NFUA_CLEANUP_TEST_ROOT_FREE_PCT") {
            if let Ok(pct) = raw.parse::<f64>() {
                let total: u64 = 100 * 1024 * 1024 * 1024;
                let avail = ((total as f64) * pct.clamp(0.0, 100.0) / 100.0) as u64;
                return json!({
                    "mount": "/",
                    "free_percent": (pct * 10.0).round() / 10.0,
                    "free_bytes": avail,
                    "total_bytes": total,
                    "threshold_percent": threshold_pct,
                    "low": pct < (threshold_pct as f64),
                });
            }
        }
    }
    let root = ctx.at("/");
    let (total, avail, pct) = CString::new(root.as_str())
        .ok()
        .and_then(|c| {
            let mut sv: libc::statvfs = unsafe { std::mem::zeroed() };
            let rc = unsafe { libc::statvfs(c.as_ptr(), &mut sv) };
            if rc == 0 {
                let t = sv.f_blocks.saturating_mul(sv.f_frsize);
                let a = sv.f_bavail.saturating_mul(sv.f_frsize);
                let p = if t > 0 {
                    (a as f64) * 100.0 / (t as f64)
                } else {
                    100.0
                };
                Some((t, a, p))
            } else {
                None
            }
        })
        .unwrap_or((0, 0, 100.0));
    json!({
        "mount": "/",
        "free_percent": (pct * 10.0).round() / 10.0,
        "free_bytes": avail,
        "total_bytes": total,
        "threshold_percent": threshold_pct,
        "low": total > 0 && pct < (threshold_pct as f64),
    })
}

pub fn run(ctx: &Ctx, mut dry_run: bool, force: bool) -> Value {
    let cfg = load_settings(ctx);
    let agent_why = gate::refusal(Some(&ctx.env));
    if agent_why.is_some() {
        dry_run = true;
    }
    if !cfg.storage_sense && !force && !dry_run {
        return json!({
            "ok": true,
            "enabled": false,
            "ran": false,
            "skipped": true,
            "dry_run": false,
            "read_only": agent_why.is_some(),
            "settings": cfg,
            "reason": "Storage Sense is disabled",
        });
    }
    let items = scan_old_trash(ctx, cfg.trash_days);
    let disk = check_low_space(ctx, cfg.low_space_percent);
    let planned_bytes: u64 = items.iter().map(|i| i.size).sum();
    let disk_low = disk.get("low").and_then(Value::as_bool).unwrap_or(false);
    if dry_run {
        return json!({
            "ok": true,
            "enabled": cfg.storage_sense,
            "ran": false,
            "dry_run": true,
            "read_only": agent_why.is_some(),
            "gate": agent_why,
            "settings": cfg,
            "planned_items": items.len(),
            "planned_bytes": planned_bytes,
            "items": items,
            "disk": disk,
            "would_notify": disk_low && (cfg.storage_sense || force),
        });
    }

    let mut freed = 0u64;
    let mut files_removed = 0u64;
    let mut items_removed = 0u64;
    let mut problems: Vec<String> = Vec::new();
    let root = trash_root(ctx);
    if !items.is_empty() && Path::new(&root).is_dir() {
        match ctx.fence(&[root], false) {
            Err(e) => problems.push(e.0),
            Ok(fence) => {
                for it in &items {
                    match fence.remove_tree(&it.path) {
                        Ok((fb, fc, probs)) => {
                            freed += fb;
                            files_removed += fc;
                            if probs.is_empty() {
                                items_removed += 1;
                                if !it.info.is_empty() {
                                    match fence.remove_file::<fn(&libc::stat) -> bool>(&it.info, None) {
                                        Ok(ib) => freed += ib,
                                        Err(e) => problems.push(format!("{}: {e}", it.info)),
                                    }
                                }
                            } else {
                                problems.extend(probs);
                            }
                        }
                        Err(e) => problems.push(format!("{}: {e}", it.path)),
                    }
                }
            }
        }
    }

    let mut notified = false;
    if disk_low {
        let pct = disk
            .get("free_percent")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let msg = format!("System drive (/) has {pct:.1}% free space remaining.");
        let (rc, _, _) = ctx.run(
            &[
                "notify-send",
                "-a",
                "Storage Sense",
                "-u",
                "normal",
                "-h",
                "string:x-canonical-private-synchronous:nfua-storage-sense",
                "Low disk space",
                &msg,
            ],
            5,
        );
        notified = rc == 0;
    }

    json!({
        "ok": problems.is_empty(),
        "enabled": cfg.storage_sense,
        "ran": true,
        "dry_run": false,
        "read_only": false,
        "settings": cfg,
        "freed": freed,
        "files": files_removed,
        "items_removed": items_removed,
        "problems": problems,
        "disk": disk,
        "notified": notified,
    })
}
