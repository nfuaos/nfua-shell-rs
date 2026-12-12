//! A kernel stand-in: keeps the active and staged rulesets in memory, records every call, and can
//! be told to fail at a given step. Used for every helper whose root is not `/`.

use super::abi::{FwEvent, FwIdent};
use super::{Compiled, Guard, KernelStatus};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

#[derive(Debug, Default)]
pub struct FakeState {
    pub active: Option<(Compiled, u64)>,
    pub staged: Option<(Compiled, u64)>,
    pub calls: Vec<String>,
    pub monitor: bool,
    pub hits: BTreeMap<u32, (u64, u64)>,
    pub events: Vec<FwEvent>,
    /// Identities by path (`ident_of` falls back to `stat` below the test root otherwise).
    pub idents: BTreeMap<String, FwIdent>,
    /// What `exe_idents` reports (`None` = programs not loaded).
    pub exes: Option<std::collections::HashMap<u32, FwIdent>>,
}

#[derive(Debug, Default)]
pub struct FakeGuard {
    pub state: Mutex<FakeState>,
    /// Make `stage` fail (a verifier or map error).
    pub fail_stage: Mutex<Option<String>>,
    /// Make `commit` fail.
    pub fail_commit: Mutex<Option<String>>,
    /// Make `commit` switch to the new ruleset and then fail (a later step went wrong).
    pub fail_after_switch: Mutex<Option<String>>,
    /// The programs cannot be loaded here (reported by `status`).
    pub unavailable: Mutex<Option<String>>,
    /// Make `set_monitor(true)` fail.
    pub fail_monitor: Mutex<Option<String>>,
}

impl FakeGuard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn calls(&self) -> Vec<String> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).calls.clone()
    }

    pub fn active(&self) -> Option<(Compiled, u64)> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).active.clone()
    }

    fn st(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Guard for FakeGuard {
    fn status(&self) -> KernelStatus {
        let st = self.st();
        let err = self.unavailable.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default();
        match &st.active {
            Some((c, g)) => KernelStatus {
                loaded: true,
                hooks: c.hooks.iter().map(|h| h.name().to_string()).collect(),
                generation: *g,
                mode: c.mode,
                flags: c.flags,
                error: err,
                lockdown: "none".into(),
                stats: BTreeMap::new(),
            },
            None => KernelStatus { error: err, lockdown: "none".into(), ..KernelStatus::default() },
        }
    }

    fn ident_of(&self, path: &Path) -> std::io::Result<FwIdent> {
        if let Some(k) = self.st().idents.get(&path.to_string_lossy().into_owned()) {
            return Ok(*k);
        }
        super::ident::ident_stat(path)
    }

    fn stage(&self, c: &Compiled, generation: u64) -> Result<(), String> {
        self.st().calls.push(format!("stage {generation} hooks={}", c.hooks.len()));
        if let Some(e) = self.unavailable.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            if !c.is_empty() {
                return Err(e);
            }
        }
        if let Some(e) = self.fail_stage.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            return Err(e);
        }
        self.st().staged = Some((c.clone(), generation));
        Ok(())
    }

    fn commit(&self, c: &Compiled, generation: u64) -> Result<(), String> {
        let mut st = self.st();
        st.calls.push(format!("commit {generation}"));
        if let Some(e) = self.fail_commit.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            return Err(e);
        }
        if st.staged.as_ref().map(|s| s.1) != Some(generation) {
            return Err("commit without stage".into());
        }
        st.staged = None;
        st.active = if c.is_empty() { None } else { Some((c.clone(), generation)) };
        if let Some(e) = self.fail_after_switch.lock().unwrap_or_else(|e| e.into_inner()).take() {
            return Err(e);
        }
        Ok(())
    }

    fn abandon(&self, _c: &Compiled) {
        let mut st = self.st();
        st.calls.push("abandon".into());
        st.staged = None;
    }

    fn unload(&self) -> Result<(), String> {
        let mut st = self.st();
        st.calls.push("unload".into());
        st.active = None;
        st.staged = None;
        Ok(())
    }

    fn set_monitor(&self, on: bool) -> Result<(), String> {
        if on {
            if let Some(e) = self.fail_monitor.lock().unwrap_or_else(|e| e.into_inner()).clone() {
                return Err(e);
            }
        }
        let mut st = self.st();
        st.calls.push(format!("monitor {on}"));
        st.monitor = on;
        Ok(())
    }

    fn hits(&self) -> BTreeMap<u32, (u64, u64)> {
        self.st().hits.clone()
    }

    fn sk_map(&self) -> Option<(u32, std::os::fd::OwnedFd)> {
        None
    }

    fn drain_events(&self) -> Vec<FwEvent> {
        std::mem::take(&mut self.st().events)
    }

    fn exe_idents(&self) -> Option<std::collections::HashMap<u32, FwIdent>> {
        self.st().exes.clone()
    }
}
