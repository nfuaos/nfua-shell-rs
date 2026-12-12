//! Package rollback store (`rollback.py` parity) + `/var/log/apt/history.log` parser.
//!
//! Reads BOTH:
//! 1. Root-owned rollback update sets in `/var/lib/nfua-install/rollback/<set_id>/set.json`
//!    (allowing one-click `io.github.nfuaos.Install1.Undo` rollback with cached `.deb` files), AND
//! 2. Standard APT transaction logs in `/var/log/apt/history.log` so recent installs, upgrades,
//!    downgrades, and removals are always visible and revertable.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::aptplan::{self, PlanRequest};
use crate::dpkg::{self, InstalledPkg};

pub const ROLLBACK_STORE: &str = "/var/lib/nfua-install/rollback";
pub const APT_HISTORY_LOG: &str = "/var/log/apt/history.log";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackChange {
    pub name: String,
    pub from: Option<String>,
    pub to: Option<String>,
    pub action: String, // "upgrade" | "downgrade" | "install" | "remove"
    pub deb: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RollbackSet {
    pub id: String,
    pub time: f64,
    pub source: String,
    pub op: String,
    pub state: String,
    pub changes: Vec<RollbackChange>,
    pub missing: Vec<String>,
    pub undoable: bool,
    pub why: String,
    pub bytes: u64,
}

impl RollbackSet {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "time": self.time,
            "source": self.source,
            "op": self.op,
            "state": self.state,
            "changes": self.changes.iter().map(|c| json!({
                "name": c.name,
                "from": c.from,
                "to": c.to,
                "action": c.action,
            })).collect::<Vec<_>>(),
            "missing": self.missing,
            "undoable": self.undoable,
            "why": self.why,
            "bytes": self.bytes,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AptHistoryPkg {
    pub name: String,
    pub from: Option<String>,
    pub to: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AptHistoryEntry {
    pub start_date: String,
    pub end_date: String,
    pub commandline: String,
    pub requested_by: String,
    pub install: Vec<AptHistoryPkg>,
    pub upgrade: Vec<AptHistoryPkg>,
    pub downgrade: Vec<AptHistoryPkg>,
    pub remove: Vec<AptHistoryPkg>,
    pub purge: Vec<AptHistoryPkg>,
    pub error: Option<String>,
}

impl AptHistoryEntry {
    pub fn summary_title(&self) -> String {
        let mut parts = Vec::new();
        if !self.upgrade.is_empty() {
            parts.push(format!("{} upgraded", self.upgrade.len()));
        }
        if !self.install.is_empty() {
            parts.push(format!("{} installed", self.install.len()));
        }
        if !self.remove.is_empty() {
            parts.push(format!("{} removed", self.remove.len()));
        }
        if !self.purge.is_empty() {
            parts.push(format!("{} purged", self.purge.len()));
        }
        if !self.downgrade.is_empty() {
            parts.push(format!("{} downgraded", self.downgrade.len()));
        }
        if parts.is_empty() {
            "APT transaction".to_string()
        } else {
            parts.join(", ")
        }
    }

    pub fn to_json(&self) -> Value {
        let map_pkgs = |v: &[AptHistoryPkg]| -> Vec<Value> {
            v.iter()
                .map(|p| json!({"name": p.name, "from": p.from, "to": p.to}))
                .collect()
        };
        json!({
            "start_date": self.start_date,
            "end_date": self.end_date,
            "commandline": self.commandline,
            "requested_by": self.requested_by,
            "install": map_pkgs(&self.install),
            "upgrade": map_pkgs(&self.upgrade),
            "downgrade": map_pkgs(&self.downgrade),
            "remove": map_pkgs(&self.remove),
            "purge": map_pkgs(&self.purge),
            "error": self.error,
        })
    }
}

fn root_join(root: Option<&Path>, abs: &str) -> PathBuf {
    match root {
        Some(r) if !r.as_os_str().is_empty() => r.join(abs.trim_start_matches('/')),
        _ => dpkg::root_path(abs),
    }
}

pub fn valid_set_id(sid: &str) -> bool {
    let parts: Vec<&str> = sid.split('-').collect();
    if parts.len() < 2 || parts.len() > 3 {
        return false;
    }
    if parts[0].len() != 8 || !parts[0].bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if parts[1].len() != 6 || !parts[1].bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if let Some(seq) = parts.get(2) {
        if seq.is_empty() || seq.len() > 3 || !seq.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
    true
}

fn dir_size(dir: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            if let Ok(meta) = fs::symlink_metadata(e.path()) {
                if meta.is_file() {
                    total = total.saturating_add(meta.len());
                }
            }
        }
    }
    total
}

pub fn undo_check(
    state: &str,
    changes: &[RollbackChange],
    missing: &[String],
    inst: &HashMap<String, InstalledPkg>,
) -> (bool, String) {
    if state == "undone" {
        return (false, "already undone".to_string());
    }
    if !matches!(state, "installed" | "failed") {
        return (false, "the update did not run".to_string());
    }
    if !missing.is_empty() {
        let preview: Vec<&str> = missing.iter().take(5).map(String::as_str).collect();
        return (
            false,
            format!("no copy of the old version of {}", preview.join(", ")),
        );
    }
    for c in changes {
        let now = inst.get(&c.name).map(|p| p.version.as_str());
        if c.action == "remove" {
            if let Some(v) = now {
                return (false, format!("{} is installed again ({v})", c.name));
            }
        } else if now != c.to.as_deref() {
            if state == "failed" && now == c.from.as_deref() {
                continue;
            }
            return (
                false,
                format!(
                    "{} changed since ({} now)",
                    c.name,
                    now.unwrap_or("not installed")
                ),
            );
        }
    }
    (true, String::new())
}

/// Load all rollback update sets (newest first) from `/var/lib/nfua-install/rollback/`.
pub fn load_rollback_sets(
    root: Option<&Path>,
    inst: &HashMap<String, InstalledPkg>,
) -> Vec<RollbackSet> {
    let store = root_join(root, ROLLBACK_STORE);
    let Ok(rd) = fs::read_dir(&store) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| valid_set_id(n))
        .collect();
    ids.sort();
    ids.reverse();

    let mut out = Vec::new();
    for sid in ids {
        let sdir = store.join(&sid);
        let Ok(raw) = fs::read_to_string(sdir.join("set.json")) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if v.get("id").and_then(Value::as_str) != Some(sid.as_str()) {
            continue;
        }
        let state = v
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let missing: Vec<String> = v
            .get("missing")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        let changes: Vec<RollbackChange> = v
            .get("changes")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|c| RollbackChange {
                        name: c
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        from: c.get("from").and_then(Value::as_str).map(String::from),
                        to: c.get("to").and_then(Value::as_str).map(String::from),
                        action: c
                            .get("action")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        deb: c.get("deb").and_then(Value::as_str).map(String::from),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let (undoable, why) = undo_check(&state, &changes, &missing, inst);
        out.push(RollbackSet {
            id: sid,
            time: v.get("time").and_then(Value::as_f64).unwrap_or(0.0),
            source: v
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("manual")
                .to_string(),
            op: v.get("op").and_then(Value::as_str).unwrap_or("").to_string(),
            state,
            changes,
            missing,
            undoable,
            why,
            bytes: dir_size(&sdir),
        });
    }
    out
}

/// Parse a comma-separated APT history package list such as:
/// `pkgA:amd64 (1.0-1, 1.1-1), pkgB:amd64 (2.0, automatic), pkgC:amd64 (3.0)`
fn parse_apt_pkg_list(raw: &str, is_install: bool, is_remove: bool) -> Vec<AptHistoryPkg> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut depth = 0i32;
    let mut tokens = Vec::new();
    for ch in raw.chars() {
        match ch {
            '(' => {
                depth += 1;
                cur.push(ch);
            }
            ')' => {
                depth = (depth - 1).max(0);
                cur.push(ch);
            }
            ',' if depth == 0 => {
                let t = cur.trim();
                if !t.is_empty() {
                    tokens.push(t.to_string());
                }
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    let t = cur.trim();
    if !t.is_empty() {
        tokens.push(t.to_string());
    }

    for tok in tokens {
        let (name_raw, paren_inner) = match tok.find('(') {
            Some(lp) => {
                let rp = tok.rfind(')').unwrap_or(tok.len());
                let n = tok[..lp].trim();
                let inner = if rp > lp + 1 {
                    tok[lp + 1..rp].trim()
                } else {
                    ""
                };
                (n, inner)
            }
            None => (tok.trim(), ""),
        };
        if name_raw.is_empty() {
            continue;
        }
        // Strip `:amd64` when parsing bare display name? Keep full name for multiarch accuracy!
        let name = name_raw.to_string();
        let parts: Vec<&str> = paren_inner
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "automatic")
            .collect();
        let (from, to) = if is_install {
            (None, parts.first().map(|s| (*s).to_string()))
        } else if is_remove {
            (parts.first().map(|s| (*s).to_string()), None)
        } else if parts.len() >= 2 {
            (Some(parts[0].to_string()), Some(parts[1].to_string()))
        } else {
            (parts.first().map(|s| (*s).to_string()), None)
        };
        out.push(AptHistoryPkg { name, from, to });
    }
    out
}

/// Parse `/var/log/apt/history.log` text into structured transaction entries (newest first).
pub fn parse_apt_history_log(text: &str) -> Vec<AptHistoryEntry> {
    let mut entries = Vec::new();
    for block in text.split("\n\n") {
        let mut start_date = String::new();
        let mut end_date = String::new();
        let mut commandline = String::new();
        let mut requested_by = String::new();
        let mut install = Vec::new();
        let mut upgrade = Vec::new();
        let mut downgrade = Vec::new();
        let mut remove = Vec::new();
        let mut purge = Vec::new();
        let mut error = None;

        for line in block.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some((key, val)) = trimmed.split_once(':') else {
                continue;
            };
            let v = val.trim();
            match key.trim() {
                "Start-Date" => start_date = v.to_string(),
                "End-Date" => end_date = v.to_string(),
                "Commandline" => commandline = v.to_string(),
                "Requested-By" => requested_by = v.to_string(),
                "Install" => install.extend(parse_apt_pkg_list(v, true, false)),
                "Upgrade" => upgrade.extend(parse_apt_pkg_list(v, false, false)),
                "Downgrade" => downgrade.extend(parse_apt_pkg_list(v, false, false)),
                "Remove" => remove.extend(parse_apt_pkg_list(v, false, true)),
                "Purge" => purge.extend(parse_apt_pkg_list(v, false, true)),
                "Error" => error = Some(v.to_string()),
                _ => {}
            }
        }
        if start_date.is_empty()
            && install.is_empty()
            && upgrade.is_empty()
            && downgrade.is_empty()
            && remove.is_empty()
            && purge.is_empty()
        {
            continue;
        }
        entries.push(AptHistoryEntry {
            start_date,
            end_date,
            commandline,
            requested_by,
            install,
            upgrade,
            downgrade,
            remove,
            purge,
            error,
        });
    }
    entries.reverse();
    entries
}

/// Read `/var/log/apt/history.log` from disk (newest first, up to `limit` entries).
pub fn load_apt_history(root: Option<&Path>, limit: usize) -> Vec<AptHistoryEntry> {
    let p = root_join(root, APT_HISTORY_LOG);
    let Ok(raw) = fs::read_to_string(&p) else {
        return Vec::new();
    };
    let mut entries = parse_apt_history_log(&raw);
    entries.truncate(limit);
    entries
}

/// Build a safe APT `PlanRequest` to revert an APT history transaction (removes newly installed
/// non-critical packages and reinstalls removed/previous versions via structured `versions` pins).
pub fn build_history_revert_request(entry: &AptHistoryEntry) -> Result<PlanRequest, String> {
    let mut to_install = Vec::new();
    let mut to_remove = Vec::new();
    let mut versions = std::collections::BTreeMap::new();
    let mut accept_downgrade = Vec::new();

    for p in &entry.upgrade {
        if let Some(ref old_ver) = p.from {
            let bare = p.name.split(':').next().unwrap_or(&p.name);
            if aptplan::valid_package(&p.name) && aptplan::valid_version(old_ver) {
                if !to_install.contains(&p.name) {
                    to_install.push(p.name.clone());
                }
                versions.insert(p.name.clone(), old_ver.clone());
                if !accept_downgrade.iter().any(|x| x == bare) {
                    accept_downgrade.push(bare.to_string());
                }
            }
        }
    }
    for p in &entry.remove {
        if aptplan::valid_package(&p.name) {
            if !to_install.contains(&p.name) {
                to_install.push(p.name.clone());
            }
            if let Some(ref old_ver) = p.from {
                if aptplan::valid_version(old_ver) {
                    versions.insert(p.name.clone(), old_ver.clone());
                }
            }
        }
    }
    for p in &entry.install {
        let bare = p.name.split(':').next().unwrap_or(&p.name);
        if aptplan::valid_package(&p.name)
            && aptplan::critical_packages([bare]).is_empty()
            && !to_install.iter().any(|x| x.split(':').next().unwrap_or(x) == bare)
            && !to_remove.contains(&p.name)
        {
            to_remove.push(p.name.clone());
        }
    }

    if to_install.is_empty() && to_remove.is_empty() {
        return Err("No revertable package changes were found in this transaction.".to_string());
    }

    let op = if !to_install.is_empty() && !to_remove.is_empty() {
        "change"
    } else if !to_install.is_empty() {
        "install"
    } else {
        "remove"
    };

    Ok(PlanRequest {
        op: op.to_string(),
        packages: if op == "remove" { to_remove.clone() } else { to_install },
        versions: if op == "remove" {
            std::collections::BTreeMap::new()
        } else {
            versions
        },
        remove: if op == "change" { to_remove } else { Vec::new() },
        deb: None,
        deb_sha256: None,
        accept_remove: Vec::new(),
        accept_downgrade,
        licence_accepted: false,
        licence_ask_live: false,
    })
}
