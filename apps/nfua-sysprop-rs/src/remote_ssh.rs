//! Remote tab, "Remote Desktop & SSH" card: the "Enable SSH access (port 22)" checkbox, its
//! enable / disable flows, the port 22/tcp status line and the card layout.
//!
//! Everything here is pure (state -> checkbox / plan / rects) except [`enable_access`] and
//! [`disable_access`], which only change the system through the [`PkgOps`] / [`SshOps`] /
//! [`FirewallOps`] traits and refuse whenever the read-only gate is set (automation session,
//! test harness, `$NFUA_SYSPROP_READONLY`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ssh_firewall::{self, FirewallOps, FwStep};
use crate::sysinfo::ClassicRemoteState;
use crate::widgets::{spx, Rect};

/// Distribution package that provides the SSH server.
pub const SSH_PACKAGE: &str = "openssh-server";
/// Main SSH server unit (`ssh.service` on Debian / Ubuntu).
pub const SSH_SERVICE: &str = "ssh.service";
/// Socket-activation unit; turning SSH off stops it too so a new connection cannot respawn the
/// server.
pub const SSH_SOCKET: &str = "ssh.socket";

// ---------------------------------------------------------------------------
// Checkbox: Enable SSH access (port 22)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessAction {
    /// Install `openssh-server` if missing, enable + start the server, open 22/tcp in the
    /// firewall when it is on.
    Enable,
    /// Stop + disable the server (and its socket), remove the 22/tcp rule we added.
    Disable,
}

/// The server answers now: the service runs or the socket listens.
pub fn serving(ssh: &ClassicRemoteState) -> bool {
    matches!(ssh.state.as_str(), "running" | "listening")
}

/// The checkbox is ticked iff the server is installed and its service or socket is enabled or
/// active.
pub fn access_on(ssh: &ClassicRemoteState) -> bool {
    ssh.installed && (ssh.service_enabled || ssh.socket_enabled || ssh.socket_active || serving(ssh))
}

/// What a click does now.
pub fn click_action(ssh: &ClassicRemoteState) -> AccessAction {
    if access_on(ssh) {
        AccessAction::Disable
    } else {
        AccessAction::Enable
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SshCheckbox {
    pub checked: bool,
    pub enabled: bool,
}

/// `pkg_helper`: the package helper (`io.github.nfuaos.Install1`) is on the system bus, so a
/// missing server can be installed from here. `busy`: the job running from this window shows
/// its target state, greyed out.
pub fn ssh_checkbox(ssh: &ClassicRemoteState, pkg_helper: bool, gate: Option<&str>, busy: Option<AccessAction>) -> SshCheckbox {
    if let Some(a) = busy {
        return SshCheckbox { checked: a == AccessAction::Enable, enabled: false };
    }
    let checked = access_on(ssh);
    SshCheckbox { checked, enabled: gate.is_none() && (checked || ssh.installed || pkg_helper) }
}

/// The systemd calls the flows need (system bus; polkit asks for the password). `start` and
/// `stop` return only once the job finished and the unit really is up or down (bounded wait).
pub trait SshOps {
    fn enable(&self, unit: &str) -> Result<(), PkgError>;
    fn disable(&self, unit: &str) -> Result<(), PkgError>;
    fn start(&self, unit: &str) -> Result<(), PkgError>;
    fn stop(&self, unit: &str) -> Result<(), PkgError>;
}

/// One systemd change on a unit (the steps of "Disable", and how a failed "Enable" is undone).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnitStep {
    Stop(String),
    Disable(String),
}

impl UnitStep {
    fn text(&self) -> String {
        match self {
            Self::Stop(u) => format!("stop {u}"),
            Self::Disable(u) => format!("disable {u}"),
        }
    }
}

/// What to take back after the start part of "Enable" failed: stop the unit this run tried to
/// start (it may still be starting or restarting), then disable the unit file this run enabled.
/// Nothing this run did not change is touched.
pub fn undo_plan(enabled: Option<&str>, started: Option<&str>) -> Vec<UnitStep> {
    let mut out = Vec::new();
    if let Some(u) = started {
        out.push(UnitStep::Stop(u.to_string()));
    }
    if let Some(u) = enabled {
        out.push(UnitStep::Disable(u.to_string()));
    }
    out
}

/// Message when the password window closed after some steps ran and were taken back.
pub const ENABLE_INTERRUPTED: &str = "The password window was closed, so SSH access was not turned on. Nothing was left changed.";
/// Message when taking back the earlier steps failed too.
pub const UNDO_FAILED: &str = "SSH access could not be turned on, and the steps already done could not all be undone. Check the SSH server in Services.";
/// Message when the password window closed part-way through turning SSH off.
pub const DISABLE_INTERRUPTED: &str = "The password window was closed part-way: SSH access is only partly off. Click the checkbox again to finish.";
/// The server did not stay up after its start.
pub const NOT_SERVING: &str = "The SSH server is not running after the start.";

/// The error a failed "Enable" reports after `undo` ran (`undo_failed`: the steps that could not
/// be taken back, with their errors). A closed password dialog with nothing to undo stays
/// silent; with everything undone it becomes a quiet note (`Interrupted`).
pub fn enable_failure(err: PkgError, undo: &[UnitStep], undo_failed: &[String]) -> PkgError {
    if !undo_failed.is_empty() {
        let mut tail = vec![format!("{} ({})", err.message, err.kind)];
        tail.extend(err.tail);
        tail.extend(undo_failed.iter().map(|l| format!("Could not undo: {l}")));
        return PkgError { kind: "Failed".into(), message: UNDO_FAILED.into(), tail };
    }
    if err.dismissed() && !undo.is_empty() {
        return PkgError::new("Interrupted", ENABLE_INTERRUPTED);
    }
    err
}

/// The error a failed "Disable" reports when `done` steps already ran before it.
pub fn disable_failure(err: PkgError, done: &[String]) -> PkgError {
    if done.is_empty() {
        return err;
    }
    if err.dismissed() {
        return PkgError { kind: "Interrupted".into(), message: DISABLE_INTERRUPTED.into(), tail: Vec::new() };
    }
    let mut out = err;
    out.tail.push(format!("Already done: {}", done.join(", ")));
    out
}

/// The SSH service unit systemd knows (`ssh.service`, or `sshd.service` elsewhere).
fn service_unit(ssh: &ClassicRemoteState) -> &str {
    if ssh.unit.ends_with(".service") {
        &ssh.unit
    } else {
        SSH_SERVICE
    }
}

/// Where a job started from the Remote tab is (shown in the status line).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AccessStage {
    /// Waiting for the administrator password.
    Authorizing,
    /// The helper works out what will change.
    Checking,
    Refreshing,
    Downloading(f64),
    Installing(f64),
    /// Enabling + starting the server.
    StartingService,
    /// Opening 22/tcp in the firewall.
    OpeningPort,
    /// Stopping + disabling the server.
    StoppingService,
    /// Removing our 22/tcp rule.
    ClosingPort,
}

impl AccessStage {
    /// From a helper `Progress` signal (`phase`, `percent`).
    pub fn from_helper(phase: &str, percent: f64) -> Self {
        let p = if percent.is_finite() { percent.clamp(0.0, 100.0) } else { 0.0 };
        match phase {
            "authorize" => Self::Authorizing,
            "download" => Self::Downloading(p),
            "install" | "done" => Self::Installing(p),
            "refresh" => Self::Refreshing,
            _ => Self::Checking,
        }
    }

    /// English status text (translated by `i18n::ssh_access_status`).
    pub fn text(&self) -> (&'static str, Option<u32>) {
        match *self {
            Self::Authorizing => ("Waiting for the administrator password...", None),
            Self::Checking => ("Preparing the installation...", None),
            Self::Refreshing => ("Refreshing the package lists...", None),
            Self::Downloading(p) => ("Downloading... {0}%", Some(p.round() as u32)),
            Self::Installing(p) => ("Installing... {0}%", Some(p.round() as u32)),
            Self::StartingService => ("Starting the SSH server...", None),
            Self::OpeningPort => ("Opening port 22/tcp in the firewall...", None),
            Self::StoppingService => ("Stopping the SSH server...", None),
            Self::ClosingPort => ("Removing the firewall rule for port 22/tcp...", None),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessOutcome {
    pub action: AccessAction,
    /// `openssh-server` was installed by this run.
    pub installed: bool,
    /// systemd units were changed (enabled / started, or stopped / disabled).
    pub units_changed: bool,
    pub firewall: FwStep,
    /// The firewall keeps SSH blocked on the current (public) network.
    pub blocked_here: bool,
}

/// Package changes, through the root package helper (polkit asks for the password).
pub trait PkgOps {
    /// Install `pkg`; `progress` gets the helper's (`phase`, `percent`) updates.
    fn install(&self, pkg: &str, progress: &mut dyn FnMut(&str, f64)) -> Result<(), PkgError>;
    /// Refresh the package lists.
    fn refresh(&self, progress: &mut dyn FnMut(&str, f64)) -> Result<(), PkgError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PkgError {
    /// Helper error kind (`NotAuthorized`, `Dismissed`, `Busy`, ...) or `Failed` for a job that
    /// ran and failed.
    pub kind: String,
    pub message: String,
    /// Last lines of the package manager output.
    pub tail: Vec<String>,
}

impl PkgError {
    pub fn new(kind: &str, message: impl Into<String>) -> Self {
        Self { kind: kind.into(), message: message.into(), tail: Vec::new() }
    }

    /// The user closed the password dialog: not an error worth a dialog.
    pub fn dismissed(&self) -> bool {
        matches!(self.kind.as_str(), "Dismissed" | "NotAuthorized" | "Cancelled")
    }

    /// The download failed the way stale package lists make it fail (404 on an old version).
    pub fn stale_lists(&self) -> bool {
        self.kind == "Failed"
            && self.tail.iter().chain(std::iter::once(&self.message)).any(|l| {
                l.contains("Failed to fetch")
                    || l.contains("Unable to fetch some archives")
                    || l.contains("404  Not Found")
                    || l.contains("Unable to locate package")
                    || l.contains("has no installation candidate")
            })
    }

    pub fn display(&self) -> String {
        let mut out = self.message.clone();
        let tail: Vec<&String> = self.tail.iter().filter(|l| !l.trim().is_empty()).collect();
        if !tail.is_empty() {
            out.push_str("\n\n");
            let from = tail.len().saturating_sub(6);
            out.push_str(&tail[from..].iter().map(|l| l.trim()).collect::<Vec<_>>().join("\n"));
        }
        out
    }
}

/// The clients a flow works through. `lan_iface`: the default-route interface (decides which
/// network types the firewall rule covers).
pub struct Clients<'a> {
    pub pkg: &'a dyn PkgOps,
    pub ops: &'a dyn SshOps,
    pub fw: &'a dyn FirewallOps,
    pub state: &'a dyn Fn() -> ClassicRemoteState,
    pub lan_iface: Option<&'a str>,
}

fn refuse(gate: Option<&str>, confirmed: bool, what: &str) -> Result<(), PkgError> {
    if let Some(g) = gate {
        return Err(PkgError::new("AutomationSession", g));
    }
    if !confirmed {
        return Err(PkgError::new("Refused", format!("{what} requires confirmation.")));
    }
    Ok(())
}

/// Turn SSH access on: refuses under the gate or without the user's confirmation; installs
/// `openssh-server` when missing (once more after a list refresh when the lists were stale);
/// enables + starts the server unless its service or socket already starts at boot and answers;
/// waits until it really runs; only then opens 22/tcp to the local network when the firewall is
/// on. When the start fails, what this run enabled or started is taken back and the firewall is
/// not touched. A firewall problem does not undo SSH: it comes back in
/// [`AccessOutcome::firewall`].
pub fn enable_access(
    gate: Option<&str>,
    confirmed: bool,
    c: &Clients<'_>,
    stage: &mut dyn FnMut(AccessStage),
) -> Result<AccessOutcome, PkgError> {
    refuse(gate, confirmed, "Turning on SSH access")?;
    let mut installed = false;
    if !(c.state)().installed {
        stage(AccessStage::Authorizing);
        let mut fwd = |phase: &str, pct: f64| stage(AccessStage::from_helper(phase, pct));
        match c.pkg.install(SSH_PACKAGE, &mut fwd) {
            Ok(()) => {}
            Err(e) if e.stale_lists() => {
                fwd("refresh", 0.0);
                c.pkg.refresh(&mut |_, _| fwd("refresh", 0.0))?;
                c.pkg.install(SSH_PACKAGE, &mut fwd)?;
            }
            Err(e) => return Err(e),
        }
        installed = true;
    }
    let now = (c.state)();
    if !now.installed {
        return Err(PkgError::new(
            "Failed",
            "The package was installed, but systemd does not know ssh.service yet. Reopen System Properties.",
        ));
    }
    let boots = now.service_enabled || now.socket_enabled;
    let up = serving(&now);
    let svc = service_unit(&now).to_string();
    if !boots || !up {
        stage(AccessStage::StartingService);
    }
    let mut enabled: Option<&str> = None;
    if !boots {
        if let Err(e) = c.ops.enable(&svc) {
            // Refused or dismissed: nothing changed. Anything else (a failed reload) may have
            // enabled the unit file already.
            let maybe = (!e.dismissed()).then_some(svc.as_str());
            return Err(roll_back(c, e, maybe, None));
        }
        enabled = Some(&svc);
    }
    if !up {
        // An enabled socket that is merely stopped is started as it is; otherwise the service.
        let unit = if boots && now.socket_enabled && !now.service_enabled { SSH_SOCKET } else { svc.as_str() };
        if let Err(e) = c.ops.start(unit) {
            let tried = (!e.dismissed()).then_some(unit);
            return Err(roll_back(c, e, enabled, tried));
        }
        // Never open the port for a server that is not there.
        let after = (c.state)();
        if !serving(&after) {
            let e = PkgError { kind: "Failed".into(), message: NOT_SERVING.into(), tail: vec![format!("{}: {}", after.unit, after.state)] };
            return Err(roll_back(c, e, enabled, Some(unit)));
        }
    }
    stage(AccessStage::OpeningPort);
    let (firewall, blocked_here) = ssh_firewall::open_port(c.fw, c.lan_iface);
    Ok(AccessOutcome { action: AccessAction::Enable, installed, units_changed: !boots || !up, firewall, blocked_here })
}

/// Take back what a failed "Enable" changed and say what happened.
fn roll_back(c: &Clients<'_>, err: PkgError, enabled: Option<&str>, started: Option<&str>) -> PkgError {
    let undo = undo_plan(enabled, started);
    let failed: Vec<String> = undo
        .iter()
        .filter_map(|u| {
            let r = match u {
                UnitStep::Stop(x) => c.ops.stop(x),
                UnitStep::Disable(x) => c.ops.disable(x),
            };
            r.err().map(|e| format!("{}: {}", u.text(), e.message))
        })
        .collect();
    enable_failure(err, &undo, &failed)
}

/// Turn SSH access off: refuses under the gate or without confirmation; stops the socket (when
/// it is enabled or listening) and the service, disables both, then removes the 22/tcp rule
/// System Properties added (never any other rule). A step that fails part-way says what was
/// already done.
pub fn disable_access(
    gate: Option<&str>,
    confirmed: bool,
    c: &Clients<'_>,
    stage: &mut dyn FnMut(AccessStage),
) -> Result<AccessOutcome, PkgError> {
    refuse(gate, confirmed, "Turning off SSH access")?;
    let now = (c.state)();
    if now.installed {
        stage(AccessStage::StoppingService);
        let socket = now.socket.is_some() && (now.socket_enabled || now.socket_active);
        let svc = service_unit(&now);
        let mut steps: Vec<UnitStep> = Vec::new();
        if socket {
            steps.push(UnitStep::Stop(SSH_SOCKET.into()));
        }
        steps.push(UnitStep::Stop(svc.into()));
        if socket && now.socket_enabled {
            steps.push(UnitStep::Disable(SSH_SOCKET.into()));
        }
        steps.push(UnitStep::Disable(svc.into()));
        let mut done: Vec<String> = Vec::new();
        for step in &steps {
            let r = match step {
                UnitStep::Stop(u) => c.ops.stop(u),
                UnitStep::Disable(u) => c.ops.disable(u),
            };
            if let Err(e) = r {
                return Err(disable_failure(e, &done));
            }
            done.push(step.text());
        }
    }
    stage(AccessStage::ClosingPort);
    let firewall = ssh_firewall::close_port(c.fw);
    Ok(AccessOutcome { action: AccessAction::Disable, installed: false, units_changed: now.installed, firewall, blocked_here: false })
}

// ---------------------------------------------------------------------------
// Port 22/tcp status line (read-only firewall listing)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FirewallMode {
    /// No firewall tool, harness, or the listing failed.
    #[default]
    Unknown,
    Off,
    On,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SshPortState {
    pub firewall: FirewallMode,
    /// An enabled inbound allow rule covers 22/tcp.
    pub allowed: bool,
}

/// Does a ufw-style port list ("22", "22,80", "20:30", "1000-2000", "22/tcp|53/udp") cover `port`?
pub(crate) fn ports_cover(list: &str, port: u16) -> bool {
    list.split([',', ' ']).filter(|s| !s.is_empty()).any(|tok| {
        let tok = tok.trim();
        if tok.eq_ignore_ascii_case("any") {
            return true;
        }
        if let Some((a, b)) = tok.split_once([':', '-']) {
            match (a.trim().parse::<u16>(), b.trim().parse::<u16>()) {
                (Ok(a), Ok(b)) => a <= port && port <= b,
                _ => false,
            }
        } else {
            tok.parse::<u16>().ok() == Some(port)
        }
    })
}

pub(crate) fn proto_has_tcp(proto: &str) -> bool {
    let p = proto.to_ascii_lowercase();
    p.is_empty() || p.contains("tcp") || p == "any"
}

/// Read the SSH port from `nfua-firewall --list --json` (read-only listing).
pub fn ssh_port_from_listing(v: &Value) -> SshPortState {
    if v.get("read_error").is_some_and(|e| !e.is_null()) || v.get("enabled").is_none() {
        return SshPortState::default();
    }
    let on = v.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    let s = |r: &Value, k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_string();

    let rule_ok = v.get("inbound").and_then(Value::as_array).is_some_and(|rows| {
        rows.iter().any(|r| {
            let action = s(r, "action").to_ascii_lowercase();
            let enabled = s(r, "enabled");
            let lport = s(r, "local_port");
            matches!(action.as_str(), "allow" | "limit")
                && (enabled.is_empty() || enabled.eq_ignore_ascii_case("yes"))
                && ports_cover(&lport, 22)
                && proto_has_tcp(&s(r, "protocol"))
        })
    });
    let app_ok = v.get("allowed_apps").and_then(Value::as_array).is_some_and(|apps| {
        apps.iter().any(|a| {
            let ticked = a.get("private").and_then(Value::as_bool).unwrap_or(false)
                || a.get("public").and_then(Value::as_bool).unwrap_or(false);
            ticked
                && s(a, "ports").split('|').any(|part| {
                    let (ports, proto) = part.split_once('/').unwrap_or((part, ""));
                    proto_has_tcp(proto) && ports_cover(ports, 22)
                })
        })
    });
    SshPortState {
        firewall: if on { FirewallMode::On } else { FirewallMode::Off },
        allowed: rule_ok || app_ok,
    }
}

pub fn port_status_text(p: &SshPortState) -> &'static str {
    match (p.firewall, p.allowed) {
        (FirewallMode::On, true) => "Port 22/tcp: Allowed (firewall on)",
        (FirewallMode::On, false) => "Port 22/tcp: Blocked (firewall on)",
        (FirewallMode::Off, _) => "Port 22/tcp: Not filtered (firewall off)",
        (FirewallMode::Unknown, _) => "Port 22/tcp: Firewall status unknown",
    }
}

// ---------------------------------------------------------------------------
// Layout
// ---------------------------------------------------------------------------

/// Rects inside the card's content area (below its title).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SshCardLayout {
    /// Checkbox origin (as `draw_checkbox` takes it) and the width its label may use.
    pub chk_x: i32,
    pub chk_y: i32,
    pub chk_w: i32,
    pub btn_services: Rect,
    /// The status lines (`status_rows` of them).
    pub text_x: i32,
    pub text_y: i32,
    pub text_w: i32,
    /// The connect command row: text area and its Copy button.
    pub cmd: Rect,
    pub btn_copy: Rect,
}

/// Gap between the rows of the card.
const ROW_GAP: i32 = 6;

/// Content height of the card: checkbox row, `status_rows` status lines (two, or more while a
/// long note wraps), connect row.
pub fn ssh_card_content_h(bh: i32, line_h: i32, status_rows: i32, scale: f32) -> i32 {
    bh + spx(ROW_GAP, scale) + line_h * status_rows + spx(ROW_GAP, scale) + bh
}

/// `inner` = the card's content rect, `svc_w` / `copy_w` = the button widths.
pub fn ssh_card_layout(inner: Rect, bh: i32, line_h: i32, status_rows: i32, svc_w: i32, copy_w: i32, scale: f32) -> SshCardLayout {
    let gap = spx(10, scale);
    let btn_services = Rect::new(inner.x + inner.w - svc_w, inner.y, svc_w, bh);
    let text_y = inner.y + bh + spx(ROW_GAP, scale);
    let row_y = text_y + line_h * status_rows + spx(ROW_GAP, scale);
    let btn_copy = Rect::new(inner.x + inner.w - copy_w, row_y, copy_w, bh);
    SshCardLayout {
        chk_x: inner.x,
        chk_y: inner.y + spx(4, scale),
        chk_w: (btn_services.x - gap - inner.x).max(1),
        btn_services,
        text_x: inner.x,
        text_y,
        text_w: inner.w,
        cmd: Rect::new(inner.x, row_y, (btn_copy.x - gap - inner.x).max(1), bh),
        btn_copy,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn st(installed: bool, state: &str, socket: bool) -> ClassicRemoteState {
        ClassicRemoteState {
            installed,
            state: state.into(),
            unit: SSH_SERVICE.into(),
            socket: socket.then(|| SSH_SOCKET.to_string()),
            service_enabled: state == "running",
            socket_enabled: socket && state == "listening",
            socket_active: socket && state == "listening",
        }
    }

    /// Shared call log of every fake, in order.
    type Log = Rc<RefCell<Vec<String>>>;

    /// Fake systemd: logs calls, changes the shared fake system state like systemd would, and
    /// answers `fail` = (call, error) instead of success. `start_dud`: a start "succeeds" but the
    /// server is not running afterwards.
    struct FakeSd {
        log: Log,
        sys: Rc<RefCell<ClassicRemoteState>>,
        fail: Vec<(String, PkgError)>,
        start_dud: bool,
    }
    impl FakeSd {
        fn go(&self, call: String) -> Result<(), PkgError> {
            self.log.borrow_mut().push(call.clone());
            if let Some((_, e)) = self.fail.iter().find(|(c, _)| *c == call) {
                return Err(e.clone());
            }
            let mut st = self.sys.borrow_mut();
            let (verb, unit) = call.split_once(' ').unwrap();
            let socket = unit == SSH_SOCKET;
            match (verb, socket) {
                ("enable", true) => st.socket_enabled = true,
                ("enable", false) => st.service_enabled = true,
                ("disable", true) => st.socket_enabled = false,
                ("disable", false) => st.service_enabled = false,
                ("start", _) if self.start_dud => {}
                ("start", true) => {
                    st.socket_active = true;
                    if st.state != "running" {
                        st.state = "listening".into();
                    }
                }
                ("start", false) => st.state = "running".into(),
                ("stop", true) => {
                    st.socket_active = false;
                    if st.state == "listening" {
                        st.state = "stopped".into();
                    }
                }
                ("stop", false) if st.state == "running" => {
                    st.state = if st.socket_active { "listening" } else { "stopped" }.into();
                }
                _ => {}
            }
            Ok(())
        }
    }
    impl SshOps for FakeSd {
        fn enable(&self, u: &str) -> Result<(), PkgError> {
            self.go(format!("enable {u}"))
        }
        fn disable(&self, u: &str) -> Result<(), PkgError> {
            self.go(format!("disable {u}"))
        }
        fn start(&self, u: &str) -> Result<(), PkgError> {
            self.go(format!("start {u}"))
        }
        fn stop(&self, u: &str) -> Result<(), PkgError> {
            self.go(format!("stop {u}"))
        }
    }

    /// Fake package helper: logs calls, plays a script of results, and flips the fake system
    /// state to `after_install` on success.
    struct FakePkg {
        log: Log,
        results: RefCell<Vec<Result<(), PkgError>>>,
        sys: Rc<RefCell<ClassicRemoteState>>,
        after_install: ClassicRemoteState,
    }
    impl PkgOps for FakePkg {
        fn install(&self, pkg: &str, progress: &mut dyn FnMut(&str, f64)) -> Result<(), PkgError> {
            self.log.borrow_mut().push(format!("install {pkg}"));
            progress("authorize", 0.0);
            progress("download", 40.0);
            progress("install", 90.0);
            let r = self.results.borrow_mut().remove(0);
            if r.is_ok() {
                *self.sys.borrow_mut() = self.after_install.clone();
            }
            r
        }
        fn refresh(&self, _progress: &mut dyn FnMut(&str, f64)) -> Result<(), PkgError> {
            self.log.borrow_mut().push("refresh".into());
            Ok(())
        }
    }

    /// Fake firewall: `st: None` = not installed; logs `fw state` / `fw add` / `fw delete`.
    struct FakeFw {
        log: Log,
        st: Option<Value>,
        fail: Option<PkgError>,
    }
    impl FakeFw {
        fn go(&self, call: String) -> Result<(), PkgError> {
            self.log.borrow_mut().push(call);
            self.fail.clone().map_or(Ok(()), Err)
        }
    }
    impl FirewallOps for FakeFw {
        fn state(&self) -> Result<Option<Value>, PkgError> {
            self.log.borrow_mut().push("fw state".into());
            Ok(self.st.clone())
        }
        fn add_rule(&self, r: &Value) -> Result<String, PkgError> {
            self.go(format!("fw add {} {}", r["local_ports"], r["profiles"])).map(|()| "rnew".into())
        }
        fn update_rule(&self, id: &str, _r: &Value) -> Result<String, PkgError> {
            self.go(format!("fw update {id}")).map(|()| id.into())
        }
        fn delete_rules(&self, ids: &[String]) -> Result<(), PkgError> {
            self.go(format!("fw delete {}", ids.join(",")))
        }
    }

    fn fw_state(enabled: bool, rules: Value) -> Option<Value> {
        Some(json!({"enabled": enabled, "categories": {"eth0": "private"}, "rules": rules, "profiles": []}))
    }

    fn our_rule(id: &str) -> Value {
        let mut r = ssh_firewall::ssh_rule();
        r["id"] = json!(id);
        r
    }

    /// One scenario: the system state before, what an install leaves, the firewall, failures.
    struct World {
        log: Log,
        pkg: FakePkg,
        sd: FakeSd,
        fw: FakeFw,
    }
    impl World {
        fn new(before: ClassicRemoteState, after_install: ClassicRemoteState, fw: Option<Value>) -> Self {
            let log: Log = Rc::default();
            let sys = Rc::new(RefCell::new(before));
            Self {
                pkg: FakePkg { log: log.clone(), results: RefCell::new(vec![Ok(())]), sys: sys.clone(), after_install },
                sd: FakeSd { log: log.clone(), sys, fail: Vec::new(), start_dud: false },
                fw: FakeFw { log: log.clone(), st: fw, fail: None },
                log,
            }
        }
        fn failing(mut self, call: &str, e: PkgError) -> Self {
            self.sd.fail.push((call.into(), e));
            self
        }
        fn run(&self, action: AccessAction, gate: Option<&str>, confirmed: bool) -> (Result<AccessOutcome, PkgError>, Vec<AccessStage>) {
            let sys = self.pkg.sys.clone();
            let state = move || sys.borrow().clone();
            let c = Clients { pkg: &self.pkg, ops: &self.sd, fw: &self.fw, state: &state, lan_iface: Some("eth0") };
            let mut stages = Vec::new();
            let r = match action {
                AccessAction::Enable => enable_access(gate, confirmed, &c, &mut |s| stages.push(s)),
                AccessAction::Disable => disable_access(gate, confirmed, &c, &mut |s| stages.push(s)),
            };
            (r, stages)
        }
        fn calls(&self) -> Vec<String> {
            self.log.borrow().clone()
        }
    }

    fn installed_stopped() -> ClassicRemoteState {
        st(true, "stopped", false)
    }

    fn failed(tail: &[&str]) -> PkgError {
        PkgError { kind: "Failed".into(), message: "The package manager failed".into(), tail: tail.iter().map(|s| s.to_string()).collect() }
    }

    #[test]
    fn checkbox_reflects_reality_gate_and_jobs() {
        // Not installed: unticked; usable only with the package helper and without the gate.
        let none = st(false, "not_installed", false);
        assert_eq!(ssh_checkbox(&none, true, None, None), SshCheckbox { checked: false, enabled: true });
        assert!(!ssh_checkbox(&none, false, None, None).enabled);
        assert!(!ssh_checkbox(&none, true, Some("gate"), None).enabled);
        assert_eq!(click_action(&none), AccessAction::Enable);
        // Installed, stopped, nothing enabled: unticked, usable without the package helper.
        let off = installed_stopped();
        assert_eq!(ssh_checkbox(&off, false, None, None), SshCheckbox { checked: false, enabled: true });
        // Enabled at boot but stopped / running / socket listening: ticked.
        let mut boots = installed_stopped();
        boots.service_enabled = true;
        for s in [boots, st(true, "running", false), st(true, "listening", true)] {
            assert!(ssh_checkbox(&s, false, None, None).checked, "{s:?}");
            assert_eq!(click_action(&s), AccessAction::Disable);
            assert!(!ssh_checkbox(&s, true, Some("gate"), None).enabled);
        }
        let mut sock = installed_stopped();
        sock.socket = Some(SSH_SOCKET.into());
        sock.socket_enabled = true;
        assert!(access_on(&sock));
        // A stale unit-file state without the package is not "on".
        let mut ghost = st(false, "not_installed", false);
        ghost.service_enabled = true;
        assert!(!access_on(&ghost));
        // While a job runs: its target state, greyed out.
        assert_eq!(ssh_checkbox(&off, true, None, Some(AccessAction::Enable)), SshCheckbox { checked: true, enabled: false });
        assert_eq!(
            ssh_checkbox(&st(true, "running", false), true, None, Some(AccessAction::Disable)),
            SshCheckbox { checked: false, enabled: false }
        );
    }

    #[test]
    fn flows_refuse_under_gate_or_without_confirmation_and_change_nothing() {
        for action in [AccessAction::Enable, AccessAction::Disable] {
            let w = World::new(st(true, "running", false), installed_stopped(), fw_state(true, json!([])));
            let (r, stages) = w.run(action, Some("Started from an automation session"), true);
            assert_eq!(r.unwrap_err().kind, "AutomationSession");
            assert!(stages.is_empty());
            let (r, stages) = w.run(action, None, false);
            let e = r.unwrap_err();
            assert_eq!(e.kind, "Refused");
            assert!(e.message.contains("confirmation"));
            assert!(w.calls().is_empty() && stages.is_empty(), "{:?}", w.calls());
        }
    }

    #[test]
    fn enable_installs_starts_and_opens_the_port() {
        let w = World::new(st(false, "not_installed", false), installed_stopped(), fw_state(true, json!([])));
        let (r, stages) = w.run(AccessAction::Enable, None, true);
        assert_eq!(
            r.unwrap(),
            AccessOutcome {
                action: AccessAction::Enable,
                installed: true,
                units_changed: true,
                firewall: FwStep::Added("rnew".into()),
                blocked_here: false,
            }
        );
        assert_eq!(
            w.calls(),
            ["install openssh-server", "enable ssh.service", "start ssh.service", "fw state", r#"fw add "22" ["private"]"#]
        );
        assert_eq!(
            stages,
            [
                AccessStage::Authorizing,
                AccessStage::Authorizing,
                AccessStage::Downloading(40.0),
                AccessStage::Installing(90.0),
                AccessStage::StartingService,
                AccessStage::OpeningPort,
            ]
        );
    }

    #[test]
    fn enable_skips_systemd_when_the_package_already_started_it() {
        // Ubuntu's openssh-server enables + starts ssh.socket in its postinst: no second
        // password prompt for systemd.
        let w = World::new(st(false, "not_installed", false), st(true, "listening", true), fw_state(false, json!([])));
        let (r, stages) = w.run(AccessAction::Enable, None, true);
        let out = r.unwrap();
        assert_eq!((out.installed, out.units_changed, out.firewall), (true, false, FwStep::Off));
        assert_eq!(w.calls(), ["install openssh-server", "fw state"]);
        assert!(!stages.contains(&AccessStage::StartingService));
    }

    #[test]
    fn enable_when_already_installed() {
        // Installed + stopped: no package helper call at all.
        let w = World::new(installed_stopped(), installed_stopped(), None);
        let out = w.run(AccessAction::Enable, None, true).0.unwrap();
        assert_eq!((out.installed, out.units_changed, out.firewall), (false, true, FwStep::Unavailable));
        assert_eq!(w.calls(), ["enable ssh.service", "start ssh.service", "fw state"]);

        // Running but not enabled at boot: enable only.
        let mut up = st(true, "running", false);
        up.service_enabled = false;
        let w = World::new(up.clone(), up, fw_state(true, json!([our_rule("r1")])));
        let out = w.run(AccessAction::Enable, None, true).0.unwrap();
        assert_eq!(out.firewall, FwStep::AlreadyAllowed);
        assert_eq!(w.calls(), ["enable ssh.service", "fw state"]);

        // Socket enabled but stopped: start the socket, enable nothing.
        let mut sock = installed_stopped();
        sock.socket = Some(SSH_SOCKET.into());
        sock.socket_enabled = true;
        let w = World::new(sock.clone(), sock, None);
        w.run(AccessAction::Enable, None, true).0.unwrap();
        assert_eq!(w.calls(), ["start ssh.socket", "fw state"]);

        // Everything already on: only the firewall is checked; the rule is not duplicated.
        let w = World::new(st(true, "running", false), st(true, "running", false), fw_state(true, json!([our_rule("r1")])));
        let out = w.run(AccessAction::Enable, None, true).0.unwrap();
        assert_eq!((out.units_changed, out.firewall), (false, FwStep::AlreadyAllowed));
        assert_eq!(w.calls(), ["fw state"]);

        // sshd.service elsewhere: its own name is used.
        let mut other = installed_stopped();
        other.unit = "sshd.service".into();
        let w = World::new(other.clone(), other, None);
        w.run(AccessAction::Enable, None, true).0.unwrap();
        assert_eq!(w.calls(), ["enable sshd.service", "start sshd.service", "fw state"]);
    }

    #[test]
    fn enable_retries_once_after_refreshing_stale_lists() {
        let stale = failed(&["E: Failed to fetch http://archive/pool/o/openssh-server_1.deb  404  Not Found"]);
        assert!(stale.stale_lists());
        let w = World::new(st(false, "not_installed", false), installed_stopped(), None);
        *w.pkg.results.borrow_mut() = vec![Err(stale), Ok(())];
        let (r, stages) = w.run(AccessAction::Enable, None, true);
        r.unwrap();
        assert_eq!(w.calls()[..3], ["install openssh-server", "refresh", "install openssh-server"]);
        assert!(stages.contains(&AccessStage::Refreshing));
    }

    #[test]
    fn enable_errors_stop_the_flow() {
        // Password dialog closed at the install: nothing else happens (silent in the UI).
        let w = World::new(st(false, "not_installed", false), installed_stopped(), fw_state(true, json!([])));
        *w.pkg.results.borrow_mut() = vec![Err(PkgError::new("Dismissed", "Authorization was dismissed"))];
        let e = w.run(AccessAction::Enable, None, true).0.unwrap_err();
        assert!(e.dismissed());
        assert_eq!(w.calls(), ["install openssh-server"]);

        // A failure that is not stale lists is not retried; the apt tail comes through.
        let w = World::new(st(false, "not_installed", false), installed_stopped(), None);
        *w.pkg.results.borrow_mut() = vec![Err(failed(&["dpkg: error processing package openssh-server"]))];
        let e = w.run(AccessAction::Enable, None, true).0.unwrap_err();
        assert!(!e.stale_lists() && !e.dismissed());
        assert_eq!(w.calls(), ["install openssh-server"]);
        assert!(e.display().contains("dpkg: error processing package openssh-server"));

        // systemd password dialog closed at the first step: nothing changed, nothing to undo.
        let w = World::new(installed_stopped(), installed_stopped(), fw_state(true, json!([])))
            .failing("enable ssh.service", PkgError::new("NotAuthorized", "Access denied"));
        let e = w.run(AccessAction::Enable, None, true).0.unwrap_err();
        assert!(e.dismissed());
        assert_eq!(w.calls(), ["enable ssh.service"]);

        // A failing start is reported; the unit this run enabled is disabled again, the one it
        // tried to start is stopped, and the firewall is not touched.
        let w = World::new(installed_stopped(), installed_stopped(), fw_state(true, json!([])))
            .failing("start ssh.service", PkgError::new("Failed", "The service did not start."));
        let e = w.run(AccessAction::Enable, None, true).0.unwrap_err();
        assert_eq!(e.message, "The service did not start.");
        assert_eq!(w.calls(), ["enable ssh.service", "start ssh.service", "stop ssh.service", "disable ssh.service"]);
        assert!(!w.sd.sys.borrow().service_enabled, "rolled back");

        // The package installed, but systemd does not see it.
        let w = World::new(st(false, "not_installed", false), st(false, "not_installed", false), None);
        let e = w.run(AccessAction::Enable, None, true).0.unwrap_err();
        assert!(e.message.contains("systemd does not know"));
    }

    #[test]
    fn enable_waits_for_the_server_before_opening_the_port() {
        // The start "succeeds" but the server is not running: roll back, never open the port.
        let mut w = World::new(installed_stopped(), installed_stopped(), fw_state(true, json!([])));
        w.sd.start_dud = true;
        let e = w.run(AccessAction::Enable, None, true).0.unwrap_err();
        assert_eq!(e.message, NOT_SERVING);
        assert_eq!(e.tail, ["ssh.service: stopped"]);
        assert_eq!(w.calls(), ["enable ssh.service", "start ssh.service", "stop ssh.service", "disable ssh.service"]);

        // The job ran out of time: same rollback, the real reason comes through.
        let slow = PkgError {
            kind: "Timeout".into(),
            message: "The service did not finish starting in time.".into(),
            tail: vec!["ssh.service: activating (start)".into()],
        };
        let w = World::new(installed_stopped(), installed_stopped(), fw_state(true, json!([]))).failing("start ssh.service", slow);
        let e = w.run(AccessAction::Enable, None, true).0.unwrap_err();
        assert_eq!((e.kind.as_str(), e.tail.as_slice()), ("Timeout", &["ssh.service: activating (start)".to_string()][..]));
        assert!(!w.calls().iter().any(|c| c.starts_with("fw")));

        // Already enabled at boot, only stopped: a failed start stops it again, disables nothing.
        let mut boots = installed_stopped();
        boots.service_enabled = true;
        let w = World::new(boots.clone(), boots, fw_state(true, json!([])))
            .failing("start ssh.service", PkgError::new("Failed", "The service did not start."));
        w.run(AccessAction::Enable, None, true).0.unwrap_err();
        assert_eq!(w.calls(), ["start ssh.service", "stop ssh.service"]);

        // The password window closed at the start after the enable: undone, and said so quietly.
        let w = World::new(installed_stopped(), installed_stopped(), fw_state(true, json!([])))
            .failing("start ssh.service", PkgError::new("Dismissed", "closed"));
        let e = w.run(AccessAction::Enable, None, true).0.unwrap_err();
        assert_eq!((e.kind.as_str(), e.message.as_str()), ("Interrupted", ENABLE_INTERRUPTED));
        assert_eq!(w.calls(), ["enable ssh.service", "start ssh.service", "disable ssh.service"]);

        // The undo fails too: a real error that lists what is left.
        let w = World::new(installed_stopped(), installed_stopped(), fw_state(true, json!([])))
            .failing("start ssh.service", PkgError::new("Failed", "The service did not start."))
            .failing("disable ssh.service", PkgError::new("Dismissed", "closed"));
        let e = w.run(AccessAction::Enable, None, true).0.unwrap_err();
        assert_eq!(e.message, UNDO_FAILED);
        assert!(!e.dismissed());
        assert!(e.tail.iter().any(|l| l == "Could not undo: disable ssh.service: closed"), "{:?}", e.tail);

        // A failed reload after the unit file was enabled: the unit file is disabled again.
        let w = World::new(installed_stopped(), installed_stopped(), fw_state(true, json!([])))
            .failing("enable ssh.service", PkgError::new("ReloadFailed", "reload"));
        w.run(AccessAction::Enable, None, true).0.unwrap_err();
        assert_eq!(w.calls(), ["enable ssh.service", "disable ssh.service"]);
    }

    #[test]
    fn undo_plan_and_failure_messages() {
        assert_eq!(undo_plan(None, None), vec![]);
        assert_eq!(
            undo_plan(Some("ssh.service"), Some("ssh.socket")),
            vec![UnitStep::Stop("ssh.socket".into()), UnitStep::Disable("ssh.service".into())]
        );
        assert_eq!(undo_plan(Some("ssh.service"), None), vec![UnitStep::Disable("ssh.service".into())]);
        let dismissed = PkgError::new("Dismissed", "closed");
        // Nothing to undo: a closed password window stays silent.
        assert!(enable_failure(dismissed.clone(), &[], &[]).dismissed());
        assert_eq!(enable_failure(dismissed.clone(), &undo_plan(Some("a"), None), &[]).kind, "Interrupted");
        let failed = PkgError::new("Failed", "x");
        assert_eq!(enable_failure(failed.clone(), &undo_plan(Some("a"), None), &[]), failed);
        let e = enable_failure(failed, &undo_plan(Some("a"), None), &["disable a: no".into()]);
        assert_eq!((e.kind.as_str(), e.message.as_str()), ("Failed", UNDO_FAILED));
        assert_eq!(e.tail, ["x (Failed)", "Could not undo: disable a: no"]);
        // Disable: nothing done yet keeps the error as is; part-way says so.
        assert!(disable_failure(dismissed.clone(), &[]).dismissed());
        assert_eq!(disable_failure(dismissed, &["stop ssh.service".into()]).message, DISABLE_INTERRUPTED);
        let e = disable_failure(PkgError::new("Failed", "y"), &["stop ssh.service".into()]);
        assert_eq!(e.tail, ["Already done: stop ssh.service"]);
    }

    #[test]
    fn enable_reports_firewall_problems_as_partial() {
        // SSH on, the rule refused: Ok, with the firewall's message.
        let mut w = World::new(installed_stopped(), installed_stopped(), fw_state(true, json!([])));
        w.fw.fail = Some(PkgError::new("Invalid", "the rule is not valid"));
        let out = w.run(AccessAction::Enable, None, true).0.unwrap();
        assert!(out.units_changed);
        assert_eq!(out.firewall, FwStep::Failed("the rule is not valid".into()));
        assert!(out.firewall.is_problem());
        // Its password dialog closed.
        let mut w = World::new(installed_stopped(), installed_stopped(), fw_state(true, json!([])));
        w.fw.fail = Some(PkgError::new("Dismissed", "closed"));
        assert_eq!(w.run(AccessAction::Enable, None, true).0.unwrap().firewall, FwStep::Dismissed);
    }

    #[test]
    fn disable_stops_disables_and_removes_only_our_rule() {
        let other = json!({"id": "r5", "name": "Web", "direction": "in", "action": "allow", "protocol": "tcp",
                           "local_ports": "80", "profiles": ["private"], "enabled": true});
        // Socket-activated (Ubuntu default).
        let w = World::new(st(true, "listening", true), installed_stopped(), fw_state(true, json!([our_rule("r1"), other])));
        let (r, stages) = w.run(AccessAction::Disable, None, true);
        assert_eq!(
            r.unwrap(),
            AccessOutcome {
                action: AccessAction::Disable,
                installed: false,
                units_changed: true,
                firewall: FwStep::Removed { removed: 1, still_allowed: false },
                blocked_here: false,
            }
        );
        assert_eq!(
            w.calls(),
            ["stop ssh.socket", "stop ssh.service", "disable ssh.socket", "disable ssh.service", "fw state", "fw delete r1"]
        );
        assert_eq!(stages, [AccessStage::StoppingService, AccessStage::ClosingPort]);

        // Plain service; the socket unit exists but is neither enabled nor listening: untouched.
        let w = World::new(st(true, "running", true), installed_stopped(), fw_state(true, json!([])));
        let out = w.run(AccessAction::Disable, None, true).0.unwrap();
        assert_eq!(out.firewall, FwStep::NothingToRemove { still_allowed: false });
        assert_eq!(w.calls(), ["stop ssh.service", "disable ssh.service", "fw state"]);

        // No firewall installed.
        let w = World::new(st(true, "running", false), installed_stopped(), None);
        assert_eq!(w.run(AccessAction::Disable, None, true).0.unwrap().firewall, FwStep::Unavailable);
    }

    #[test]
    fn disable_errors_and_partials() {
        // Password dialog closed at the first stop: nothing else; the firewall is untouched.
        let w = World::new(st(true, "listening", true), installed_stopped(), fw_state(true, json!([our_rule("r1")])))
            .failing("stop ssh.socket", PkgError::new("NotAuthorized", "Access denied"));
        let e = w.run(AccessAction::Disable, None, true).0.unwrap_err();
        assert!(e.dismissed());
        assert_eq!(w.calls(), ["stop ssh.socket"]);

        // Closed part-way: a quiet note that it is only partly off.
        let w = World::new(st(true, "listening", true), installed_stopped(), fw_state(true, json!([our_rule("r1")])))
            .failing("disable ssh.socket", PkgError::new("Dismissed", "closed"));
        let e = w.run(AccessAction::Disable, None, true).0.unwrap_err();
        assert_eq!((e.kind.as_str(), e.message.as_str()), ("Interrupted", DISABLE_INTERRUPTED));
        assert!(!w.calls().iter().any(|c| c.starts_with("fw")));

        // A failing socket disable is reported, before the service is disabled.
        let w = World::new(st(true, "listening", true), installed_stopped(), None)
            .failing("disable ssh.socket", PkgError::new("Failed", "socket disable failed"));
        let e = w.run(AccessAction::Disable, None, true).0.unwrap_err();
        assert!(e.message.contains("socket disable failed"));
        assert_eq!(e.tail, ["Already done: stop ssh.socket, stop ssh.service"]);
        assert_eq!(w.calls(), ["stop ssh.socket", "stop ssh.service", "disable ssh.socket"]);

        // SSH off, but the rule could not be removed: Ok, with the firewall's message.
        let mut w = World::new(st(true, "running", false), installed_stopped(), fw_state(true, json!([our_rule("r1")])));
        w.fw.fail = Some(PkgError::new("Failed", "nft failed"));
        let out = w.run(AccessAction::Disable, None, true).0.unwrap();
        assert_eq!(out.firewall, FwStep::Failed("nft failed".into()));

        // Not installed: only our rule goes.
        let w = World::new(st(false, "not_installed", false), installed_stopped(), fw_state(false, json!([our_rule("r1")])));
        let out = w.run(AccessAction::Disable, None, true).0.unwrap();
        assert!(!out.units_changed);
        assert_eq!(w.calls(), ["fw state", "fw delete r1"]);
    }

    #[test]
    fn access_stage_from_helper_phases() {
        assert_eq!(AccessStage::from_helper("authorize", 0.0), AccessStage::Authorizing);
        assert_eq!(AccessStage::from_helper("check", 0.0), AccessStage::Checking);
        assert_eq!(AccessStage::from_helper("download", 142.0), AccessStage::Downloading(100.0));
        assert_eq!(AccessStage::from_helper("install", f64::NAN), AccessStage::Installing(0.0));
        assert_eq!(AccessStage::Downloading(41.6).text(), ("Downloading... {0}%", Some(42)));
        assert_eq!(AccessStage::ClosingPort.text().1, None);
    }

    fn listing(enabled: bool, inbound: Value, apps: Value) -> Value {
        json!({"enabled": enabled, "status": if enabled {"active"} else {"inactive"},
               "read_error": null, "inbound": inbound, "allowed_apps": apps})
    }

    #[test]
    fn port_state_from_firewall_listing() {
        // Firewall off.
        let p = ssh_port_from_listing(&listing(false, json!([]), json!([])));
        assert_eq!(p, SshPortState { firewall: FirewallMode::Off, allowed: false });
        // On, nothing for 22.
        let other = json!([{"action":"Allow","enabled":"Yes","local_port":"52145","protocol":"TCP + UDP"}]);
        let p = ssh_port_from_listing(&listing(true, other, json!([])));
        assert_eq!(p, SshPortState { firewall: FirewallMode::On, allowed: false });
        // On, explicit 22/tcp rule.
        let r22 = json!([{"action":"Allow","enabled":"Yes","local_port":"22","protocol":"TCP"}]);
        assert!(ssh_port_from_listing(&listing(true, r22, json!([]))).allowed);
        // On, "any" inbound rule covering TCP allows 22/tcp; UDP-only "any" does not.
        let any_tcp = json!([{"action":"Allow","enabled":"Yes","local_port":"any","protocol":"TCP"}]);
        assert!(ssh_port_from_listing(&listing(true, any_tcp, json!([]))).allowed);
        let any_udp = json!([{"action":"Allow","enabled":"Yes","local_port":"any","protocol":"UDP"}]);
        assert!(!ssh_port_from_listing(&listing(true, any_udp, json!([]))).allowed);
        // Range covering 22, but UDP only -> not allowed.
        let udp = json!([{"action":"Allow","enabled":"Yes","local_port":"20:30","protocol":"UDP"}]);
        assert!(!ssh_port_from_listing(&listing(true, udp, json!([]))).allowed);
        // Disabled rule -> not allowed; block rule -> not allowed.
        let dis = json!([{"action":"Allow","enabled":"No","local_port":"22","protocol":"TCP"},
                         {"action":"Block","enabled":"Yes","local_port":"22","protocol":"TCP"}]);
        assert!(!ssh_port_from_listing(&listing(true, dis, json!([]))).allowed);
        // Ticked application profile with 22/tcp.
        let apps = json!([{"ports":"22/tcp","private":true,"public":false}]);
        assert!(ssh_port_from_listing(&listing(true, json!([]), apps)).allowed);
        let apps = json!([{"ports":"22/tcp","private":false,"public":false}]);
        assert!(!ssh_port_from_listing(&listing(true, json!([]), apps)).allowed);
        // Read error / garbage -> unknown.
        let bad = json!({"enabled": true, "read_error": "permission denied"});
        assert_eq!(ssh_port_from_listing(&bad).firewall, FirewallMode::Unknown);
        assert_eq!(ssh_port_from_listing(&json!({})).firewall, FirewallMode::Unknown);
    }

    #[test]
    fn ports_cover_formats() {
        assert!(ports_cover("22", 22));
        assert!(ports_cover("80,22,443", 22));
        assert!(ports_cover("20:30", 22));
        assert!(ports_cover("1-100", 22));
        assert!(!ports_cover("2222", 22));
        assert!(!ports_cover("23:30", 22));
        assert!(!ports_cover("", 22));
    }

    #[test]
    fn port_status_lines() {
        let on_closed = SshPortState { firewall: FirewallMode::On, allowed: false };
        let on_open = SshPortState { firewall: FirewallMode::On, allowed: true };
        let off = SshPortState { firewall: FirewallMode::Off, allowed: false };
        let unk = SshPortState::default();
        assert_eq!(port_status_text(&on_open), "Port 22/tcp: Allowed (firewall on)");
        assert_eq!(port_status_text(&on_closed), "Port 22/tcp: Blocked (firewall on)");
        assert_eq!(port_status_text(&off), "Port 22/tcp: Not filtered (firewall off)");
        assert_eq!(port_status_text(&unk), "Port 22/tcp: Firewall status unknown");
    }

    fn overlaps(a: Rect, b: Rect) -> bool {
        a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h
    }
    fn inside(inner: Rect, outer: Rect) -> bool {
        inner.x >= outer.x && inner.y >= outer.y && inner.x + inner.w <= outer.x + outer.w && inner.y + inner.h <= outer.y + outer.h
    }

    #[test]
    fn card_layout_rows_do_not_overlap_at_any_scale() {
        for (scale, rows) in [1.0_f32, 1.25, 1.5, 1.75, 2.0].into_iter().flat_map(|s| [(s, 2), (s, 3), (s, 4)]) {
            let bh = spx(28, scale);
            let line_h = spx(15, scale);
            let h = ssh_card_content_h(bh, line_h, rows, scale);
            let inner = Rect::new(spx(30, scale), spx(300, scale), spx(440, scale), h);
            let l = ssh_card_layout(inner, bh, line_h, rows, spx(86, scale), spx(90, scale), scale);
            let row1 = Rect::new(l.chk_x, inner.y, l.chk_w, bh);
            let text = Rect::new(l.text_x, l.text_y, l.text_w, line_h * rows);
            for (i, r) in [row1, l.btn_services, text, l.cmd, l.btn_copy].iter().enumerate() {
                assert!(inside(*r, inner), "rect {i} leaves the card at {scale}");
            }
            assert!(!overlaps(row1, l.btn_services));
            assert!(!overlaps(l.cmd, l.btn_copy));
            assert!(l.btn_services.y + l.btn_services.h <= l.text_y);
            assert!(l.text_y + line_h * rows <= l.cmd.y);
            assert_eq!(l.btn_copy.y + l.btn_copy.h, inner.y + inner.h);
            assert_eq!((l.btn_copy.h, l.btn_services.h), (bh, bh));
        }
    }
}
