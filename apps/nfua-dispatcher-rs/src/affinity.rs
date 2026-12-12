//! CPU sets and the OS backend for thread affinity and nice levels.
//!
//! [`AffinityBackend`] hides the system calls: [`LiveBackend`] really calls
//! `sched_setaffinity` / `setpriority`, [`DryRunBackend`] reads the real values but
//! only records what it would change, and [`MockBackend`] is fully in memory for tests.

use serde::{Serialize, Serializer};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::PathBuf;

// ------------------------------------------------------------------ CpuSet

/// Sorted set of CPU numbers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CpuSet(BTreeSet<usize>);

impl Serialize for CpuSet {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_list())
    }
}

impl FromIterator<usize> for CpuSet {
    fn from_iter<I: IntoIterator<Item = usize>>(iter: I) -> Self {
        CpuSet(iter.into_iter().collect())
    }
}

impl CpuSet {
    pub fn new() -> Self {
        CpuSet(BTreeSet::new())
    }
    /// Parse a kernel CPU list (`0-7,16-23`).
    pub fn parse_list(text: &str) -> Self {
        let mut out = BTreeSet::new();
        for part in text.trim().split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            if let Some((a, b)) = part.split_once('-') {
                if let (Ok(a), Ok(b)) = (a.trim().parse::<usize>(), b.trim().parse::<usize>()) {
                    if a <= b && b < 8192 {
                        out.extend(a..=b);
                    }
                }
            } else if let Ok(v) = part.parse::<usize>() {
                if v < 8192 {
                    out.insert(v);
                }
            }
        }
        CpuSet(out)
    }
    /// Kernel CPU list text (`0-7,16-23`).
    pub fn to_list(&self) -> String {
        let mut parts = Vec::new();
        let mut iter = self.0.iter().copied().peekable();
        while let Some(start) = iter.next() {
            let mut end = start;
            while iter.peek() == Some(&(end + 1)) {
                end = iter.next().unwrap_or(end);
            }
            parts.push(if start == end { start.to_string() } else { format!("{start}-{end}") });
        }
        parts.join(",")
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn contains(&self, cpu: usize) -> bool {
        self.0.contains(&cpu)
    }
    pub fn first(&self) -> Option<usize> {
        self.0.iter().next().copied()
    }
    pub fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().copied()
    }
    pub fn to_vec(&self) -> Vec<usize> {
        self.0.iter().copied().collect()
    }
    pub fn intersect(&self, other: &CpuSet) -> CpuSet {
        CpuSet(self.0.intersection(&other.0).copied().collect())
    }
    pub fn union(&self, other: &CpuSet) -> CpuSet {
        CpuSet(self.0.union(&other.0).copied().collect())
    }
    pub fn difference(&self, other: &CpuSet) -> CpuSet {
        CpuSet(self.0.difference(&other.0).copied().collect())
    }
}

// ------------------------------------------------------------------ Backend trait

/// One change the dispatcher made (or would make in a dry run).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Action {
    Affinity { tid: u32, cpus: String },
    Nice { tid: u32, nice: i32 },
}

pub trait AffinityBackend {
    /// True when changes reach real processes.
    fn is_live(&self) -> bool;
    /// Thread IDs of a process (`/proc/<pid>/task/*`).
    fn list_tids(&self, pid: u32) -> Vec<u32>;
    /// Process start time (clock ticks since boot) for PID-reuse checks.
    fn start_time(&self, pid: u32) -> Option<u64>;
    fn get_affinity(&self, tid: u32) -> io::Result<CpuSet>;
    fn set_affinity(&mut self, tid: u32, cpus: &CpuSet) -> io::Result<()>;
    fn get_nice(&self, tid: u32) -> io::Result<i32>;
    fn set_nice(&mut self, tid: u32, nice: i32) -> io::Result<()>;
    /// Lowest nice value this process may set (from `RLIMIT_NICE` / root).
    fn nice_floor(&self) -> i32;
    /// Changes recorded so far (dry run / mock); live backend returns its log too.
    fn take_actions(&mut self) -> Vec<Action>;
}

// ------------------------------------------------------------------ Live backend

/// Real system calls. Only ever constructed after the dry-run gate.
pub struct LiveBackend {
    proc_: PathBuf,
    log: Vec<Action>,
}

impl LiveBackend {
    pub fn new() -> Self {
        LiveBackend { proc_: PathBuf::from("/proc"), log: Vec::new() }
    }
}

impl Default for LiveBackend {
    fn default() -> Self {
        Self::new()
    }
}

pub fn proc_tids(proc_: &std::path::Path, pid: u32) -> Vec<u32> {
    let mut out: Vec<u32> = fs::read_dir(proc_.join(pid.to_string()).join("task"))
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().to_str().and_then(|s| s.parse().ok()))
                .collect()
        })
        .unwrap_or_default();
    out.sort_unstable();
    out
}

/// Field 22 (`starttime`) of `/proc/<pid>/stat`.
pub fn proc_start_time(proc_: &std::path::Path, pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(proc_.join(pid.to_string()).join("stat")).ok()?;
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(19)?.parse().ok()
}

/// Lowest nice value allowed for this process.
pub fn live_nice_floor() -> i32 {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return -20;
    }
    let mut rl = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: valid pointer to a local rlimit.
    let ok = unsafe { libc::getrlimit(libc::RLIMIT_NICE, &mut rl) } == 0;
    if !ok {
        return 20;
    }
    let cur = rl.rlim_cur.min(40) as i32;
    (20 - cur).clamp(-20, 20)
}

fn live_get_affinity(tid: u32) -> io::Result<CpuSet> {
    // SAFETY: zeroed cpu_set_t is a valid empty set; pointer and size match.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(tid as libc::pid_t, std::mem::size_of::<libc::cpu_set_t>(), &mut set) != 0 {
            return Err(io::Error::last_os_error());
        }
        let max = 8 * std::mem::size_of::<libc::cpu_set_t>();
        Ok((0..max).filter(|c| libc::CPU_ISSET(*c, &set)).collect())
    }
}

fn live_set_affinity(tid: u32, cpus: &CpuSet) -> io::Result<()> {
    if cpus.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty CPU set"));
    }
    // SAFETY: zeroed cpu_set_t is valid; CPU_SET bounds are checked below.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        let max = 8 * std::mem::size_of::<libc::cpu_set_t>();
        for c in cpus.iter().filter(|c| *c < max) {
            libc::CPU_SET(c, &mut set);
        }
        if libc::sched_setaffinity(tid as libc::pid_t, std::mem::size_of::<libc::cpu_set_t>(), &set) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn live_get_nice(tid: u32) -> io::Result<i32> {
    // getpriority can legitimately return -1, so clear errno first.
    // SAFETY: __errno_location returns this thread's errno slot.
    unsafe {
        *libc::__errno_location() = 0;
        let v = libc::getpriority(libc::PRIO_PROCESS, tid as libc::id_t);
        if v == -1 && *libc::__errno_location() != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(v)
    }
}

fn live_set_nice(tid: u32, nice: i32) -> io::Result<()> {
    // SAFETY: plain system call.
    if unsafe { libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, nice.clamp(-20, 19)) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl AffinityBackend for LiveBackend {
    fn is_live(&self) -> bool {
        true
    }
    fn list_tids(&self, pid: u32) -> Vec<u32> {
        proc_tids(&self.proc_, pid)
    }
    fn start_time(&self, pid: u32) -> Option<u64> {
        proc_start_time(&self.proc_, pid)
    }
    fn get_affinity(&self, tid: u32) -> io::Result<CpuSet> {
        live_get_affinity(tid)
    }
    fn set_affinity(&mut self, tid: u32, cpus: &CpuSet) -> io::Result<()> {
        live_set_affinity(tid, cpus)?;
        self.log.push(Action::Affinity { tid, cpus: cpus.to_list() });
        Ok(())
    }
    fn get_nice(&self, tid: u32) -> io::Result<i32> {
        live_get_nice(tid)
    }
    fn set_nice(&mut self, tid: u32, nice: i32) -> io::Result<()> {
        live_set_nice(tid, nice)?;
        self.log.push(Action::Nice { tid, nice });
        Ok(())
    }
    fn nice_floor(&self) -> i32 {
        live_nice_floor()
    }
    fn take_actions(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.log)
    }
}

// ------------------------------------------------------------------ Dry run backend

/// Reads real affinities / nice values but never changes them; keeps a virtual
/// overlay so later reads reflect what "would" have been set.
pub struct DryRunBackend {
    proc_: PathBuf,
    aff: BTreeMap<u32, CpuSet>,
    nice: BTreeMap<u32, i32>,
    log: Vec<Action>,
}

impl DryRunBackend {
    pub fn new() -> Self {
        DryRunBackend { proc_: PathBuf::from("/proc"), aff: BTreeMap::new(), nice: BTreeMap::new(), log: Vec::new() }
    }
}

impl Default for DryRunBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl AffinityBackend for DryRunBackend {
    fn is_live(&self) -> bool {
        false
    }
    fn list_tids(&self, pid: u32) -> Vec<u32> {
        proc_tids(&self.proc_, pid)
    }
    fn start_time(&self, pid: u32) -> Option<u64> {
        proc_start_time(&self.proc_, pid)
    }
    fn get_affinity(&self, tid: u32) -> io::Result<CpuSet> {
        match self.aff.get(&tid) {
            Some(s) => Ok(s.clone()),
            None => live_get_affinity(tid),
        }
    }
    fn set_affinity(&mut self, tid: u32, cpus: &CpuSet) -> io::Result<()> {
        self.aff.insert(tid, cpus.clone());
        self.log.push(Action::Affinity { tid, cpus: cpus.to_list() });
        Ok(())
    }
    fn get_nice(&self, tid: u32) -> io::Result<i32> {
        match self.nice.get(&tid) {
            Some(n) => Ok(*n),
            None => live_get_nice(tid),
        }
    }
    fn set_nice(&mut self, tid: u32, nice: i32) -> io::Result<()> {
        self.nice.insert(tid, nice);
        self.log.push(Action::Nice { tid, nice });
        Ok(())
    }
    fn nice_floor(&self) -> i32 {
        live_nice_floor()
    }
    fn take_actions(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.log)
    }
}

// ------------------------------------------------------------------ Mock backend

#[derive(Debug, Clone)]
pub struct MockThread {
    pub cpus: CpuSet,
    pub nice: i32,
}

/// Fully in-memory processes for tests.
#[derive(Debug, Clone, Default)]
pub struct MockBackend {
    pub procs: BTreeMap<u32, (u64, Vec<u32>)>,
    pub threads: BTreeMap<u32, MockThread>,
    pub floor: i32,
    pub log: Vec<Action>,
}

impl MockBackend {
    pub fn new(floor: i32) -> Self {
        MockBackend { floor, ..Default::default() }
    }
    pub fn add_process(&mut self, pid: u32, start: u64, tids: &[u32], cpus: &CpuSet, nice: i32) {
        self.procs.insert(pid, (start, tids.to_vec()));
        for t in tids {
            self.threads.insert(*t, MockThread { cpus: cpus.clone(), nice });
        }
    }
    /// Spawn a new thread inheriting the creator's current state (like `clone`).
    pub fn spawn_thread(&mut self, pid: u32, creator: u32, tid: u32) {
        let st = self.threads.get(&creator).cloned().unwrap_or(MockThread { cpus: CpuSet::new(), nice: 0 });
        self.threads.insert(tid, st);
        if let Some(p) = self.procs.get_mut(&pid) {
            p.1.push(tid);
        }
    }
    pub fn remove_process(&mut self, pid: u32) {
        if let Some((_, tids)) = self.procs.remove(&pid) {
            for t in tids {
                self.threads.remove(&t);
            }
        }
    }
    pub fn thread(&self, tid: u32) -> &MockThread {
        &self.threads[&tid]
    }
}

impl AffinityBackend for MockBackend {
    fn is_live(&self) -> bool {
        false
    }
    fn list_tids(&self, pid: u32) -> Vec<u32> {
        self.procs.get(&pid).map(|p| p.1.clone()).unwrap_or_default()
    }
    fn start_time(&self, pid: u32) -> Option<u64> {
        self.procs.get(&pid).map(|p| p.0)
    }
    fn get_affinity(&self, tid: u32) -> io::Result<CpuSet> {
        self.threads
            .get(&tid)
            .map(|t| t.cpus.clone())
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ESRCH))
    }
    fn set_affinity(&mut self, tid: u32, cpus: &CpuSet) -> io::Result<()> {
        let t = self.threads.get_mut(&tid).ok_or_else(|| io::Error::from_raw_os_error(libc::ESRCH))?;
        t.cpus = cpus.clone();
        self.log.push(Action::Affinity { tid, cpus: cpus.to_list() });
        Ok(())
    }
    fn get_nice(&self, tid: u32) -> io::Result<i32> {
        self.threads.get(&tid).map(|t| t.nice).ok_or_else(|| io::Error::from_raw_os_error(libc::ESRCH))
    }
    fn set_nice(&mut self, tid: u32, nice: i32) -> io::Result<()> {
        let floor = self.floor;
        let t = self.threads.get_mut(&tid).ok_or_else(|| io::Error::from_raw_os_error(libc::ESRCH))?;
        if nice < floor && nice < t.nice {
            return Err(io::Error::from_raw_os_error(libc::EACCES));
        }
        t.nice = nice;
        self.log.push(Action::Nice { tid, nice });
        Ok(())
    }
    fn nice_floor(&self) -> i32 {
        self.floor
    }
    fn take_actions(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.log)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpuset_roundtrip() {
        let s = CpuSet::parse_list("0-7,16-23, 30");
        assert_eq!(s.len(), 17);
        assert_eq!(s.to_list(), "0-7,16-23,30");
        assert_eq!(CpuSet::parse_list("").to_list(), "");
        assert_eq!(CpuSet::parse_list("3").to_list(), "3");
        let a = CpuSet::parse_list("0-7");
        let b = CpuSet::parse_list("4-11");
        assert_eq!(a.intersect(&b).to_list(), "4-7");
        assert_eq!(a.union(&b).to_list(), "0-11");
        assert_eq!(a.difference(&b).to_list(), "0-3");
        assert_eq!(serde_json::to_string(&a).unwrap(), "\"0-7\"");
    }

    #[test]
    fn mock_respects_nice_floor() {
        let mut m = MockBackend::new(20); // RLIMIT_NICE = 0: may only raise nice
        m.add_process(10, 1, &[10], &CpuSet::parse_list("0-3"), 0);
        assert!(m.set_nice(10, -5).is_err());
        assert!(m.set_nice(10, 5).is_ok());
        assert!(m.set_nice(10, 0).is_err(), "unprivileged cannot lower back below floor");
    }

    #[test]
    fn live_reads_own_thread_only() {
        // Read-only: never changes anything.
        let me = std::process::id();
        let set = live_get_affinity(me).unwrap();
        assert!(!set.is_empty());
        assert!(live_get_nice(me).is_ok());
        assert!(proc_start_time(std::path::Path::new("/proc"), me).is_some());
        assert!(proc_tids(std::path::Path::new("/proc"), me).contains(&me));
    }
}
