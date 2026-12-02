//! Desktop notification sender mirroring `nfua_backup.notify`.

use std::env;
use std::path::PathBuf;
use std::process::Command;

use crate::conditions::which;
use crate::safety;
use crate::settings::{APP, DISPLAY_NAME};

pub fn send(summary: &str, body: &str, urgent: bool) -> bool {
    let cmd = if let Some(v) = env::var_os("NFUA_BACKUP_NOTIFY").filter(|v| !v.is_empty()) {
        PathBuf::from(v)
    } else if safety::in_harness() {
        return false;
    } else {
        match which("notify-send") {
            Some(b) => b,
            None => return false,
        }
    };
    let urgency = if urgent { "critical" } else { "normal" };
    Command::new(cmd)
        .args(["-a", DISPLAY_NAME, "-i", APP, "-u", urgency, summary, body])
        .output()
        .is_ok()
}
