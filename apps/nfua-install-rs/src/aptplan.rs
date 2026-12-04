//! APT command builder, `apt-get -s` simulation parser, safety guards, and
//! **`R39` APT 3.0 `solver3` auto-`apt update` retry + un-truncated solver diagnostics**.
//!
//! Mirrors `nfua_install/aptplan.py` and `nfua_install/names.py` with full safety invariants:
//! - Never allows `dist-upgrade`, `--allow-change-held-packages`, `--allow-remove-essential`,
//!   `--allow-unauthenticated`, `--force-yes`, `do-release-upgrade`, or `--allow-insecure-repositories`.
//! - Hard-blocks removal of `SESSION_CRITICAL` packages.
//! - Refuses live mutations in automation sessions (`CLAUDE*` / agent markers).
//! - **R39 fix:** Preserves EVERY indented continuation line of APT 3.0 `solver3` errors
//!   (`E: Unable to satisfy dependencies. Reached two conflicting assignments:`) instead of
//!   truncating to 1 line, AND detects stale-cache `solver3` failures to automatically trigger
//!   one `apt-get update` refresh retry before reporting failure.

use std::collections::{HashMap, HashSet};
use std::env;
use std::process::{Command, Stdio};

use serde_json::{json, Value};

pub const FORBIDDEN_ARGS: &[&str] = &[
    "dist-upgrade",
    "--allow-change-held-packages",
    "--allow-remove-essential",
    "--allow-unauthenticated",
    "--force-yes",
    "do-release-upgrade",
    "--allow-insecure-repositories",
];

pub const SESSION_CRITICAL: &[&str] = &[
    "xserver-xorg-core",
    "xserver-xorg",
    "xorg",
    "lightdm",
    "xfwm4",
    "xfconf",
    "xfce4-session",
    "python3",
    "python3-minimal",
    "python3-pyqt6",
    "python3-gi",
    "libqt6core6",
    "libqt6gui6",
    "libqt6widgets6",
    "dbus",
    "dbus-daemon",
    "dbus-system-bus-common",
    "systemd",
    "systemd-sysv",
    "libpam-systemd",
    "polkitd",
    "pkexec",
    "sudo",
    "apt",
    "dpkg",
    "libc6",
    "bash",
    "coreutils",
    "login",
];

pub const REAL_OPTIONS: &[&str] = &[
    "--yes",
    "-o",
    "Dpkg::Options::=--force-confdef",
    "-o",
    "Dpkg::Options::=--force-confold",
    "-o",
    "Dpkg::Use-Pty=0",
    "-o",
    "APT::Color=0",
];

/// Validate a Debian package name (`name` or `name:arch`).
pub fn valid_package(name: &str) -> bool {
    if name.is_empty() || name.len() > 160 {
        return false;
    }
    let (base, arch) = match name.split_once(':') {
        Some((b, a)) => (b, Some(a)),
        None => (name, None),
    };
    if base.is_empty() || base.len() > 128 {
        return false;
    }
    let b0 = base.as_bytes()[0];
    if !(b0.is_ascii_lowercase() || b0.is_ascii_digit()) {
        return false;
    }
    if !base
        .bytes()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'+' | b'.' | b'-'))
    {
        return false;
    }
    if let Some(a) = arch {
        if a.is_empty() || a.len() > 32 {
            return false;
        }
        let a0 = a.as_bytes()[0];
        if !(a0.is_ascii_lowercase() || a0.is_ascii_digit()) {
            return false;
        }
        if !a
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        {
            return false;
        }
    }
    true
}

/// Return any names (stripping `:arch`) that are on `SESSION_CRITICAL`.
pub fn critical_packages<'a, I: IntoIterator<Item = &'a str>>(names: I) -> Vec<String> {
    let mut hit = Vec::new();
    for n in names {
        let base = n.split(':').next().unwrap_or(n);
        if SESSION_CRITICAL.contains(&base) {
            hit.push(n.to_string());
        }
    }
    hit
}

/// True when running inside an automation / agent session (fail-closed read-only gate).
pub fn is_automation_session() -> bool {
    // `vars_os`: `env::vars()` panics on a non-UTF-8 name or value, and this is the safety gate.
    for (k, v) in env::vars_os() {
        if v.is_empty() {
            continue;
        }
        let up = k.to_string_lossy().to_ascii_uppercase();
        if up.starts_with("CLAUDE")
            || up == "NFUA_AUTOMATION"
            || up == "NFUA_TEST_NO_ROOT"
            || up == "NFUA_HARNESS"
        {
            return true;
        }
    }
    false
}

pub fn automation_refusal() -> Option<&'static str> {
    if is_automation_session() {
        Some("Packages cannot be changed from an automation session. Open App Installer from the Start menu.")
    } else {
        None
    }
}

#[derive(Debug, Clone, Default)]
pub struct PlanRequest {
    pub op: String,
    pub packages: Vec<String>,
    pub remove: Vec<String>,
    pub deb: Option<String>,
    pub accept_remove: Vec<String>,
    pub accept_downgrade: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct PlanEntry {
    pub name: String,
    pub from: Option<String>,
    pub version: String,
    pub arch: String,
    pub origin: String,
    pub security: bool,
    pub purge: bool,
}

#[derive(Debug, Clone, Default)]
pub struct PlanCounts {
    pub upgraded: usize,
    pub new: usize,
    pub downgraded: usize,
    pub remove: usize,
    pub not_upgraded: usize,
}

#[derive(Debug, Clone, Default)]
pub struct AptPlan {
    pub ok: bool,
    pub rc: i32,
    pub op: String,
    pub packages: Vec<String>,
    pub command: Vec<String>,
    pub install: Vec<PlanEntry>,
    pub upgrade: Vec<PlanEntry>,
    pub downgrade: Vec<PlanEntry>,
    pub reinstall: Vec<PlanEntry>,
    pub remove: Vec<PlanEntry>,
    pub kept_back: Vec<String>,
    pub phased: Vec<String>,
    pub autoremovable: Vec<String>,
    pub held_changed: Vec<String>,
    pub essential_removed: Vec<String>,
    pub already: Vec<(String, String)>,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub counts: PlanCounts,
    pub retried_after_refresh: bool,
    pub needs_i386: bool,
}

impl AptPlan {
    /// Packages this plan would bring in: upgrades plus new packages they need. The one number
    /// used by the sidebar badge, the Updates page and `--updates`.
    pub fn updates_waiting(&self) -> usize {
        self.upgrade.len() + self.install.len()
    }

    pub fn to_json(&self) -> Value {
        let entry_json = |e: &PlanEntry| -> Value {
            let mut m = serde_json::Map::new();
            m.insert("name".into(), json!(e.name));
            m.insert("version".into(), json!(e.version));
            if let Some(ref f) = e.from {
                m.insert("from".into(), json!(f));
            }
            if !e.arch.is_empty() {
                m.insert("arch".into(), json!(e.arch));
            }
            if !e.origin.is_empty() {
                m.insert("origin".into(), json!(e.origin));
            }
            m.insert("security".into(), json!(e.security));
            if e.purge {
                m.insert("purge".into(), json!(true));
            }
            Value::Object(m)
        };
        let red: Vec<Value> = red_lines(self)
            .into_iter()
            .map(|(k, n, v)| json!([k, n, v]))
            .collect();
        json!({
            "ok": self.ok,
            "rc": self.rc,
            "op": self.op,
            "packages": self.packages,
            "command": self.command,
            "install": self.install.iter().map(entry_json).collect::<Vec<_>>(),
            "upgrade": self.upgrade.iter().map(entry_json).collect::<Vec<_>>(),
            "downgrade": self.downgrade.iter().map(entry_json).collect::<Vec<_>>(),
            "reinstall": self.reinstall.iter().map(entry_json).collect::<Vec<_>>(),
            "remove": self.remove.iter().map(entry_json).collect::<Vec<_>>(),
            "kept_back": self.kept_back,
            "phased": self.phased,
            "autoremovable": self.autoremovable,
            "held_changed": self.held_changed,
            "essential_removed": self.essential_removed,
            "errors": self.errors,
            "warnings": self.warnings,
            "retried_after_refresh": self.retried_after_refresh,
            "needs_i386": self.needs_i386,
            "red": red,
            "counts": {
                "upgraded": self.counts.upgraded,
                "new": self.counts.new,
                "downgraded": self.counts.downgraded,
                "remove": self.counts.remove,
                "not_upgraded": self.counts.not_upgraded,
            },
        })
    }
}

/// Build the exact `apt-get` argv matching `aptplan.command()`.
pub fn build_command(req: &PlanRequest, simulate: bool) -> Result<Vec<String>, String> {
    let mut argv = vec!["apt-get".to_string()];
    if simulate {
        argv.push("-s".to_string());
    } else {
        argv.extend(REAL_OPTIONS.iter().map(|s| (*s).to_string()));
    }
    if req.op == "refresh" {
        argv.push("update".to_string());
        return Ok(argv);
    }
    if !simulate
        && !matches!(req.op.as_str(), "remove" | "purge" | "autoremove")
        && req.accept_remove.is_empty()
    {
        argv.push("--no-remove".to_string());
    }
    if !req.accept_downgrade.is_empty() {
        argv.push("--allow-downgrades".to_string());
    }
    match req.op.as_str() {
        "install" => {
            argv.push("install".to_string());
            argv.extend(req.packages.iter().cloned());
        }
        "remove" => {
            argv.push("remove".to_string());
            argv.extend(req.packages.iter().cloned());
        }
        "purge" => {
            argv.push("purge".to_string());
            argv.extend(req.packages.iter().cloned());
        }
        "update" => {
            argv.push("install".to_string());
            argv.push("--only-upgrade".to_string());
            argv.extend(req.packages.iter().cloned());
        }
        "reinstall" => {
            argv.push("install".to_string());
            argv.push("--reinstall".to_string());
            argv.extend(req.packages.iter().cloned());
        }
        "change" => {
            argv.push("install".to_string());
            argv.extend(req.packages.iter().cloned());
            for r in &req.remove {
                argv.push(format!("{r}-"));
            }
        }
        "update-all" => {
            argv.push("upgrade".to_string());
            argv.push("--with-new-pkgs".to_string());
        }
        "full-upgrade" => {
            argv.push("full-upgrade".to_string());
        }
        "deb" => {
            let p = req
                .deb
                .as_deref()
                .ok_or_else(|| "deb op requires a package file path".to_string())?;
            if !p.starts_with('/') || p.contains('\0') || p.contains('\n') || !p.ends_with(".deb") {
                return Err("a package file must be an absolute .deb path".to_string());
            }
            argv.push("install".to_string());
            argv.push(p.to_string());
        }
        "autoremove" => {
            argv.push("autoremove".to_string());
        }
        other => return Err(format!("unknown operation {other:?}")),
    }
    for arg in &argv {
        if FORBIDDEN_ARGS.contains(&arg.as_str()) {
            return Err(format!("forbidden apt argument {arg}"));
        }
    }
    Ok(argv)
}

/// Parse `apt-get -s` output (LC_ALL=C.UTF-8) with **R39 un-truncated APT 3.0 `solver3` multi-line errors**.
pub fn parse_simulation(text: &str, rc: i32) -> AptPlan {
    let mut plan = AptPlan {
        rc,
        ..Default::default()
    };
    let sections: &[(&str, &str)] = &[
        ("will be REMOVED", "removed_names"),
        ("will be DOWNGRADED", "downgraded_names"),
        ("have been kept back", "kept_back"),
        ("deferred due to phasing", "phased"),
        ("no longer required", "autoremovable"),
        ("NEW packages will be installed", "new_names"),
        ("additional packages will be installed", "additional"),
        ("will be upgraded", "upgraded_names"),
        ("held packages will be changed", "held_changed"),
        ("essential packages will be removed", "essential_removed"),
    ];

    let mut sect: HashMap<&str, Vec<String>> = HashMap::new();
    let mut cur_sect: Option<&str> = None;
    let mut in_error_block = false;
    let mut in_unmet_block = false;
    let mut unmet_lines: Vec<String> = Vec::new();

    for raw in text.lines() {
        let line = raw.trim_end();

        // R39: Collect indented continuation lines after an `E: ` error (APT 3.0 solver3 traces!)
        if in_error_block {
            if raw.starts_with("  ") || raw.starts_with('\t') {
                if let Some(last_err) = plan.errors.last_mut() {
                    last_err.push('\n');
                    last_err.push_str(line);
                }
                continue;
            }
            in_error_block = false;
        }

        // Also capture "The following packages have unmet dependencies:" details so solver reasons are never lost
        if in_unmet_block {
            if raw.starts_with(' ') || raw.starts_with('\t') {
                if !line.trim().is_empty() {
                    unmet_lines.push(line.to_string());
                }
                continue;
            }
            in_unmet_block = false;
        }

        if let Some(sk) = cur_sect {
            if raw.starts_with("  ") && !raw.starts_with("   ") {
                sect.entry(sk)
                    .or_default()
                    .extend(line.split_whitespace().map(String::from));
                continue;
            }
            cur_sect = None;
        }

        if line == "The following packages have unmet dependencies:" {
            in_unmet_block = true;
            continue;
        }

        if (line.starts_with("The following") && line.ends_with(':')) || line.ends_with("packages:") {
            for (words, key) in sections {
                if line.contains(words) {
                    cur_sect = Some(key);
                    sect.entry(key).or_default();
                    break;
                }
            }
            continue;
        }

        if let Some(entry) = parse_inst_line(line) {
            if entry.from.is_none() {
                plan.install.push(entry);
            } else {
                plan.upgrade.push(entry);
            }
            continue;
        }

        if let Some(entry) = parse_remv_line(line) {
            plan.remove.push(entry);
            continue;
        }

        if let Some(counts) = parse_counts_line(line) {
            plan.counts = counts;
            continue;
        }

        if let Some(rest) = line.strip_prefix("E: ") {
            plan.errors.push(rest.to_string());
            in_error_block = true;
            continue;
        }

        if let Some(rest) = line.strip_prefix("W: ") {
            plan.warnings.push(rest.to_string());
            continue;
        }

        if let Some((pkg, ver)) = parse_already_line(line) {
            plan.already.push((pkg, ver));
        }
    }

    // Sort upgrades into downgrade / reinstall / upgrade
    let down_set: HashSet<String> = sect
        .remove("downgraded_names")
        .unwrap_or_default()
        .into_iter()
        .collect();
    let mut ups = Vec::new();
    for e in std::mem::take(&mut plan.upgrade) {
        if down_set.contains(&e.name) {
            plan.downgrade.push(e);
        } else if e.from.as_deref() == Some(e.version.as_str()) {
            plan.reinstall.push(e);
        } else {
            ups.push(e);
        }
    }
    plan.upgrade = ups;

    let clean_list = |v: Option<Vec<String>>| -> Vec<String> {
        let mut s: Vec<String> = v
            .unwrap_or_default()
            .into_iter()
            .filter(|n| !n.starts_with('('))
            .collect();
        s.sort();
        s.dedup();
        s
    };
    plan.kept_back = clean_list(sect.remove("kept_back"));
    plan.phased = clean_list(sect.remove("phased"));
    plan.autoremovable = clean_list(sect.remove("autoremovable"));
    plan.held_changed = clean_list(sect.remove("held_changed"));
    plan.essential_removed = clean_list(sect.remove("essential_removed"));

    // If APT failed and we captured unmet dependency lines that weren't already inside E:, append them
    if rc != 0 && !unmet_lines.is_empty() {
        let unmet_text = format!(
            "Unmet dependencies:\n{}",
            unmet_lines.join("\n")
        );
        if !plan.errors.iter().any(|e| e.contains("Unmet dependencies:")) {
            plan.errors.push(unmet_text);
        }
    }

    plan.ok = rc == 0 && plan.errors.is_empty();
    if !plan.ok && plan.errors.is_empty() {
        let tail: Vec<String> = text
            .lines()
            .map(str::trim_end)
            .filter(|l| !l.trim().is_empty())
            .rev()
            .take(6)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(String::from)
            .collect();
        if tail.is_empty() {
            plan.errors.push(format!("apt-get ended with code {rc}"));
        } else {
            plan.errors.push(tail.join("\n"));
        }
    }
    plan
}

fn parse_inst_line(line: &str) -> Option<PlanEntry> {
    // Inst pkg [old] (new origin [arch])
    let rest = line.strip_prefix("Inst ")?;
    let (name, rest) = rest.split_once(' ')?;
    let (from, rest) = if let Some(after_lbr) = rest.strip_prefix('[') {
        let (old, r) = after_lbr.split_once("] ")?;
        (Some(old.to_string()), r)
    } else {
        (None, rest)
    };
    let inner = rest.strip_prefix('(')?.strip_suffix(')')?;
    let (ver, after_ver) = inner.split_once(' ').unwrap_or((inner, ""));
    let (origin, arch) = if let Some(idx) = after_ver.rfind('[') {
        let o = after_ver[..idx].trim();
        let a = after_ver[idx + 1..].trim_end_matches(']');
        (o, a.split(':').next().unwrap_or(a).trim())
    } else {
        (after_ver.trim(), "")
    };
    Some(PlanEntry {
        name: name.to_string(),
        from,
        version: ver.to_string(),
        arch: arch.to_string(),
        origin: origin.to_string(),
        security: origin.contains("-security"),
        purge: false,
    })
}

fn parse_remv_line(line: &str) -> Option<PlanEntry> {
    let (purge, rest) = if let Some(r) = line.strip_prefix("Remv ") {
        (false, r)
    } else if let Some(r) = line.strip_prefix("Purg ") {
        (true, r)
    } else {
        return None;
    };
    let mut parts = rest.split_whitespace();
    let name = parts.next()?;
    let ver = parts
        .next()
        .and_then(|s| s.strip_prefix('[').and_then(|t| t.strip_suffix(']')))
        .unwrap_or("");
    Some(PlanEntry {
        name: name.to_string(),
        from: None,
        version: ver.to_string(),
        arch: String::new(),
        origin: String::new(),
        security: false,
        purge,
    })
}

fn parse_counts_line(line: &str) -> Option<PlanCounts> {
    // "N upgraded, M newly installed, [D downgraded, ]R to remove and K not upgraded."
    if !line.ends_with("not upgraded.") || !line.contains("upgraded,") {
        return None;
    }
    let nums: Vec<usize> = line
        .split_whitespace()
        .filter_map(|tok| tok.parse::<usize>().ok())
        .collect();
    if nums.len() == 4 {
        Some(PlanCounts {
            upgraded: nums[0],
            new: nums[1],
            downgraded: 0,
            remove: nums[2],
            not_upgraded: nums[3],
        })
    } else if nums.len() == 5 {
        Some(PlanCounts {
            upgraded: nums[0],
            new: nums[1],
            downgraded: nums[2],
            remove: nums[3],
            not_upgraded: nums[4],
        })
    } else {
        None
    }
}

fn parse_already_line(line: &str) -> Option<(String, String)> {
    let (pkg, rest) = line.split_once(" is already the newest version (")?;
    let ver = rest.strip_suffix(").")?;
    Some((pkg.to_string(), ver.to_string()))
}

/// R39: True when simulation failed due to missing candidate OR APT 3.0 `solver3` stale-cache
/// dependency conflict (`unable to satisfy dependencies` / `reached two conflicting assignments`).
pub fn needs_cache_refresh(plan: &AptPlan) -> bool {
    if plan.ok {
        return false;
    }
    for err in &plan.errors {
        let low = err.to_ascii_lowercase();
        if low.contains("has no installation candidate")
            || low.contains("unable to locate package")
            || low.contains("unable to satisfy dependencies")
            || low.contains("reached two conflicting assignments")
            || low.contains("but none of the choices are installable")
            || low.contains("but it is not installable")
        {
            return true;
        }
    }
    false
}

/// Format all errors cleanly without truncating APT 3.0 `solver3` indented conflict traces.
pub fn format_full_error(plan: &AptPlan) -> String {
    if plan.errors.is_empty() {
        return format!("apt-get exited with code {}", plan.rc);
    }
    plan.errors.join("\n\n")
}

/// Red lines shown prominently before user confirmation (removals & downgrades).
pub fn red_lines(plan: &AptPlan) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    for e in &plan.remove {
        out.push((
            if e.purge { "purge" } else { "remove" }.to_string(),
            e.name.clone(),
            e.version.clone(),
        ));
    }
    for e in &plan.downgrade {
        out.push((
            "downgrade".to_string(),
            e.name.clone(),
            format!("{} -> {}", e.from.as_deref().unwrap_or(""), e.version),
        ));
    }
    out
}

/// Run read-only `apt-get -s` simulation safely (zero root privileges, `LC_ALL=C.UTF-8`).
pub fn simulate(req: &PlanRequest) -> AptPlan {
    let argv = match build_command(req, true) {
        Ok(a) => a,
        Err(e) => {
            return AptPlan {
                ok: false,
                rc: 2,
                op: req.op.clone(),
                packages: req.packages.clone(),
                errors: vec![e],
                ..Default::default()
            };
        }
    };
    let real_cmd = build_command(req, false).unwrap_or_default();
    let res = Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("LC_ALL", "C.UTF-8")
        .env("LANG", "C.UTF-8")
        .env("LANGUAGE", "C")
        .env("DEBIAN_FRONTEND", "noninteractive")
        .env("APT_LISTCHANGES_FRONTEND", "none")
        .env("APT_LISTBUGS_FRONTEND", "none")
        .output();

    let (text, rc) = match res {
        Ok(out) => {
            let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
            let err = String::from_utf8_lossy(&out.stderr);
            if !err.is_empty() {
                if !combined.ends_with('\n') && !combined.is_empty() {
                    combined.push('\n');
                }
                combined.push_str(&err);
            }
            (combined, out.status.code().unwrap_or(1))
        }
        Err(e) => (format!("E: apt-get could not be started: {e}"), 127),
    };

    let mut plan = parse_simulation(&text, rc);
    plan.op = req.op.clone();
    plan.packages = req.packages.clone();
    plan.command = real_cmd;
    plan
}

/// R39 core retry engine: runs `sim_fn`, and if `needs_cache_refresh(&plan)` on a mutable
/// install/upgrade op, invokes `refresh_fn` (`apt-get update`) ONCE and retries `sim_fn`.
/// If the retry still fails, returns the FULL un-truncated solver3 error plan.
pub fn plan_with_auto_refresh<FSim, FRef>(
    req: &PlanRequest,
    mut sim_fn: FSim,
    mut refresh_fn: FRef,
) -> AptPlan
where
    FSim: FnMut(&PlanRequest) -> AptPlan,
    FRef: FnMut() -> Result<(), String>,
{
    let first = sim_fn(req);
    let eligible_op = !matches!(req.op.as_str(), "refresh" | "remove" | "purge" | "autoremove");
    if eligible_op && needs_cache_refresh(&first) {
        match refresh_fn() {
            Ok(()) => {
                let mut second = sim_fn(req);
                second.retried_after_refresh = true;
                return second;
            }
            Err(refresh_err) => {
                let mut failed = first;
                failed.errors.push(format!(
                    "Automatic package list refresh (apt-get update) failed: {refresh_err}"
                ));
                return failed;
            }
        }
    }
    first
}
