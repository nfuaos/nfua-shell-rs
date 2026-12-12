//! Network drive & local folder virtual drive mapping (`netmap.py` 1:1 parity).
//!
//! Assigns a drive letter (`Z:` down to `A:`, skipping `C:` and used letters) to:
//! - A local directory (subst-style virtual drive mapping, key `"map:<abs_path>"`).
//! - An SMB / network share (`\\server\share` or `smb://server/share`, key `"//server/share"`),
//!   mounted in user space via GVfs (`Gio.MountOperation` with stdin-only JSON credentials,
//!   falling back to `gio mount`), appearing under `/run/user/<uid>/gvfs/smb-share:...`.
//!
//! Persists into the exact same `~/.config/nfua/explorer/config.json` schema as Python:
//! - `"mapped": [{"target": "...", "reconnect": true}, ...]`
//! - `"letters": {"/": "C", "map:/path": "Z", "//server/share": "Y", ...}`
//! - `"map_history": ["\\\\server\\share", "/path", ...]`
//!
//! Credentials are never logged, stored in argv, or passed via environment variables.
//! Automated/test sessions (agent-session env / `NFUA_AUTOMATION`) never run live `gio mount`
//! against real network shares unless explicitly overridden by `NFUA_EXPLORER_NETMOUNT`
//! or `NFUA_EXPLORER_ALLOW_LIVE_GIO`.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use nfua_common_rs::config;
use nfua_common_rs::paths;
use serde_json::{json, Map, Value};

use crate::fs_ops::{self, DriveInfo};

/// Persisted mapping entry inside `config.json` `"mapped": [...]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappedEntry {
    pub target: String,
    pub reconnect: bool,
}

/// Parsed target for a mapped drive (either a local directory or an SMB share / subfolder).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MapTarget {
    Local {
        path: PathBuf,
    },
    Smb {
        server: String,
        share: String,
        rest: Vec<String>,
    },
}

/// Credentials supplied interactively for an SMB share mount (stdin-only, never logged).
#[derive(Debug, Clone, Default)]
pub struct Credentials {
    pub user: String,
    pub domain: String,
    pub password: String,
    pub remember: bool,
}

/// Error returned when mounting a mapped target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MapError {
    NeedsCredentials(String),
    Failed(String),
}

impl std::fmt::Display for MapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NeedsCredentials(s) | Self::Failed(s) => f.write_str(s),
        }
    }
}

const NEEDS_CREDENTIALS_CODE: i32 = 3;
const NO_BINDINGS_CODE: i32 = 4;
const ASKS_MSG: &str = "The share asks for a user name and password.";

/// Embedded GVfs `Gio.MountOperation` helper matching `netmount_helper.py` 1:1.
/// Reads credentials JSON exclusively from stdin (`{}` or `{"user","domain","password","remember"}`).
const EMBEDDED_GIO_HELPER: &str = r#"
import json, sys
if len(sys.argv) != 2:
    sys.exit(2)
uri = sys.argv[1]
try:
    creds = json.loads(sys.stdin.read() or "{}")
except ValueError:
    sys.exit(2)
if not isinstance(creds, dict):
    sys.exit(2)
try:
    import gi
    gi.require_version("Gio", "2.0")
    from gi.repository import Gio, GLib
except Exception:
    sys.exit(4)
loop = GLib.MainLoop()
state = {"asked": 0, "error": None, "needs": False, "late": False}
op = Gio.MountOperation()
def ask_password(op, message, default_user, default_domain, flags):
    state["asked"] += 1
    if not creds or state["asked"] > 1:
        state["needs"] = True
        op.reply(Gio.MountOperationResult.ABORTED)
        return
    if creds.get("user"):
        op.set_anonymous(False)
        op.set_username(creds["user"])
        op.set_domain(creds.get("domain") or default_domain or "")
        op.set_password(creds.get("password") or "")
    else:
        op.set_anonymous(True)
    op.set_password_save(Gio.PasswordSave.PERMANENTLY if creds.get("remember") else Gio.PasswordSave.NEVER)
    op.reply(Gio.MountOperationResult.HANDLED)
def ask_question(op, message, choices):
    op.reply(Gio.MountOperationResult.ABORTED)
op.connect("ask-password", ask_password)
op.connect("ask-question", ask_question)
def done(f, res):
    try:
        f.mount_enclosing_volume_finish(res)
    except GLib.Error as ex:
        if not ex.matches(Gio.io_error_quark(), Gio.IOErrorEnum.ALREADY_MOUNTED):
            state["error"] = ex.message or "Could not connect."
    loop.quit()
def too_long():
    state["error"], state["late"] = "The network did not answer in time.", True
    loop.quit()
    return False
f = Gio.File.new_for_uri(uri)
f.mount_enclosing_volume(Gio.MountMountFlags.NONE, op, None, done)
tid = GLib.timeout_add_seconds(60, too_long)
loop.run()
if not state["late"]:
    GLib.source_remove(tid)
if state["needs"]:
    msg = "Access denied: the user name or password is incorrect." if state["asked"] > 1 else "The share asks for a user name and password."
    print(msg, file=sys.stderr)
    sys.exit(3)
if state["error"]:
    print(state["error"], file=sys.stderr)
    sys.exit(1)
sys.exit(0)
"#;

// ---------------------------------------------------------------------------
// Target Parsing & Normalization
// ---------------------------------------------------------------------------

pub(crate) fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn percent_encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn normalize_local_path(raw: &str) -> PathBuf {
    let expanded = if raw == "~" {
        paths::home_dir()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        paths::home_dir().join(rest)
    } else {
        let p = PathBuf::from(raw);
        if p.is_absolute() {
            p
        } else {
            env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(p)
        }
    };

    let mut norm = PathBuf::new();
    for comp in expanded.components() {
        match comp {
            Component::Prefix(pre) => norm.push(pre.as_os_str()),
            Component::RootDir => norm.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                norm.pop();
            }
            Component::Normal(seg) => norm.push(seg),
        }
    }
    if norm.as_os_str().is_empty() {
        PathBuf::from("/")
    } else {
        norm
    }
}

fn parse_smb_uri(raw: &str) -> Option<MapTarget> {
    let rest_all = if raw.len() >= 6 && raw[..6].eq_ignore_ascii_case("smb://") {
        &raw[6..]
    } else {
        return None;
    };
    let (authority, path_part) = rest_all.split_once('/')?;
    // Strip optional user@ or domain;user@
    let host_port = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
    // Strip optional :port (preserving bracketed IPv6 if present)
    let server_raw = if let Some(stripped) = host_port.strip_prefix('[') {
        stripped.split_once(']').map(|(h, _)| h).unwrap_or(stripped)
    } else {
        host_port.split_once(':').map(|(h, _)| h).unwrap_or(host_port)
    };
    let server = percent_decode(server_raw.trim());
    if server.is_empty() {
        return None;
    }

    let mut segs = path_part.split('/').filter(|s| !s.is_empty());
    let share_raw = segs.next()?;
    let share = percent_decode(share_raw.trim());
    if share.is_empty() {
        return None;
    }
    let rest: Vec<String> = segs.map(|s| percent_decode(s.trim())).filter(|s| !s.is_empty()).collect();
    Some(MapTarget::Smb { server, share, rest })
}

/// Parse user-entered target text into a validated `MapTarget`.
/// Accepts `\\server\share[\sub]`, `//server/share[/sub]`, `smb://server/share[/sub]`,
/// or an existing local directory path (expanding leading `~`).
pub fn parse_target(text: &str) -> Option<MapTarget> {
    let trimmed = text.trim().trim_matches('"').trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("\\\\").or_else(|| trimmed.strip_prefix("//")) {
        let converted = format!("smb://{}", rest.replace('\\', "/"));
        return parse_smb_uri(&converted);
    }
    if trimmed.contains("://") {
        return parse_smb_uri(trimmed);
    }
    let path = normalize_local_path(trimmed);
    if path.is_dir() {
        Some(MapTarget::Local { path })
    } else {
        None
    }
}

/// Parse a saved mapping target (local paths that are currently absent still parse as `Local`).
pub fn target_of(text: &str) -> Option<MapTarget> {
    if let Some(t) = parse_target(text) {
        return Some(t);
    }
    let trimmed = text.trim().trim_matches('"').trim();
    if trimmed.is_empty()
        || trimmed.starts_with("\\\\")
        || trimmed.starts_with("//")
        || trimmed.contains("://")
    {
        return None;
    }
    Some(MapTarget::Local {
        path: normalize_local_path(trimmed),
    })
}

impl MapTarget {
    /// Human-readable display string (`\\server\share\rest` or local folder path).
    pub fn display(&self) -> String {
        match self {
            Self::Local { path } => path.to_string_lossy().into_owned(),
            Self::Smb { server, share, rest } => {
                let mut parts = Vec::with_capacity(2 + rest.len());
                parts.push(server.as_str());
                parts.push(share.as_str());
                for r in rest {
                    parts.push(r.as_str());
                }
                format!("\\\\{}", parts.join("\\"))
            }
        }
    }

    /// Canonical key stored in the `letters` table (`map:<path>` or `//server/share[/rest]`).
    pub fn key(&self) -> String {
        match self {
            Self::Local { path } => format!("map:{}", path.to_string_lossy()),
            Self::Smb { server, share, rest } => {
                if rest.is_empty() {
                    format!("//{server}/{share}")
                } else {
                    format!("//{server}/{share}/{}", rest.join("/"))
                }
            }
        }
    }

    /// Base GVfs SMB share URI (`smb://server/share/`), or `None` for local folders.
    pub fn uri(&self) -> Option<String> {
        match self {
            Self::Local { .. } => None,
            Self::Smb { server, share, .. } => Some(format!(
                "smb://{}/{}/",
                percent_encode_segment(server),
                percent_encode_segment(share)
            )),
        }
    }

    /// Full SMB URI including optional subfolder segments.
    #[allow(dead_code)]
    pub fn full_uri(&self) -> Option<String> {
        match self {
            Self::Local { .. } => None,
            Self::Smb { server, share, rest } => {
                let base = format!(
                    "smb://{}/{}/",
                    percent_encode_segment(server),
                    percent_encode_segment(share)
                );
                if rest.is_empty() {
                    Some(base)
                } else {
                    let tail: Vec<String> = rest.iter().map(|s| percent_encode_segment(s)).collect();
                    Some(format!("{base}{}", tail.join("/")))
                }
            }
        }
    }

    pub fn is_smb(&self) -> bool {
        matches!(self, Self::Smb { .. })
    }
}

// ---------------------------------------------------------------------------
// GVfs FUSE & SMB Mount / Unmount
// ---------------------------------------------------------------------------

/// GVfs FUSE mount root (`$NFUA_EXPLORER_GVFS_DIR` for isolated tests, else `/run/user/<uid>/gvfs`).
pub fn gvfs_dir() -> PathBuf {
    if let Ok(d) = env::var("NFUA_EXPLORER_GVFS_DIR") {
        if !d.is_empty() {
            return PathBuf::from(d);
        }
    }
    let uid = unsafe { libc::geteuid() };
    PathBuf::from(format!("/run/user/{uid}/gvfs"))
}

/// Locate the GVfs FUSE directory for an SMB share if currently mounted.
pub fn fuse_path(target: &MapTarget) -> Option<PathBuf> {
    let MapTarget::Smb { server, share, .. } = target else {
        return None;
    };
    let dir = gvfs_dir();
    let want = format!("smb-share:server={server},share={share}").to_ascii_lowercase();
    let rd = fs::read_dir(&dir).ok()?;
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let nl = name.to_ascii_lowercase();
        if nl == want || nl.starts_with(&format!("{want},")) {
            return Some(dir.join(name));
        }
    }
    None
}

/// True when `gio mount` output indicates the share requires authentication.
pub fn wants_credentials(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    for tok in [
        "password",
        "permission denied",
        "access denied",
        "logon failure",
        "authenticat",
        "credential",
        "nt_status_access_denied",
        "nt_status_logon_failure",
    ] {
        if lower.contains(tok) {
            return true;
        }
    }
    for line in output.lines() {
        let t = line.trim();
        let tl = t.to_ascii_lowercase();
        if tl == "authentication required"
            || tl.starts_with("user:")
            || tl.starts_with("user [")
            || tl.starts_with("domain:")
            || tl.starts_with("domain [")
            || tl.starts_with("password:")
            || tl.starts_with("password [")
        {
            return true;
        }
    }
    false
}

fn last_meaningful_line(stderr: &str, stdout: &str) -> String {
    let pick = |s: &str| -> Option<String> {
        s.lines()
            .map(str::trim)
            .rfind(|l| !l.is_empty() && !l.starts_with("Error creating proxy"))
            .map(|l| {
                if let Some(rest) = l.strip_prefix("gio: ") {
                    rest.split_once(": ").map(|(_, tail)| tail).unwrap_or(rest).to_string()
                } else {
                    l.to_string()
                }
            })
    };
    pick(stderr)
        .or_else(|| pick(stdout))
        .unwrap_or_else(|| "Could not connect.".into())
}

fn live_gio_blocked() -> bool {
    fs_ops::is_automated_session()
        && env::var_os("NFUA_EXPLORER_NETMOUNT").is_none()
        && env::var_os("NFUA_EXPLORER_ALLOW_LIVE_GIO").is_none()
}

fn run_mount_helper(uri: &str, creds: Option<&Credentials>) -> Option<Result<(i32, String, String), MapError>> {
    let payload = match creds {
        Some(c) => json!({
            "user": c.user,
            "domain": c.domain,
            "password": c.password,
            "remember": c.remember,
        })
        .to_string(),
        None => "{}".to_string(),
    };

    let mut cmd = if let Ok(helper) = env::var("NFUA_EXPLORER_NETMOUNT") {
        if !helper.is_empty() {
            if helper.ends_with(".py") {
                let mut c = Command::new("python3");
                c.arg(helper).arg(uri);
                c
            } else {
                let mut c = Command::new(helper);
                c.arg(uri);
                c
            }
        } else {
            let mut c = Command::new("python3");
            c.arg("-c").arg(EMBEDDED_GIO_HELPER).arg(uri);
            c
        }
    } else {
        let mut c = Command::new("python3");
        c.arg("-c").arg(EMBEDDED_GIO_HELPER).arg(uri);
        c
    };

    let mut child = match cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return None,
    };

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(payload.as_bytes());
    }
    match child.wait_with_output() {
        Ok(out) => {
            let code = out.status.code().unwrap_or(1);
            let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
            Some(Ok((code, stdout, stderr)))
        }
        Err(e) => Some(Err(MapError::Failed(format!("Mount helper failed: {e}")))),
    }
}

/// Mount a target (verifies directory for `Local`, mounts via GVfs/gio for `Smb`).
/// Returns the mounted local filesystem path (GVfs FUSE path for SMB shares).
pub fn mount_target(target: &MapTarget, creds: Option<&Credentials>) -> Result<PathBuf, MapError> {
    match target {
        MapTarget::Local { path } => {
            if path.is_dir() {
                Ok(path.clone())
            } else {
                Err(MapError::Failed(format!(
                    "The folder {} does not exist.",
                    path.display()
                )))
            }
        }
        MapTarget::Smb { rest, .. } => {
            let join_rest = |base: PathBuf| -> PathBuf {
                let mut p = base;
                for seg in rest {
                    p.push(seg);
                }
                p
            };

            if let Some(existing) = fuse_path(target) {
                return Ok(join_rest(existing));
            }

            if live_gio_blocked() {
                return Err(MapError::Failed(
                    "Network mounting is disabled in test/automation mode.".into(),
                ));
            }

            let uri = target
                .uri()
                .ok_or_else(|| MapError::Failed("Invalid network share address.".into()))?;

            let mut used_gio = false;
            let (code, stdout, stderr) = match run_mount_helper(&uri, creds) {
                Some(Ok((c, out, err))) if c != NO_BINDINGS_CODE => (c, out, err),
                Some(Err(e)) => return Err(e),
                _ => {
                    if creds.is_some() {
                        return Err(MapError::Failed(
                            "Signing in to a share requires Python GObject bindings (python3-gi)."
                                .into(),
                        ));
                    }
                    used_gio = true;
                    let out = Command::new("gio")
                        .args(["mount", "--", &uri])
                        .env("LC_ALL", "C.UTF-8")
                        .env_remove("LANGUAGE")
                        .env_remove("LC_MESSAGES")
                        .stdin(Stdio::null())
                        .output()
                        .map_err(|_| MapError::Failed("The gio program is not installed.".into()))?;
                    (
                        out.status.code().unwrap_or(1),
                        String::from_utf8_lossy(&out.stdout).into_owned(),
                        String::from_utf8_lossy(&out.stderr).into_owned(),
                    )
                }
            };

            if code != 0 {
                let whole = format!("{stdout}\n{stderr}");
                let err_line = last_meaningful_line(&stderr, &stdout);
                if !whole.to_ascii_lowercase().contains("already mounted") {
                    if !used_gio && code == NEEDS_CREDENTIALS_CODE {
                        return Err(MapError::NeedsCredentials(err_line));
                    }
                    if wants_credentials(&whole) {
                        return Err(MapError::NeedsCredentials(if err_line.is_empty() {
                            ASKS_MSG.into()
                        } else {
                            err_line
                        }));
                    }
                    return Err(MapError::Failed(err_line));
                }
            }

            for _ in 0..50 {
                if let Some(p) = fuse_path(target) {
                    return Ok(join_rest(p));
                }
                thread::sleep(Duration::from_millis(100));
            }

            Err(MapError::Failed(
                "The share mounted, but GVfs FUSE path did not appear.".into(),
            ))
        }
    }
}

/// Unmount a mapped target (no-op for local folder mappings; runs `gio mount -u` for SMB).
pub fn unmount_target(target: &MapTarget) -> Result<(), String> {
    let MapTarget::Smb { .. } = target else {
        return Ok(());
    };
    if live_gio_blocked() {
        return Ok(());
    }
    let Some(uri) = target.uri() else {
        return Ok(());
    };
    let out = Command::new("gio")
        .args(["mount", "-u", "--", &uri])
        .stdin(Stdio::null())
        .output()
        .map_err(|_| "The gio program is not installed.".to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let msg = last_meaningful_line(&stderr, &stdout);
        if msg.to_ascii_lowercase().contains("not mounted") {
            Ok(())
        } else {
            Err(msg)
        }
    }
}

// ---------------------------------------------------------------------------
// Drive Letter Allocation & Mapping Table Mutations
// ---------------------------------------------------------------------------

/// Available drive letters from `Z:` down to `A:`, always skipping `C:` and any letter in `used`.
pub fn free_letters_descending(used: &HashSet<String>) -> Vec<String> {
    ('A'..='Z')
        .rev()
        .filter(|&c| c != 'C')
        .map(|c| c.to_string())
        .filter(|s| !used.contains(s))
        .collect()
}

/// Available drive letters (`Z:` down to `A:`) given the current local & network drives.
pub fn available_letters(local: &[DriveInfo], network: &[DriveInfo]) -> Vec<String> {
    let mut used: HashSet<String> = HashSet::new();
    used.insert("C".into());
    for d in local.iter().chain(network.iter()) {
        if let Some(ref l) = d.letter {
            used.insert(l.to_ascii_uppercase());
        }
    }
    free_letters_descending(&used)
}

fn normalize_letter(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches(':').to_ascii_uppercase();
    let mut chars = trimmed.chars();
    let Some(ch) = chars.next() else {
        return Err("Missing drive letter.".into());
    };
    if chars.next().is_some() || !ch.is_ascii_alphabetic() {
        return Err(format!("Invalid drive letter: {raw}"));
    }
    if ch == 'C' {
        return Err("Drive letter C: is reserved for the system drive.".into());
    }
    Ok(ch.to_string())
}

/// Add or update a mapped drive entry and assign its drive letter (`Z:` down to `A:` when `letter` is `None`).
/// Returns `Ok((key, assigned_letter))`.
pub fn add_mapping(
    mapped: &mut Vec<MappedEntry>,
    letters: &mut HashMap<String, String>,
    letter: Option<&str>,
    target_text: &str,
    reconnect: bool,
) -> Result<(String, String), String> {
    let t = parse_target(target_text).ok_or_else(|| {
        format!("'{target_text}' can't be found. Check the spelling and try again.")
    })?;
    let key = t.key();

    let assigned = match letter {
        Some(raw) if !raw.trim().is_empty() => normalize_letter(raw)?,
        _ => {
            let mut used: HashSet<String> = HashSet::new();
            used.insert("C".into());
            for (k, v) in letters.iter() {
                if k != &key && v != "-" {
                    used.insert(v.to_ascii_uppercase());
                }
            }
            free_letters_descending(&used)
                .into_iter()
                .next()
                .ok_or_else(|| "Every drive letter is in use.".to_string())?
        }
    };

    // Move the letter away from any other drive key (never touching "/")
    let stale_keys: Vec<String> = letters
        .iter()
        .filter(|(k, v)| k.as_str() != "/" && k.as_str() != key.as_str() && v.eq_ignore_ascii_case(&assigned))
        .map(|(k, _)| k.clone())
        .collect();
    for k in stale_keys {
        letters.remove(&k);
    }
    letters.insert(key.clone(), assigned.clone());

    let key_lower = key.to_ascii_lowercase();
    mapped.retain(|m| {
        target_of(&m.target)
            .map(|old| {
                if old.is_smb() && t.is_smb() {
                    old.key().to_ascii_lowercase() != key_lower
                } else {
                    old.key() != key
                }
            })
            .unwrap_or(true)
    });
    mapped.push(MappedEntry {
        target: t.display(),
        reconnect,
    });

    Ok((key, assigned))
}

/// Remove a mapped drive by key, freeing its letter, and return the removed `MapTarget` if found.
pub fn remove_mapping(
    mapped: &mut Vec<MappedEntry>,
    letters: &mut HashMap<String, String>,
    key: &str,
) -> Option<MapTarget> {
    let key_lower = key.to_ascii_lowercase();
    let mut removed: Option<MapTarget> = None;
    mapped.retain(|m| {
        if let Some(t) = target_of(&m.target) {
            let tk = t.key();
            let matches = if t.is_smb() {
                tk.to_ascii_lowercase() == key_lower
            } else {
                tk == key
            };
            if matches {
                removed = Some(t);
                return false;
            }
        }
        true
    });
    letters.remove(key);
    if let Some(ref t) = removed {
        letters.remove(&t.key());
    }
    removed
}

/// Update `map_history` (most-recent-first, deduplicated, max 10 entries).
pub fn push_history(history: &mut Vec<String>, display_target: &str) {
    let trimmed = display_target.trim();
    if trimmed.is_empty() {
        return;
    }
    history.retain(|h| h != trimmed);
    history.insert(0, trimmed.to_string());
    history.truncate(10);
}

// ---------------------------------------------------------------------------
// Config JSON Serialization (1:1 with Python `config.json`)
// ---------------------------------------------------------------------------

pub fn load_mapped_from_map(map: &Map<String, Value>) -> Vec<MappedEntry> {
    map.get("mapped")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    let obj = v.as_object()?;
                    let target = obj.get("target")?.as_str()?.trim().to_string();
                    if target.is_empty() || target_of(&target).is_none() {
                        return None;
                    }
                    let reconnect = obj.get("reconnect").and_then(Value::as_bool).unwrap_or(true);
                    Some(MappedEntry { target, reconnect })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn mapped_to_json(mapped: &[MappedEntry]) -> Value {
    Value::Array(
        mapped
            .iter()
            .map(|m| {
                json!({
                    "target": m.target,
                    "reconnect": m.reconnect,
                })
            })
            .collect(),
    )
}

pub fn load_history_from_map(map: &Map<String, Value>) -> Vec<String> {
    map.get("map_history")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .take(10)
                .collect()
        })
        .unwrap_or_default()
}

pub fn history_to_json(history: &[String]) -> Value {
    Value::Array(history.iter().map(|s| Value::String(s.clone())).collect())
}

/// Persist `mapped`, `letters`, and `map_history` into `config.json` atomically without clobbering other keys.
pub fn save_mapped_config(
    cfg_path: &Path,
    mapped: &[MappedEntry],
    letters: &HashMap<String, String>,
    map_history: &[String],
) -> Result<(), String> {
    let mut lmap = Map::new();
    for (k, v) in letters {
        lmap.insert(k.clone(), Value::String(v.clone()));
    }
    let mut changes = Map::new();
    changes.insert("mapped".into(), mapped_to_json(mapped));
    changes.insert("letters".into(), Value::Object(lmap));
    changes.insert("map_history".into(), history_to_json(map_history));
    config::merge_write(cfg_path, &changes, &[], true)
        .map(|_| ())
        .map_err(|e| format!("save config: {e}"))
}

/// Read `mapped`, `letters`, and `map_history` from a `config.json` path.
#[allow(dead_code)]
pub fn load_mapped_config(
    cfg_path: &Path,
) -> (Vec<MappedEntry>, HashMap<String, String>, Vec<String>) {
    let map = config::read(cfg_path);
    let mapped = load_mapped_from_map(&map);
    let mut letters = HashMap::new();
    letters.insert("/".into(), "C".into());
    if let Some(obj) = map.get("letters").and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                letters.insert(k.clone(), s.to_string());
            }
        }
    }
    let history = load_history_from_map(&map);
    (mapped, letters, history)
}

// ---------------------------------------------------------------------------
// Drive List Integration & Startup Reconnect
// ---------------------------------------------------------------------------

/// Convert configured `mapped` entries into `DriveInfo` items for This PC's
/// `"Network locations"` section and the left navigation pane.
///
/// Any SMB share already present in `existing_network` (e.g. via `/etc/fstab`)
/// is tagged with `mapped_target` instead of duplicated.
pub fn append_mapped_drives(
    mapped: &[MappedEntry],
    hosts: &HashMap<String, String>,
    existing_local: &[DriveInfo],
    existing_network: &mut Vec<DriveInfo>,
) {
    let mut known_local: HashSet<String> = existing_local
        .iter()
        .map(|d| d.key.to_ascii_lowercase())
        .collect();
    let mut known_net_idx: HashMap<String, usize> = HashMap::new();
    for (idx, d) in existing_network.iter().enumerate() {
        known_net_idx.insert(d.key.to_ascii_lowercase(), idx);
    }

    for entry in mapped {
        let Some(t) = target_of(&entry.target) else {
            continue;
        };
        let key = t.key();
        let key_l = key.to_ascii_lowercase();

        if let Some(&idx) = known_net_idx.get(&key_l) {
            existing_network[idx].mapped_target = Some(entry.target.clone());
            continue;
        }
        if known_local.contains(&key_l) {
            continue;
        }
        known_local.insert(key_l.clone());

        match t {
            MapTarget::Local { ref path } => {
                let exists = path.is_dir();
                let st = if exists { fs_ops::statvfs_path(path) } else { None };
                let label = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| path.to_string_lossy().into_owned());
                existing_network.push(DriveInfo {
                    key,
                    label,
                    name: String::new(),
                    letter: None,
                    mount_point: Some(path.clone()),
                    dev: String::new(),
                    fs_type: "Folder".into(),
                    kind: if exists { "net".into() } else { "disconnected".into() },
                    total_bytes: st.map(|x| x.0),
                    free_bytes: st.map(|x| x.1),
                    mounted: exists,
                    network: true,
                    encrypted: false,
                    locked: false,
                    enc_type: String::new(),
                    clear_key: false,
                    host: String::new(),
                    mapped_target: Some(entry.target.clone()),
                });
            }
            MapTarget::Smb {
                ref server,
                ref share,
                ref rest,
            } => {
                let fp = fuse_path(&t);
                let mp = fp.map(|base| {
                    let mut p = base;
                    for seg in rest {
                        p.push(seg);
                    }
                    p
                });
                let st = mp.as_deref().and_then(fs_ops::statvfs_path);
                let mounted = mp.is_some();
                let label = rest
                    .last()
                    .cloned()
                    .unwrap_or_else(|| share.clone());
                let host_disp = hosts
                    .get(server)
                    .cloned()
                    .unwrap_or_else(|| server.clone());
                existing_network.push(DriveInfo {
                    key: key.clone(),
                    label,
                    name: String::new(),
                    letter: None,
                    mount_point: mp,
                    dev: key,
                    fs_type: "SMB".into(),
                    kind: if mounted { "net".into() } else { "disconnected".into() },
                    total_bytes: st.map(|x| x.0),
                    free_bytes: st.map(|x| x.1),
                    mounted,
                    network: true,
                    encrypted: false,
                    locked: false,
                    enc_type: String::new(),
                    clear_key: false,
                    host: host_disp,
                    mapped_target: Some(entry.target.clone()),
                });
            }
        }
    }
}

/// Build display items for the `Disconnect Network Drives` dialog:
/// `(key, letter_col, target_col)`.
pub fn disconnect_dialog_items(
    mapped: &[MappedEntry],
    letters: &HashMap<String, String>,
) -> Vec<(String, String, String)> {
    mapped
        .iter()
        .filter_map(|m| {
            let t = target_of(&m.target)?;
            let key = t.key();
            let lt = letters
                .get(&key)
                .map(|l| format!("{l}:"))
                .unwrap_or_else(|| "?:".into());
            Some((key, lt, m.target.clone()))
        })
        .collect()
}

/// Spawn a non-blocking startup thread to reconnect SMB mappings marked `reconnect: true`.
/// Returns a completion flag that flips to `true` once done (or `None` when nothing needs reconnecting).
pub fn spawn_startup_reconnect(mapped: &[MappedEntry]) -> Option<Arc<AtomicBool>> {
    if live_gio_blocked() {
        return None;
    }
    let targets: Vec<MapTarget> = mapped
        .iter()
        .filter(|m| m.reconnect)
        .filter_map(|m| target_of(&m.target))
        .filter(|t| t.is_smb() && fuse_path(t).is_none())
        .collect();
    if targets.is_empty() {
        return None;
    }
    let done = Arc::new(AtomicBool::new(false));
    let done_bg = Arc::clone(&done);
    thread::spawn(move || {
        for t in targets {
            let _ = mount_target(&t, None);
        }
        done_bg.store(true, Ordering::Release);
    });
    Some(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_smb_unc_and_uri_normalization() {
        let t1 = parse_target(r"\\nas01\Media").expect("UNC share");
        assert_eq!(
            t1,
            MapTarget::Smb {
                server: "nas01".into(),
                share: "Media".into(),
                rest: vec![],
            }
        );
        assert_eq!(t1.display(), r"\\nas01\Media");
        assert_eq!(t1.key(), "//nas01/Media");
        assert_eq!(t1.uri().as_deref(), Some("smb://nas01/Media/"));

        let t2 = parse_target(r"\\192.0.2.50\PublicShare\Backups\2026").expect("UNC subfolder");
        assert_eq!(t2.display(), r"\\192.0.2.50\PublicShare\Backups\2026");
        assert_eq!(t2.key(), "//192.0.2.50/PublicShare/Backups/2026");
        assert_eq!(t2.uri().as_deref(), Some("smb://192.0.2.50/PublicShare/"));
        assert_eq!(
            t2.full_uri().as_deref(),
            Some("smb://192.0.2.50/PublicShare/Backups/2026")
        );

        let t3 = parse_target("smb://alice@nas01:445/Shared%20Docs/Reports").expect("smb URI");
        assert_eq!(t3.display(), r"\\nas01\Shared Docs\Reports");
        assert_eq!(t3.key(), "//nas01/Shared Docs/Reports");
        assert_eq!(t3.uri().as_deref(), Some("smb://nas01/Shared%20Docs/"));

        // Invalid targets rejected cleanly
        assert!(parse_target("").is_none());
        assert!(parse_target(r"\\onlyserver").is_none());
        assert!(parse_target("smb://onlyserver/").is_none());
        assert!(parse_target("http://example.com/share").is_none());
        assert!(parse_target("/nonexistent_dir_nfua_test_99999").is_none());
    }

    #[test]
    fn test_free_drive_letters_z_down_to_a_skips_used_and_c() {
        let mut used = HashSet::new();
        used.insert("Z".into());
        used.insert("Y".into());
        used.insert("D".into());
        let free = free_letters_descending(&used);
        assert_eq!(free.first().map(String::as_str), Some("X"));
        assert_eq!(free.last().map(String::as_str), Some("A"));
        assert!(!free.contains(&"C".to_string()));
        assert!(!free.contains(&"Z".to_string()));
        assert!(!free.contains(&"Y".to_string()));
        assert!(!free.contains(&"D".to_string()));
        assert!(free.contains(&"W".to_string()));
        assert!(free.contains(&"B".to_string()));
        assert_eq!(free.len(), 26 - 4); // C, D, Y, Z excluded
    }

    #[test]
    fn test_local_subst_map_persistence_roundtrip_and_disconnect() {
        let tmp = PathBuf::from(format!(
            "/tmp/nfua-rust-lab-netmap-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let folder_a = tmp.join("Projects");
        let folder_b = tmp.join("Archive Data");
        fs::create_dir_all(&folder_a).unwrap();
        fs::create_dir_all(&folder_b).unwrap();
        let cfg_file = tmp.join("config.json");

        // Pre-seed unrelated config key to confirm merge_write preserves it
        fs::write(&cfg_file, r#"{"show_hidden": true, "letters": {"/": "C"}}"#).unwrap();

        let mut mapped = Vec::new();
        let mut letters = HashMap::new();
        letters.insert("/".into(), "C".into());
        let mut history = Vec::new();

        // Auto-assign first local folder -> gets Z:
        let (k1, l1) = add_mapping(
            &mut mapped,
            &mut letters,
            None,
            &folder_a.to_string_lossy(),
            true,
        )
        .expect("map folder_a");
        assert_eq!(l1, "Z");
        assert_eq!(k1, format!("map:{}", folder_a.display()));
        push_history(&mut history, &folder_a.to_string_lossy());

        // Auto-assign second local folder -> skips Z:, gets Y:
        let (k2, l2) = add_mapping(
            &mut mapped,
            &mut letters,
            None,
            &folder_b.to_string_lossy(),
            false,
        )
        .expect("map folder_b");
        assert_eq!(l2, "Y");
        assert_eq!(k2, format!("map:{}", folder_b.display()));
        push_history(&mut history, &folder_b.to_string_lossy());

        // Persist and reload from config.json
        save_mapped_config(&cfg_file, &mapped, &letters, &history).expect("save");
        let raw_map = config::read(&cfg_file);
        assert_eq!(raw_map.get("show_hidden").and_then(Value::as_bool), Some(true));

        let (loaded_mapped, loaded_letters, loaded_hist) = load_mapped_config(&cfg_file);
        assert_eq!(loaded_mapped.len(), 2);
        assert_eq!(loaded_mapped[0].target, folder_a.to_string_lossy());
        assert!(loaded_mapped[0].reconnect);
        assert_eq!(loaded_mapped[1].target, folder_b.to_string_lossy());
        assert!(!loaded_mapped[1].reconnect);
        assert_eq!(loaded_letters.get(&k1).map(String::as_str), Some("Z"));
        assert_eq!(loaded_letters.get(&k2).map(String::as_str), Some("Y"));
        assert_eq!(loaded_hist[0], folder_b.to_string_lossy());

        // Verify mapped drives appear in Network locations with mapped_target set
        let mut net_drives = Vec::new();
        append_mapped_drives(&loaded_mapped, &HashMap::new(), &[], &mut net_drives);
        assert_eq!(net_drives.len(), 2);
        assert!(net_drives.iter().all(|d| d.network && d.mounted && d.mapped_target.is_some()));
        assert_eq!(net_drives[0].label, "Projects");
        assert_eq!(net_drives[0].icon_name(), "drive_net");

        // Disconnect first mapping -> letter Z freed, second remains
        let mut m2 = loaded_mapped;
        let mut l2_map = loaded_letters;
        let removed = remove_mapping(&mut m2, &mut l2_map, &k1);
        assert!(removed.is_some());
        assert_eq!(m2.len(), 1);
        assert!(!l2_map.contains_key(&k1));
        assert_eq!(l2_map.get(&k2).map(String::as_str), Some("Y"));

        save_mapped_config(&cfg_file, &m2, &l2_map, &loaded_hist).expect("save after disconnect");
        let (reloaded_m, reloaded_l, _) = load_mapped_config(&cfg_file);
        assert_eq!(reloaded_m.len(), 1);
        assert!(!reloaded_l.contains_key(&k1));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_wants_credentials_detection() {
        assert!(wants_credentials("Authentication Required\nUser [alice]: "));
        assert!(wants_credentials("gio: smb://nas/priv/: Permission denied"));
        assert!(wants_credentials("NT_STATUS_LOGON_FAILURE"));
        assert!(!wants_credentials("gio: smb://nas/share/: Location is already mounted"));
        assert!(!wants_credentials("Connection timed out"));
    }

    #[test]
    fn test_gvfs_fuse_lookup_and_sandbox_gate() {
        let tmp = PathBuf::from(format!(
            "/tmp/nfua-rust-lab-gvfs-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let share_dir = tmp.join("smb-share:server=nas01,share=media,user=alice");
        let sub_dir = share_dir.join("Movies");
        fs::create_dir_all(&sub_dir).unwrap();

        let prev_gvfs = env::var_os("NFUA_EXPLORER_GVFS_DIR");
        let prev_auto = env::var_os("NFUA_AUTOMATION");
        unsafe {
            env::set_var("NFUA_EXPLORER_GVFS_DIR", &tmp);
            env::set_var("NFUA_AUTOMATION", "1");
        }

        let t_mounted = parse_target(r"\\NAS01\Media\Movies").expect("parse mounted");
        assert_eq!(fuse_path(&t_mounted), Some(share_dir.clone()));
        assert_eq!(mount_target(&t_mounted, None), Ok(sub_dir.clone()));

        // Unmounted SMB share MUST NOT run live gio mount in test/automation mode
        let t_unmounted = parse_target(r"\\offline-host\Secret").expect("parse unmounted");
        assert_eq!(fuse_path(&t_unmounted), None);
        assert!(matches!(
            mount_target(&t_unmounted, None),
            Err(MapError::Failed(_))
        ));
        assert!(unmount_target(&t_unmounted).is_ok());

        unsafe {
            match prev_gvfs {
                Some(v) => env::set_var("NFUA_EXPLORER_GVFS_DIR", v),
                None => env::remove_var("NFUA_EXPLORER_GVFS_DIR"),
            }
            match prev_auto {
                Some(v) => env::set_var("NFUA_AUTOMATION", v),
                None => env::remove_var("NFUA_AUTOMATION"),
            }
        }
        let _ = fs::remove_dir_all(&tmp);
    }
}
