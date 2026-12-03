//! Service errors. On the wire they are `<interface>.Error.<Kind>`, the names the clients match.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The request itself is malformed or not allowed.
    Invalid,
    /// Polkit said no, or could not be asked.
    NotAuthorized,
    /// The user closed the password prompt.
    Dismissed,
    /// The caller runs inside an automation session.
    AutomationSession,
    /// A full-control request without the confirmation the red warning collects.
    NeedsConfirmation,
    /// The change would break the running session: never allowed.
    Blocked,
    /// The file changed since the client read it.
    Changed,
    /// Something is still using the device, or another job is running.
    Busy,
    /// The caller stopped its own job.
    Cancelled,
    /// Not enough free space.
    NoSpace,
    /// The thing asked for does not exist.
    NotFound,
    /// It exists but is incomplete, so it is never used.
    Damaged,
    /// System protection is switched off.
    ProtectionOff,
    /// The package manager would now remove or downgrade more than the user accepted.
    PlanChanged,
    /// This computer's layout does not allow it.
    Refused,
    /// Part of the wire contract, but not implemented by this helper yet.
    NotSupported,
    /// The change was tried and did not work (and was rolled back).
    Failed,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Invalid => "Invalid",
            Kind::NotAuthorized => "NotAuthorized",
            Kind::Dismissed => "Dismissed",
            Kind::AutomationSession => "AutomationSession",
            Kind::NeedsConfirmation => "NeedsConfirmation",
            Kind::Blocked => "Blocked",
            Kind::Changed => "Changed",
            Kind::Busy => "Busy",
            Kind::Cancelled => "Cancelled",
            Kind::NoSpace => "NoSpace",
            Kind::NotFound => "NotFound",
            Kind::Damaged => "Damaged",
            Kind::ProtectionOff => "ProtectionOff",
            Kind::PlanChanged => "PlanChanged",
            Kind::Refused => "Refused",
            Kind::NotSupported => "NotSupported",
            Kind::Failed => "Failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperError {
    pub kind: Kind,
    pub message: String,
}

pub type Result<T> = std::result::Result<T, HelperError>;

impl HelperError {
    pub fn new(kind: Kind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into() }
    }
    pub fn invalid(m: impl Into<String>) -> Self {
        Self::new(Kind::Invalid, m)
    }
    pub fn failed(m: impl Into<String>) -> Self {
        Self::new(Kind::Failed, m)
    }
    pub fn blocked(m: impl Into<String>) -> Self {
        Self::new(Kind::Blocked, m)
    }
}

impl fmt::Display for HelperError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind.name(), self.message)
    }
}

impl std::error::Error for HelperError {}
