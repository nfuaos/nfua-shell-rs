//! Automation and read-only session gate mirroring `nfua_studio/gate.py`.

use nfua_common_rs::{i18n, paths};
use std::env;
use std::fmt;

pub const AUTOMATION_GATE: &str =
    "Read-only in an automation session: the icon choices are changed only by the user (nothing was saved).";

#[derive(Debug, Clone)]
pub struct Refused(pub String);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// Returns `None` when writes are allowed, or a plain human reason why they are refused.
pub fn gate_reason() -> Option<String> {
    if paths::in_automation() {
        return Some(i18n::tr(AUTOMATION_GATE).to_string());
    }
    if env::var("NFUA_STUDIO_READONLY")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        return Some(
            i18n::tr("Read-only mode ($NFUA_STUDIO_READONLY): nothing is saved.").to_string(),
        );
    }
    None
}

/// Fail with [`Refused`] if writes are gated.
pub fn check() -> Result<(), Refused> {
    if let Some(why) = gate_reason() {
        Err(Refused(why))
    } else {
        Ok(())
    }
}
