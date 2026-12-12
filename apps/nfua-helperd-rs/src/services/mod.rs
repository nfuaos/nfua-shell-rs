//! The D-Bus services and what they have in common.

pub mod accounts;
pub mod appguard;
pub mod chargelimit;
pub mod cleanup;
pub mod devmgr;
pub mod diskmgmt;
pub mod firewall;
pub mod gpu;
pub mod hwsetup;
pub mod install;
pub mod locale;
pub mod memory;
pub mod registry;
pub mod restore;
pub mod sharing;
pub mod sysprop;

use crate::error::{HelperError, Kind, Result};
use crate::polkit::Caller;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use zbus::message::Body;
use zbus::zvariant::{OwnedValue, Value as ZValue};

/// One method of the wire contract.
#[derive(Debug, Clone, Copy)]
pub struct Method {
    pub name: &'static str,
    /// `(argument name, type)` in call order.
    pub input: &'static [(&'static str, &'static str)],
    pub output: &'static [(&'static str, &'static str)],
    /// Set for a convenience name that behaves exactly like the named contract method.
    pub alias_of: Option<&'static str>,
}

pub const fn method(
    name: &'static str,
    input: &'static [(&'static str, &'static str)],
    output: &'static [(&'static str, &'static str)],
) -> Method {
    Method { name, input, output, alias_of: None }
}

pub const fn alias(
    name: &'static str,
    of: &'static str,
    input: &'static [(&'static str, &'static str)],
    output: &'static [(&'static str, &'static str)],
) -> Method {
    Method { name, input, output, alias_of: Some(of) }
}

/// A signal: its name and `(argument name, type)`.
pub type Signal = (&'static str, &'static [(&'static str, &'static str)]);

/// What most services send after a change.
pub const CHANGED: &[Signal] = &[("Changed", &[("what", "s")])];

/// Fixed facts of one service.
#[derive(Debug)]
pub struct Info {
    /// Name on the command line (`firewall`).
    pub key: &'static str,
    /// Bus name and interface (they are the same text in every helper).
    pub iface: &'static str,
    pub path: &'static str,
    /// Folder below `/var/lib`.
    pub state_dir: &'static str,
    pub methods: &'static [Method],
    pub signals: &'static [Signal],
    /// Read-only text properties and their values.
    pub properties: &'static [(&'static str, &'static str)],
}

impl Info {
    pub fn sends_changed(&self) -> bool {
        self.signals.iter().any(|s| s.0 == "Changed")
    }

    pub fn find(&self, name: &str) -> Option<&'static Method> {
        self.methods.iter().find(|m| m.name == name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    Empty,
    Text(String),
    Bool(bool),
    U32(u32),
    U64(u64),
    /// Values of `org.freedesktop.DBus.Properties`.
    Property(&'static str),
    Properties(&'static [(&'static str, &'static str)]),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// No polkit: the contract hands this out to everyone (nothing private). Not logged, never waits.
    Open,
    /// A query that makes root read hardware or run a program: polkit without a prompt when an
    /// action is named (`None` = everyone), the service lock is not held, and every caller together
    /// gets at most a few calls a second (`RateLimit`), so a flood cannot keep root forking.
    Probe(Option<&'static str>),
    /// Polkit without a prompt; not logged.
    Read(&'static str),
    /// Like `Read`, but the service lock is not held: the method serializes its own state and
    /// must never keep changes of the service waiting (live views poll every second).
    Watch(&'static str),
    /// Reads something private: polkit with a prompt, audit log.
    ReadAsk(&'static str),
    /// Only asks for the password now: automation gate, polkit with a prompt. The answer is the reply.
    Ask(&'static str),
    /// Automation gate, polkit with a prompt, audit log, `Changed` signal.
    Change(&'static str),
    /// No polkit: the service itself accepts only the caller of an earlier, authorized change.
    Owner,
    /// Stops the caller's own running job: automation gate, no polkit, never waits for that job.
    Stop,
}

type Run = Box<dyn FnOnce(&Caller) -> Result<Reply> + Send>;

/// A validated request that has not been authorized yet.
pub struct Prepared {
    pub access: Access,
    /// What the audit log keeps: names, never values that could be secret.
    pub request: Value,
    pub run: Run,
}

impl Prepared {
    pub fn new(
        access: Access,
        request: Value,
        run: impl FnOnce(&Caller) -> Result<Reply> + Send + 'static,
    ) -> Self {
        Self { access, request, run: Box::new(run) }
    }
}

/// A signal of a running job.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Event<'a> {
    Progress { token: &'a str, phase: &'a str, percent: f64, text: &'a str },
    Output { token: &'a str, line: &'a str },
    Step { token: &'a str, phase: &'a str, package: &'a str, percent: f64, text: &'a str },
    Question { destination: Option<&'a str>, token: &'a str, qid: &'a str, questions: &'a str },
    /// Byte counts of a parallel download (JSON), at most ten a second.
    Transfer { token: &'a str, data: &'a str },
}

/// What a running job may do with the bus.
pub trait Bus: Send + Sync {
    /// Nobody listening is not an error.
    fn emit(&self, info: &'static Info, event: Event<'_>);
    /// Is this unique name still connected? `false` when it cannot be told.
    fn has_name(&self, name: &str) -> bool;
}

pub trait Service: Send + Sync + 'static {
    fn info(&self) -> &'static Info;
    /// Parse and validate. `method` is the contract name (aliases are already resolved).
    fn prepare(self: Arc<Self>, method: &str, body: &Body) -> Result<Prepared>;
    /// True while the helper must not exit (a countdown is running).
    fn busy(&self) -> bool {
        false
    }
    /// True when the service does its own locking (long jobs that answer `Busy` instead of waiting).
    fn locks_itself(&self) -> bool {
        false
    }
    /// Polkit is being asked (`open`), or the request ended before it ran. Never called with
    /// `open = false` for a request that runs.
    fn asking(&self, _method: &str, _request: &Value, _caller: &Caller, _open: bool) {}
    /// The bus this service is on; without this call its signals go nowhere.
    fn connect(&self, _bus: Arc<dyn Bus>) {}
    /// Called once this process owns the bus name.
    fn start(&self) {}
    /// Called before the process ends.
    fn stop(&self) {}
}

/// Decode the arguments. The signature was already compared with the contract.
pub fn args<T>(body: &Body) -> Result<T>
where
    T: for<'d> zbus::zvariant::DynamicDeserialize<'d>,
{
    body.deserialize().map_err(|e| HelperError::invalid(format!("the arguments cannot be read: {e}")))
}

/// A small limit on open (unauthenticated) queries that make root run programs: at most `max` calls
/// in any `per` window, for all callers together. More = `Busy` at once (nothing runs).
pub struct RateLimit {
    calls: std::sync::Mutex<std::collections::VecDeque<std::time::Instant>>,
    max: usize,
    per: std::time::Duration,
}

impl RateLimit {
    pub const fn new(max: usize, per: std::time::Duration) -> Self {
        Self { calls: std::sync::Mutex::new(std::collections::VecDeque::new()), max, per }
    }

    pub fn check(&self, what: &str) -> Result<()> {
        let now = std::time::Instant::now();
        let mut calls = self.calls.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        while calls.front().is_some_and(|t| now.duration_since(*t) >= self.per) {
            calls.pop_front();
        }
        if calls.len() >= self.max {
            return Err(HelperError::new(Kind::Busy, format!("{what} was asked too often; try again in a moment")));
        }
        calls.push_back(now);
        Ok(())
    }
}

/// `as`/`s` values for the audit log, cut to a readable length.
pub fn brief(s: &str) -> String {
    s.chars().take(40).collect()
}

pub fn not_supported(method: &str) -> HelperError {
    HelperError::new(
        Kind::NotSupported,
        format!("{method} is not part of this helper version yet: nothing was changed"),
    )
}

/// `a{sv}` request options; every key must be taken, so a misspelled or unknown one is an error
/// instead of being silently ignored.
pub struct Options(HashMap<String, OwnedValue>);

impl Options {
    pub fn new(map: HashMap<String, OwnedValue>) -> Self {
        Self(map)
    }

    fn wrong<T>(key: &str, want: &str) -> Result<T> {
        Err(HelperError::invalid(format!("{key} must be {want}")))
    }

    pub fn text(&mut self, key: &str) -> Result<Option<String>> {
        match self.0.remove(key).as_deref() {
            None => Ok(None),
            Some(ZValue::Str(s)) => Ok(Some(s.to_string())),
            Some(_) => Self::wrong(key, "a text"),
        }
    }

    pub fn flag(&mut self, key: &str) -> Result<Option<bool>> {
        match self.0.remove(key).as_deref() {
            None => Ok(None),
            Some(ZValue::Bool(b)) => Ok(Some(*b)),
            Some(_) => Self::wrong(key, "true or false"),
        }
    }

    pub fn number(&mut self, key: &str) -> Result<Option<i64>> {
        match self.0.remove(key).as_deref() {
            None => Ok(None),
            Some(ZValue::I32(n)) => Ok(Some(i64::from(*n))),
            Some(ZValue::U32(n)) => Ok(Some(i64::from(*n))),
            Some(ZValue::I64(n)) => Ok(Some(*n)),
            Some(_) => Self::wrong(key, "a number"),
        }
    }

    /// A list of texts, or one text with commas (the clients send both forms).
    pub fn texts(&mut self, key: &str) -> Result<Option<Vec<String>>> {
        match self.0.remove(key).as_deref() {
            None => Ok(None),
            Some(ZValue::Str(s)) => Ok(Some(
                s.split(',').map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).collect(),
            )),
            Some(ZValue::Array(a)) => a
                .iter()
                .map(|v| match v {
                    ZValue::Str(s) => Ok(s.to_string()),
                    _ => Self::wrong(key, "a list of texts"),
                })
                .collect::<Result<Vec<_>>>()
                .map(Some),
            Some(_) => Self::wrong(key, "a list of texts"),
        }
    }

    pub fn finish(self) -> Result<()> {
        match self.0.keys().next() {
            None => Ok(()),
            Some(k) => Err(HelperError::invalid(format!(
                "unknown option {:?}",
                k.chars().take(40).collect::<String>()
            ))),
        }
    }
}
