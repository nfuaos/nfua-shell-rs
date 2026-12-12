//! Encrypted backup password storage via `secret-tool` (or `$NFUA_BACKUP_SECRET_TOOL`)
//! mirroring `nfua_backup.keyring`.

use std::env;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use crate::conditions::which;
use crate::safety;
use crate::secret::Secret;
use crate::settings::{APP, DISPLAY_NAME};

pub fn tool() -> Result<PathBuf, String> {
    if let Some(v) = env::var_os("NFUA_BACKUP_SECRET_TOOL").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(v));
    }
    if safety::in_harness() {
        return Err(
            "test harness without a stand-in keyring: the real keyring is never used".to_string(),
        );
    }
    which("secret-tool").ok_or_else(|| {
        "secret-tool is not installed. Install the libsecret-tools package so the password can be kept in the keyring."
            .to_string()
    })
}

/// Longest password read back from the keyring.
const MAX_SECRET_BYTES: usize = 1024 * 1024;

/// Look up password for repository `key`; returns `Ok(None)` when absent.
///
/// The answer is read straight into a [`Secret`], never into an ordinary growing buffer.
pub fn lookup(key: &str) -> Result<Option<Secret>, String> {
    let bin = tool()?;
    let mut child = Command::new(bin)
        .args(["lookup", "application", APP, "repository", key])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let read = match child.stdout.take() {
        Some(mut out) => Secret::read_from(&mut out, MAX_SECRET_BYTES),
        None => Ok(Secret::new()),
    };
    let status = child.wait().map_err(|e| e.to_string())?;
    let pw = read.map_err(|e| e.to_string())?;
    if !status.success() {
        return Ok(None);
    }
    Ok((!pw.is_empty()).then_some(pw))
}

/// Store password for repository `key` in the keyring.
pub fn store(key: &str, password: &str, label: Option<&str>) -> Result<(), String> {
    safety::require()?;
    if password.is_empty() {
        return Err("an empty password is not allowed".to_string());
    }
    let bin = tool()?;
    let lbl = label
        .map(String::from)
        .unwrap_or_else(|| format!("{DISPLAY_NAME}: encrypted backup"));
    let mut child = Command::new(bin)
        .args([
            "store",
            "--label",
            &lbl,
            "application",
            APP,
            "repository",
            key,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        if let Err(e) = stdin.write_all(password.as_bytes()) {
            // Reap the helper on a broken pipe too, so no zombie is left behind.
            drop(stdin);
            let _ = child.kill();
            let _ = child.wait();
            return Err(e.to_string());
        }
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            "the keyring refused the password".to_string()
        } else {
            err
        });
    }
    Ok(())
}

/// Clear stored password for repository `key`.
#[allow(dead_code)]
pub fn clear(key: &str) -> Result<(), String> {
    safety::require()?;
    let bin = tool()?;
    Command::new(bin)
        .args(["clear", "application", APP, "repository", key])
        .output()
        .map_err(|e| e.to_string())?;
    Ok(())
}
