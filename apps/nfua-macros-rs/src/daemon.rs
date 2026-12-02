//! Daemon lifecycle helpers: zero-idle enforcement, socket status, reload, stop, and start.
//!
//! 1:1 parity with `nfua_macros/daemon.py`.

use crate::gate;
use crate::guard;
use crate::model::{self, Rule};
use crate::store;
use crate::watcher::{self, WatcherConfig};
use nfua_common_rs::ipc::{self, AskResult, InstanceLock};
use nfua_common_rs::paths;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

pub fn socket_path() -> PathBuf {
    ipc::socket_path(model::APP, true)
}

pub fn daemon_lock_path() -> PathBuf {
    let uid = paths::real_uid();
    let disp = ipc::display_id(None);
    paths::runtime_dir().join(format!("{}-{uid}-{disp}.lock", model::APP))
}

/// Query the running watcher daemon if present; returns parsed JSON object or `None`.
pub fn query_status(timeout: Duration) -> Option<Value> {
    match ipc::ask(&socket_path(), "STATUS", timeout) {
        AskResult::Reply(raw) if raw.starts_with('{') => serde_json::from_str(&raw).ok(),
        _ => None,
    }
}

/// Ask a running daemon to reload rules (returns reply string or `None` if not running).
pub fn reload_daemon(timeout: Duration) -> Option<String> {
    match ipc::ask(&socket_path(), "RELOAD", timeout) {
        AskResult::Reply(r) => Some(r),
        _ => None,
    }
}

/// Ask a running daemon to stop cleanly (returns reply string or `None` if not running).
pub fn stop_daemon(timeout: Duration) -> Option<String> {
    match ipc::ask(&socket_path(), "STOP", timeout) {
        AskResult::Reply(r) => Some(r),
        _ => None,
    }
}

/// Start `nfua-macros --daemon` in the background if rules are enabled and not already running.
pub fn spawn_daemon_if_needed() -> bool {
    let rules = store::load_rules(None, None);
    if !rules.iter().any(Rule::enabled) {
        return false;
    }
    let (ok, _) = gate::writes_allowed(None, true);
    if !ok {
        return false;
    }
    if query_status(Duration::from_millis(500)).is_some() {
        let _ = reload_daemon(Duration::from_secs(1));
        return true;
    }
    let mut cmd = nfua_common_rs::paths::self_command(model::APP);
    cmd.arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    nfua_common_rs::paths::spawn_reaped(&mut cmd).is_ok()
}

/// Run the watcher daemon in the foreground; returns exit code (0 on zero-idle or clean stop).
pub fn run_daemon(
    display: Option<String>,
    rules_file: Option<&Path>,
    gamemode_file: Option<&Path>,
    sock_path: Option<PathBuf>,
) -> i32 {
    let rpath = rules_file
        .map(Path::to_path_buf)
        .unwrap_or_else(|| store::rules_path(None));
    let rules = store::load_rules(Some(&rpath), None);
    if !rules.iter().any(Rule::enabled) {
        return 0;
    }
    if let Err(why) = gate::require_write(None, true) {
        eprintln!("{}: refused: {why}", model::APP);
        return 1;
    }
    let lock_path = daemon_lock_path();
    let _lock = match InstanceLock::acquire_at(&lock_path, Duration::from_millis(60)) {
        Ok(Some(l)) => l,
        Ok(None) => {
            let _ = reload_daemon(Duration::from_secs(1));
            return 0;
        }
        Err(e) => {
            eprintln!("{}: lock error: {e}", model::APP);
            return 1;
        }
    };

    let cfg = WatcherConfig {
        display,
        socket_path: sock_path.unwrap_or_else(socket_path),
        rules_file: rpath,
        gamemode_file: gamemode_file
            .map(Path::to_path_buf)
            .unwrap_or_else(guard::gamemode_state_path),
    };
    match watcher::run_watcher(cfg) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{}: {e}", model::APP);
            1
        }
    }
}
