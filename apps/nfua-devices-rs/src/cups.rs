//! CUPS printing interface using standard CUPS commands (`lpstat`, `lpoptions`, `lpq`,
//! `lpinfo`, `lpadmin`, `lp`, `cancel`, `cupsenable`, `cupsdisable`) in the `C` locale.
//!
//! Stand-in support: `$NFUA_DEVICES_CUPS_BIN` points to a directory of stand-in executables.
//! Inside a test harness without `$NFUA_DEVICES_CUPS_BIN`, real print commands are refused.
//! All `lpoptions` mutations are serialized through `LPOPTIONS_LOCK`.

use crate::dbus_ops;
use crate::gate;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const ENV_CUPS_BIN: &str = "NFUA_DEVICES_CUPS_BIN";
pub const TEST_PAGE: &str = "/usr/share/cups/data/testprint";
pub const ON_UNITS: &[&str] = &["cups.socket", "cups.path", "cups-browsed.service"];
pub const ALL_UNITS: &[&str] = &[
    "cups-browsed.service",
    "cups.path",
    "cups.socket",
    "cups.service",
];

/// Serializes `lpoptions` writes because `lpoptions` rewrites the user's entire `~/.cups/lpoptions`.
pub static LPOPTIONS_LOCK: Mutex<()> = Mutex::new(());

pub fn service_text(state: &str) -> &'static str {
    match state {
        "on" => "Printing is on",
        "off" => "Printing is off",
        "missing" => "The print service (CUPS) is not installed",
        _ => "The print service cannot be read",
    }
}

pub fn state_text(code: i32) -> &'static str {
    match code {
        3 => "Ready",
        4 => "Printing",
        5 => "Paused",
        _ => "Ready",
    }
}

pub fn bin_dir() -> Option<PathBuf> {
    env::var_os(ENV_CUPS_BIN)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub fn is_system_bin_dir(dir: &Path) -> bool {
    let check = |p: &Path| {
        p == Path::new("/")
            || p.starts_with("/usr")
            || p.starts_with("/bin")
            || p.starts_with("/sbin")
            || p.starts_with("/lib")
    };
    if check(dir) {
        return true;
    }
    match std::fs::canonicalize(dir) {
        Ok(canon) => check(&canon),
        Err(_) => true,
    }
}

pub fn is_fake() -> bool {
    if !gate::in_harness() {
        return false;
    }
    let Some(d) = bin_dir() else {
        return false;
    };
    d.is_dir() && !is_system_bin_dir(&d)
}

fn is_executable(p: &Path) -> bool {
    std::fs::metadata(p)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

fn which_cmd(name: &str) -> Option<PathBuf> {
    if let Ok(path_var) = env::var("PATH") {
        for dir in path_var.split(':') {
            if dir.is_empty() {
                continue;
            }
            let cand = Path::new(dir).join(name);
            if is_executable(&cand) {
                return Some(cand);
            }
        }
    }
    let sbin = Path::new("/usr/sbin").join(name);
    if is_executable(&sbin) {
        return Some(sbin);
    }
    None
}

pub fn resolve_cmd(name: &str) -> Result<PathBuf, String> {
    if let Some(d) = bin_dir() {
        if !gate::in_harness() {
            return Err(
                "stand-in CUPS directory ($NFUA_DEVICES_CUPS_BIN) is only allowed inside a test harness"
                    .to_string(),
            );
        }
        if is_system_bin_dir(&d) {
            return Err(
                "stand-in CUPS directory ($NFUA_DEVICES_CUPS_BIN) cannot point to a system directory"
                    .to_string(),
            );
        }
        let p = d.join(name);
        if !is_executable(&p) {
            return Err(format!("no stand-in {name}"));
        }
        return Ok(p);
    }
    if gate::in_harness() {
        return Err("inside a test harness the real print commands are never run".to_string());
    }
    which_cmd(name).ok_or_else(|| format!("{name} is not installed"))
}

pub fn run_cmd(name: &str, args: &[&str]) -> Result<(i32, String), String> {
    let exe = resolve_cmd(name)?;
    let out = Command::new(&exe)
        .args(args)
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .output()
        .map_err(|e| e.to_string())?;
    let rc = out.status.code().unwrap_or(127);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let combined = if stderr.trim().is_empty() {
        stdout.trim().to_string()
    } else if stdout.trim().is_empty() {
        stderr.trim().to_string()
    } else {
        format!("{}\n{}", stdout.trim(), stderr.trim())
    };
    Ok((rc, combined))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrintJob {
    pub id: String,
    pub queue: String,
    pub number: i64,
    pub user: String,
    pub size: u64,
    pub date: String,
    pub held: bool,
    pub alerts: String,
    pub title: String,
    pub printing: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrinterQueue {
    pub name: String,
    pub info: String,
    pub location: String,
    pub model: String,
    pub uri: String,
    pub state: i32,
    pub status: String,
    pub reasons: Vec<String>,
    pub accepting: bool,
    pub shared: bool,
    pub default: bool,
    pub jobs: Vec<PrintJob>,
    pub pdf: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnitState {
    pub file: String,
    pub active: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrintingState {
    pub service: String,
    pub text: String,
    pub why: String,
    pub default: Option<String>,
    pub printers: Vec<PrinterQueue>,
    pub units: HashMap<String, UnitState>,
    pub enabled: Option<bool>,
    pub fake: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriverOption {
    pub key: String,
    pub label: String,
    pub choices: Vec<String>,
    pub current: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredPrinter {
    pub uri: String,
    pub info: String,
    pub make: String,
    pub scheme: String,
    pub class: String,
}

/// Shell-like token splitting matching Python `shlex.split` for `lpoptions -p NAME`.
pub fn parse_options(text: &str) -> HashMap<String, String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escape = false;
    let mut has_token = false;

    for ch in text.chars() {
        if escape {
            cur.push(ch);
            escape = false;
            has_token = true;
            continue;
        }
        if ch == '\\' && !in_single {
            escape = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            has_token = true;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            has_token = true;
            continue;
        }
        if ch.is_whitespace() && !in_single && !in_double {
            if has_token {
                parts.push(std::mem::take(&mut cur));
                has_token = false;
            }
            continue;
        }
        cur.push(ch);
        has_token = true;
    }
    if has_token {
        parts.push(cur);
    }

    let mut out = HashMap::new();
    for p in parts {
        if let Some((k, v)) = p.split_once('=') {
            out.insert(k.to_string(), v.to_string());
        } else {
            out.insert(p, String::new());
        }
    }
    out
}

/// Parse `lpstat -l -o` output into jobs.
pub fn parse_jobs(text: &str) -> Vec<PrintJob> {
    let mut jobs: Vec<PrintJob> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Alerts:") {
            if let Some(last) = jobs.last_mut() {
                let a = rest.trim().to_string();
                last.held = a.contains("job-hold-until-specified") || a.contains("job-held");
                last.alerts = a;
            }
            continue;
        }
        if line.starts_with(char::is_whitespace) || line.is_empty() {
            continue;
        }
        // Format: QUEUE-NUM USER SIZE DATE...
        let mut iter = line.split_whitespace();
        let Some(job_id) = iter.next() else { continue };
        let Some(user) = iter.next() else { continue };
        let Some(size_s) = iter.next() else { continue };
        let Ok(size) = size_s.parse::<u64>() else { continue };
        let Some((queue, num_s)) = job_id.rsplit_once('-') else { continue };
        let Ok(number) = num_s.parse::<i64>() else { continue };
        let date = iter.collect::<Vec<_>>().join(" ");
        jobs.push(PrintJob {
            id: format!("{queue}-{number}"),
            queue: queue.to_string(),
            number,
            user: user.to_string(),
            size,
            date,
            held: false,
            alerts: String::new(),
            title: String::new(),
            printing: false,
        });
    }
    jobs
}

/// Parse `lpq -P NAME` output -> `{job_number: (rank, title)}`.
pub fn parse_lpq(text: &str) -> HashMap<i64, (String, String)> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let line = line.trim_end();
        let Some(before_bytes) = line.strip_suffix(" bytes") else {
            continue;
        };
        let Some((left, size_tok)) = before_bytes.rsplit_once(char::is_whitespace) else {
            continue;
        };
        if !size_tok.chars().all(|c| c.is_ascii_digit()) || size_tok.is_empty() {
            continue;
        }
        let mut parts = left.splitn(4, char::is_whitespace);
        let Some(rank) = parts.next() else { continue };
        let rem1 = parts.next().unwrap_or("").trim_start();
        // Re-parse tokens cleanly: rank, owner, job_num, title...
        let tokens: Vec<&str> = left.split_whitespace().collect();
        if tokens.len() < 3 {
            continue;
        }
        let _ = rem1;
        let Ok(num) = tokens[2].parse::<i64>() else { continue };
        // Find title substring after the 3rd whitespace token
        let mut title = String::new();
        if let Some(pos) = left.find(tokens[2]) {
            let after_num = &left[pos + tokens[2].len()..];
            title = after_num.trim().to_string();
        }
        out.insert(num, (rank.to_string(), title));
    }
    out
}

pub fn is_pdf(o: &HashMap<String, String>) -> bool {
    let uri = o.get("device-uri").map(String::as_str).unwrap_or("");
    if uri.starts_with("cups-pdf:") {
        return true;
    }
    let model = o
        .get("printer-make-and-model")
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    model.contains("pdf")
        && !["ipp", "usb", "socket", "lpd", "dnssd", "smb", "http"]
            .iter()
            .any(|p| uri.starts_with(p))
}

pub fn queue_name(text: &str) -> String {
    let mut out = String::new();
    let mut prev_us = false;
    for ch in text.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
            prev_us = false;
        } else if !prev_us {
            out.push('_');
            prev_us = true;
        }
    }
    // No leading '-': the queue name is later passed as a bare positional argument
    // (`cupsdisable NAME`, `cancel -a NAME`), where "-x..." would read as an option.
    let trimmed = out.trim_start_matches(['_', '-']).trim_end_matches('_');
    let s = if trimmed.is_empty() { "Printer" } else { trimmed };
    s.chars().take(127).collect()
}

pub fn service_state() -> (String, String) {
    let (_rc, out) = match run_cmd("lpstat", &["-r"]) {
        Ok(v) => v,
        Err(e) => {
            let st = if e.contains("not installed") {
                "missing"
            } else {
                "unreadable"
            };
            return (st.to_string(), e);
        }
    };
    if out.contains("scheduler is running") {
        ("on".to_string(), String::new())
    } else if out.contains("not running") {
        ("off".to_string(), String::new())
    } else {
        ("unreadable".to_string(), out)
    }
}

pub fn printing_enabled(units: &HashMap<String, UnitState>) -> Option<bool> {
    if units.is_empty() {
        return None;
    }
    let en = ON_UNITS.iter().any(|u| {
        units
            .get(*u)
            .map(|st| matches!(st.file.as_str(), "enabled" | "static" | "enabled-runtime"))
            .unwrap_or(false)
    }) || ["cups.socket", "cups.service"].iter().any(|u| {
        units
            .get(*u)
            .map(|st| matches!(st.active.as_str(), "active" | "activating"))
            .unwrap_or(false)
    });
    Some(en)
}

pub fn state() -> PrintingState {
    let (service, why) = service_state();
    let units = dbus_ops::systemd_cups_units();
    let enabled = printing_enabled(&units);
    let mut out = PrintingState {
        text: service_text(&service).to_string(),
        service,
        why,
        default: None,
        printers: Vec::new(),
        units,
        enabled,
        fake: is_fake(),
    };
    if out.service != "on" {
        return out;
    }

    if let Ok((_rc, text)) = run_cmd("lpstat", &["-d"]) {
        if let Some(idx) = text.find("destination:") {
            let rest = text[idx + "destination:".len()..].trim();
            if let Some(first) = rest.split_whitespace().next() {
                if !first.is_empty() {
                    out.default = Some(first.to_string());
                }
            }
        }
    }

    let names: Vec<String> = match run_cmd("lpstat", &["-e"]) {
        Ok((0, text)) => text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect(),
        _ => Vec::new(),
    };

    let jobs: Vec<PrintJob> = match run_cmd("lpstat", &["-l", "-o"]) {
        Ok((0, jtext)) => parse_jobs(&jtext),
        _ => Vec::new(),
    };

    for name in names {
        let o = match run_cmd("lpoptions", &["-p", &name]) {
            Ok((0, t)) => parse_options(&t),
            _ => HashMap::new(),
        };
        let st = o
            .get("printer-state")
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(3);
        let reasons: Vec<String> = o
            .get("printer-state-reasons")
            .map(|s| {
                s.split(',')
                    .map(str::trim)
                    .filter(|r| !r.is_empty() && *r != "none")
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();

        let mut mine: Vec<PrintJob> = jobs.iter().filter(|j| j.queue == name).cloned().collect();
        if !mine.is_empty() {
            let ranks = match run_cmd("lpq", &["-P", &name]) {
                Ok((0, q)) => parse_lpq(&q),
                _ => HashMap::new(),
            };
            for j in &mut mine {
                if let Some((rank, title)) = ranks.get(&j.number) {
                    j.title = title.clone();
                    j.printing = rank == "active";
                }
            }
        }

        let mut status = state_text(st).to_string();
        if reasons.iter().any(|r| r == "offline-report" || r == "offline") {
            status = "Offline".to_string();
        }
        let info = o
            .get("printer-info")
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| name.clone());
        let pdf = is_pdf(&o);
        out.printers.push(PrinterQueue {
            default: out.default.as_deref() == Some(name.as_str()),
            name,
            info,
            location: o.get("printer-location").cloned().unwrap_or_default(),
            model: o.get("printer-make-and-model").cloned().unwrap_or_default(),
            uri: o.get("device-uri").cloned().unwrap_or_default(),
            state: st,
            status,
            reasons,
            accepting: o
                .get("printer-is-accepting-jobs")
                .map(|s| s == "true")
                .unwrap_or(true),
            shared: o
                .get("printer-is-shared")
                .map(|s| s == "true")
                .unwrap_or(false),
            jobs: mine,
            pdf,
        });
    }

    out
}

/// `lpoptions -p NAME -l` -> driver options.
pub fn options(name: &str) -> Result<Vec<DriverOption>, String> {
    let (rc, text) = run_cmd("lpoptions", &["-p", name, "-l"])?;
    if rc != 0 {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for line in text.lines() {
        let Some((lhs, rhs)) = line.split_once(':') else {
            continue;
        };
        let lhs = lhs.trim();
        if lhs.is_empty() {
            continue;
        }
        let (key, label) = match lhs.split_once('/') {
            Some((k, l)) => (
                k.trim().to_string(),
                if l.trim().is_empty() {
                    k.trim().to_string()
                } else {
                    l.trim().to_string()
                },
            ),
            None => (lhs.to_string(), lhs.to_string()),
        };
        let mut choices = Vec::new();
        let mut current = None;
        for tok in rhs.split_whitespace() {
            if let Some(stripped) = tok.strip_prefix('*') {
                current = Some(stripped.to_string());
                choices.push(stripped.to_string());
            } else {
                choices.push(tok.to_string());
            }
        }
        out.push(DriverOption {
            key,
            label,
            choices,
            current,
        });
    }
    Ok(out)
}

/// `lpinfo -l --include-schemes dnssd,ipp,ipps,usb,driverless -v`.
pub fn discover() -> Result<Vec<DiscoveredPrinter>, String> {
    let (_rc, text) = run_cmd(
        "lpinfo",
        &[
            "-l",
            "--include-schemes",
            "dnssd,ipp,ipps,usb,driverless",
            "-v",
        ],
    )?;
    let mut out: Vec<DiscoveredPrinter> = Vec::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Device:") {
            if let Some((_k, uri)) = rest.split_once('=') {
                let uri = uri.trim().to_string();
                let scheme = uri.split(':').next().unwrap_or("").to_string();
                out.push(DiscoveredPrinter {
                    uri,
                    info: String::new(),
                    make: String::new(),
                    scheme,
                    class: String::new(),
                });
            }
            continue;
        }
        if line.starts_with(char::is_whitespace) {
            if let Some(cur) = out.last_mut() {
                if let Some((k, v)) = line.trim().split_once('=') {
                    let k = k.trim();
                    let v = v.trim().to_string();
                    match k {
                        "info" => cur.info = v,
                        "make-and-model" => cur.make = v,
                        "class" => cur.class = v,
                        _ => {}
                    }
                }
            }
        }
    }
    out.retain(|d| d.uri.contains("://"));
    Ok(out)
}

pub fn plan_printing(on: bool) -> Vec<String> {
    if on {
        let mut v = vec![format!("systemd EnableUnitFiles({})", ON_UNITS.join(", "))];
        for u in ON_UNITS {
            v.push(format!("systemd StartUnit({u}, replace)"));
        }
        v
    } else {
        let mut v = Vec::new();
        for u in ALL_UNITS {
            v.push(format!("systemd StopUnit({u}, replace)"));
        }
        v.push(format!("systemd DisableUnitFiles({})", ALL_UNITS.join(", ")));
        v
    }
}

pub fn plan_cmd(
    action: &str,
    name: &str,
    uri: &str,
    info: &str,
    job: &str,
    opts: &[String],
) -> Option<Vec<String>> {
    match action {
        "set-default" => Some(vec!["lpoptions".into(), "-d".into(), name.into()]),
        "delete-printer" => Some(vec!["lpadmin".into(), "-x".into(), name.into()]),
        "add-printer" => {
            let mut v = vec![
                "lpadmin".into(),
                "-p".into(),
                name.into(),
                "-E".into(),
                "-v".into(),
                uri.into(),
                "-m".into(),
                "everywhere".into(),
            ];
            if !info.is_empty() {
                v.push("-D".into());
                v.push(info.into());
            }
            Some(v)
        }
        "cancel-job" => Some(vec!["cancel".into(), job.into()]),
        "cancel-all" => Some(vec!["cancel".into(), "-a".into(), name.into()]),
        "hold-job" => Some(vec!["lp".into(), "-i".into(), job.into(), "-H".into(), "hold".into()]),
        "release-job" => Some(vec!["lp".into(), "-i".into(), job.into(), "-H".into(), "resume".into()]),
        "restart-job" => Some(vec!["lp".into(), "-i".into(), job.into(), "-H".into(), "restart".into()]),
        "pause-printer" => Some(vec!["cupsdisable".into(), name.into()]),
        "resume-printer" => Some(vec!["cupsenable".into(), name.into()]),
        "set-option" => {
            let mut v = vec!["lpoptions".into(), "-p".into(), name.into()];
            for o in opts {
                v.push("-o".into());
                v.push(o.clone());
            }
            Some(v)
        }
        "test-page" => Some(vec![
            "lp".into(),
            "-d".into(),
            name.into(),
            "-t".into(),
            "Test Page".into(),
            TEST_PAGE.into(),
        ]),
        _ => None,
    }
}

pub fn change_cmd(argv: &[String]) -> Result<String, String> {
    if let Some(why) = gate::check(is_fake()) {
        return Err(why);
    }
    let Some((cmd_name, rest)) = argv.split_first() else {
        return Err("empty command".to_string());
    };
    let refs: Vec<&str> = rest.iter().map(String::as_str).collect();
    let (rc, out) = if cmd_name == "lpoptions" {
        let _guard = LPOPTIONS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        run_cmd(cmd_name, &refs)?
    } else {
        run_cmd(cmd_name, &refs)?
    };
    if rc != 0 {
        return Err(if out.is_empty() {
            format!("{cmd_name} ended with code {rc}")
        } else {
            out
        });
    }
    Ok(out)
}

pub fn printing_on(wait_secs: u64) -> Result<(), String> {
    dbus_ops::systemd_printing_on()?;
    let deadline = Instant::now() + Duration::from_secs(wait_secs);
    while Instant::now() < deadline {
        if service_state().0 == "on" {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Err("Printing was turned on, but the print service does not answer yet. Try again in a moment."
        .to_string())
}

pub fn printing_off() -> Result<(), String> {
    dbus_ops::systemd_printing_off()
}

pub fn queue_exists(name: &str) -> Result<bool, String> {
    let qn = queue_name(name);
    if qn.is_empty() {
        return Ok(false);
    }
    if let Ok((0, out)) = run_cmd("lpstat", &["-e"]) {
        if out
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .any(|existing| existing.eq_ignore_ascii_case(&qn))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn add_printer(name: &str, uri: &str, info: &str) -> Result<String, String> {
    let qn = queue_name(name);
    if queue_exists(&qn)? {
        return Err(format!(
            "A printer queue named {qn} already exists. Choose a different printer name."
        ));
    }
    let label = if info.is_empty() { name } else { info };
    let argv = plan_cmd("add-printer", &qn, uri, label, "", &[]).unwrap();
    change_cmd(&argv)
}

pub fn set_default(name: &str) -> Result<String, String> {
    let argv = plan_cmd("set-default", name, "", "", "", &[]).unwrap();
    change_cmd(&argv)
}

pub fn delete_printer(name: &str) -> Result<String, String> {
    let argv = plan_cmd("delete-printer", name, "", "", "", &[]).unwrap();
    change_cmd(&argv)
}

pub fn test_page(name: &str) -> Result<String, String> {
    let argv = plan_cmd("test-page", name, "", "", "", &[]).unwrap();
    change_cmd(&argv)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_options_quoted() {
        let m = parse_options(
            "printer-info='Office Laser' printer-location='Room 2' printer-state=4 device-uri=ipp://192.0.2.5/ipp/print",
        );
        assert_eq!(m.get("printer-info").map(String::as_str), Some("Office Laser"));
        assert_eq!(m.get("printer-location").map(String::as_str), Some("Room 2"));
        assert_eq!(m.get("printer-state").map(String::as_str), Some("4"));
        assert_eq!(
            m.get("device-uri").map(String::as_str),
            Some("ipp://192.0.2.5/ipp/print")
        );
    }

    #[test]
    fn test_parse_jobs_and_lpq() {
        let jobs = parse_jobs(
            "Office_Laser-12 jdoe 1024 Tue Nov 19 10:00:00 2026\n\
             \tAlerts: none\n\
             Office_Laser-13 jdoe 2048 Tue Nov 19 10:01:00 2026\n\
             \tAlerts: job-hold-until-specified\n",
        );
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].id, "Office_Laser-12");
        assert!(!jobs[0].held);
        assert!(jobs[1].held);

        let lpq = parse_lpq(
            "Rank    Owner   Job     File(s)                         Total Size\n\
             active  jdoe    12      letter.txt                      1024 bytes\n\
             1st     jdoe    13      report.pdf                      2048 bytes\n",
        );
        assert_eq!(lpq.get(&12), Some(&("active".into(), "letter.txt".into())));
        assert_eq!(lpq.get(&13), Some(&("1st".into(), "report.pdf".into())));
    }

    #[test]
    fn test_queue_name_sanitizes() {
        assert_eq!(queue_name("Print Co LaserJet 100"), "Print_Co_LaserJet_100");
        assert_eq!(queue_name("  !!!  "), "Printer");
    }

    #[test]
    fn test_queue_name_never_reads_as_an_option() {
        assert_eq!(queue_name("-x evil"), "x_evil");
        assert_eq!(queue_name("--all"), "all");
        assert_eq!(queue_name("_-_-"), "Printer");
        assert_eq!(queue_name("Принтер"), "Printer");
        assert_eq!(queue_name("a/../../etc"), "a_etc");
        let long = queue_name(&"A".repeat(10_000));
        assert_eq!(long.len(), 127);
        for n in ["-x", "\u{0}-y", "\t-z"] {
            assert!(!queue_name(n).starts_with('-'), "{n}");
        }
    }

    #[test]
    fn test_cups_bin_rejects_system_dirs() {
        assert!(is_system_bin_dir(Path::new("/usr/bin")));
        assert!(is_system_bin_dir(Path::new("/bin")));
        assert!(is_system_bin_dir(Path::new("/usr/local/bin")));
        assert!(is_system_bin_dir(Path::new("/sbin")));
        assert!(!is_system_bin_dir(Path::new("/tmp")));
    }
}
