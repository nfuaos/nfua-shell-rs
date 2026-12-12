//! Dispatch state machine: Idle → GamingPinned ⇄ GamingSpill → Idle, with per-thread
//! save / restore of affinity and nice, CPU-load measurement and self-learned profiles.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;

use crate::affinity::{AffinityBackend, CpuSet};
use crate::classifier::{Class, Classified};
use crate::config::{self, Config, Hint, Profiles, Rule};
use crate::topology::Topology;

// ------------------------------------------------------------------ CPU load

/// Per-CPU (busy, total) jiffies from `/proc/stat`.
#[derive(Debug, Clone, Default)]
pub struct CpuSample {
    pub per_cpu: BTreeMap<usize, (u64, u64)>,
}

pub fn parse_proc_stat(text: &str) -> CpuSample {
    let mut per_cpu = BTreeMap::new();
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("cpu") else { continue };
        if !rest.starts_with(|c: char| c.is_ascii_digit()) {
            continue; // aggregate "cpu " line
        }
        let mut it = rest.split_whitespace();
        let Some(id) = it.next().and_then(|s| s.parse::<usize>().ok()) else { continue };
        let v: Vec<u64> = it.take(8).filter_map(|s| s.parse().ok()).collect();
        if v.len() < 4 {
            continue;
        }
        let total: u64 = v.iter().sum();
        let idle = v[3] + v.get(4).copied().unwrap_or(0);
        per_cpu.insert(id, (total.saturating_sub(idle), total));
    }
    CpuSample { per_cpu }
}

pub fn read_cpu_sample(proc_: &std::path::Path) -> Option<CpuSample> {
    std::fs::read_to_string(proc_.join("stat")).ok().map(|t| parse_proc_stat(&t))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Util {
    /// Utilization of the game lane (`ccd0_pct`).
    pub game_pct: f64,
    /// Utilization of the background lane (`ccd1_pct`).
    pub bg_pct: f64,
    pub total_pct: f64,
    pub per_cpu: Vec<f64>,
}

pub fn compute_util(prev: &CpuSample, cur: &CpuSample, topo: &Topology) -> Util {
    let pct = |set: &CpuSet| -> f64 {
        let (mut b, mut t) = (0u64, 0u64);
        for c in set.iter() {
            if let (Some(p), Some(n)) = (prev.per_cpu.get(&c), cur.per_cpu.get(&c)) {
                b += n.0.saturating_sub(p.0);
                t += n.1.saturating_sub(p.1);
            }
        }
        if t == 0 {
            0.0
        } else {
            (b as f64 * 100.0 / t as f64).clamp(0.0, 100.0)
        }
    };
    let per_cpu = topo
        .all_cpus
        .iter()
        .map(|c| pct(&[c].into_iter().collect()))
        .collect();
    Util {
        game_pct: pct(&topo.game_cpus),
        bg_pct: if topo.bg_cpus.is_empty() { 0.0 } else { pct(&topo.bg_cpus) },
        total_pct: pct(&topo.all_cpus),
        per_cpu,
    }
}

// ------------------------------------------------------------------ state

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Idle,
    GamingPinned,
    GamingSpill,
}

impl Mode {
    pub fn label(self, split: bool) -> &'static str {
        match (self, split) {
            (Mode::Idle, _) => "IDLE",
            (Mode::GamingPinned, true) => "GAMING · CCD0 LOCKED",
            (Mode::GamingPinned, false) => "GAMING · PRIORITY BOOST",
            (Mode::GamingSpill, _) => "SPILLING · ALL CORES",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Game,
    Support,
    Background,
}

#[derive(Debug, Clone)]
struct SavedThread {
    orig_cpus: CpuSet,
    orig_nice: i32,
    applied_cpus: Option<CpuSet>,
    applied_nice: Option<i32>,
}

#[derive(Debug, Clone)]
struct Placed {
    start: u64,
    name: String,
    reason: String,
    role: Role,
    base_cpus: CpuSet,
    base_nice: i32,
    threads: BTreeMap<u32, SavedThread>,
    cpu_pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub t: f64,
    pub text: String,
}

#[derive(Debug, Clone)]
struct Session {
    key: String,
    name: String,
    since: f64,
    forced_all: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Row {
    pub pid: u32,
    pub name: String,
    pub role: Role,
    pub threads: usize,
    pub cpu_pct: f64,
    pub cpus: String,
    pub nice: Option<i32>,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GameInfo {
    pub name: String,
    pub key: String,
    pub seconds: f64,
    pub hint: Hint,
    pub all_cores_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopoSummary {
    pub cpu_model: String,
    pub kind: String,
    pub badge: String,
    pub game_label: String,
    pub bg_label: String,
    pub game_cpus: String,
    pub bg_cpus: String,
    pub split: bool,
    pub sched_ext: String,
}

impl TopoSummary {
    pub fn of(t: &Topology) -> Self {
        TopoSummary {
            cpu_model: t.cpu_model.clone(),
            kind: t.kind.label().into(),
            badge: t.badge(),
            game_label: t.game_label.clone(),
            bg_label: t.bg_label.clone(),
            game_cpus: t.game_cpus.to_list(),
            bg_cpus: t.bg_cpus.to_list(),
            split: t.has_split(),
            sched_ext: t.sched_ext.label(),
        }
    }
}

/// Status file written to `$XDG_RUNTIME_DIR/nfua-dispatcher/state.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub version: u32,
    pub pid: u32,
    pub time: f64,
    pub live: bool,
    pub running: bool,
    pub mode: Mode,
    pub mode_label: String,
    pub topology: TopoSummary,
    pub util: Util,
    pub game: Option<GameInfo>,
    pub games: Vec<Row>,
    pub background: Vec<Row>,
    pub events: Vec<Event>,
    pub errors: u64,
}

// ------------------------------------------------------------------ engine

pub struct Engine<B: AffinityBackend> {
    pub topo: Topology,
    pub cfg: Config,
    pub backend: B,
    pub mode: Mode,
    pub util: Util,
    pub profiles: Profiles,
    /// Where profiles are saved (`None` = never saved, e.g. tests and plans).
    pub profiles_dir: Option<PathBuf>,
    pub errors: u64,
    hi_ticks: u32,
    lo_ticks: u32,
    placed: BTreeMap<u32, Placed>,
    prev_cpu: Option<CpuSample>,
    prev_ticks: HashMap<u32, (u64, u64)>,
    events: VecDeque<Event>,
    session: Option<Session>,
    last_now: Option<f64>,
    last_save: f64,
    profiles_dirty: bool,
    clk_tck: f64,
}

const MAX_EVENTS: usize = 40;

fn clk_tck() -> f64 {
    // SAFETY: sysconf has no preconditions.
    let v = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if v > 0 {
        v as f64
    } else {
        100.0
    }
}

impl<B: AffinityBackend> Engine<B> {
    pub fn new(topo: Topology, cfg: Config, backend: B, profiles: Profiles) -> Self {
        Engine {
            topo,
            cfg,
            backend,
            mode: Mode::Idle,
            util: Util::default(),
            profiles,
            profiles_dir: None,
            errors: 0,
            hi_ticks: 0,
            lo_ticks: 0,
            placed: BTreeMap::new(),
            prev_cpu: None,
            prev_ticks: HashMap::new(),
            events: VecDeque::new(),
            session: None,
            last_now: None,
            last_save: 0.0,
            profiles_dirty: false,
            clk_tck: clk_tck(),
        }
    }

    pub fn event(&mut self, now: f64, text: impl Into<String>) {
        self.events.push_back(Event { t: now, text: text.into() });
        while self.events.len() > MAX_EVENTS {
            self.events.pop_front();
        }
    }

    pub fn events(&self) -> impl Iterator<Item = &Event> {
        self.events.iter()
    }

    /// Feed a fresh `/proc/stat` sample, then step.
    pub fn tick(&mut self, procs: &[Classified], sample: Option<CpuSample>, now: f64) {
        if let Some(cur) = sample {
            if let Some(prev) = &self.prev_cpu {
                self.util = compute_util(prev, &cur, &self.topo);
            }
            self.prev_cpu = Some(cur);
        }
        let util = self.util.clone();
        self.step(procs, util, now);
    }

    /// Record CPU / per-process tick baselines without dispatching anything.
    pub fn observe(&mut self, procs: &[Classified], sample: Option<CpuSample>, now: f64) {
        if let Some(cur) = sample {
            self.prev_cpu = Some(cur);
        }
        self.prev_ticks = procs.iter().map(|c| (c.pid, (c.start, c.cpu_ticks))).collect();
        self.last_now = Some(now);
    }

    /// Game lane load that a spilled game would put on the game lane alone.
    fn demand_pct(&self) -> f64 {
        match self.mode {
            Mode::GamingSpill => {
                let all = self.topo.all_cpus.len().max(1) as f64;
                let game = self.topo.game_cpus.len().max(1) as f64;
                self.util.total_pct * all / game
            }
            _ => self.util.game_pct,
        }
    }

    /// One dispatch step with a given utilization (tests call this directly).
    pub fn step(&mut self, procs: &[Classified], util: Util, now: f64) {
        let dt = self.last_now.map(|l| (now - l).max(0.0)).unwrap_or(self.cfg.interval_ms as f64 / 1000.0);
        self.last_now = Some(now);
        self.util = util;

        // Per-process CPU % (100 = one full CPU).
        let mut pct: HashMap<u32, f64> = HashMap::new();
        let mut next_ticks = HashMap::new();
        for c in procs {
            if let Some((start, t)) = self.prev_ticks.get(&c.pid) {
                if *start == c.start && dt > 0.0 {
                    pct.insert(c.pid, c.cpu_ticks.saturating_sub(*t) as f64 / self.clk_tck / dt * 100.0);
                }
            }
            next_ticks.insert(c.pid, (c.start, c.cpu_ticks));
        }
        self.prev_ticks = next_ticks;

        let games: Vec<&Classified> = procs.iter().filter(|c| c.class == Class::Game).collect();
        if games.is_empty() {
            if self.mode != Mode::Idle || !self.placed.is_empty() {
                self.end_session(now);
            }
            return;
        }

        // Primary game: the busiest / most threaded game process.
        let primary = games
            .iter()
            .max_by(|a, b| {
                let ka = (a.threads, pct.get(&a.pid).copied().unwrap_or(0.0) as u64);
                let kb = (b.threads, pct.get(&b.pid).copied().unwrap_or(0.0) as u64);
                ka.cmp(&kb).then(b.pid.cmp(&a.pid))
            })
            .copied()
            .cloned()
            .unwrap_or_else(|| games[0].clone());
        let split = self.topo.has_split();

        if self.session.as_ref().map(|s| s.key != primary.key).unwrap_or(true) {
            if self.session.is_some() {
                self.finish_profile(now);
            }
            let rule = self.cfg.rules.get(&primary.key).copied();
            let learned = self.profiles.get(&primary.key).map(|p| p.hint);
            let forced_all = if games.iter().any(|g| g.all_cores) {
                Some("rule: all cores".to_string())
            } else if rule.is_none() && learned == Some(Hint::PreferAllCores) {
                Some("learned: prefers all cores".to_string())
            } else {
                None
            };
            let prof = self.profiles.entry(primary.key.clone()).or_default();
            prof.sessions += 1;
            self.profiles_dirty = true;
            let lane = if split {
                format!("{} ({})", self.topo.game_label, self.topo.game_cpus.to_list())
            } else {
                "priority boost".into()
            };
            self.event(now, format!("Game detected: {} [{}] → {}", primary.name, primary.reason, lane));
            self.session = Some(Session { key: primary.key.clone(), name: primary.name.clone(), since: now, forced_all });
            self.mode = Mode::GamingPinned;
            self.hi_ticks = 0;
            self.lo_ticks = 0;
        }

        // Spill state machine.
        let forced = self.session.as_ref().and_then(|s| s.forced_all.clone());
        if split {
            if let Some(why) = forced {
                if self.mode != Mode::GamingSpill {
                    self.mode = Mode::GamingSpill;
                    self.event(now, format!("All cores for {} ({why})", primary.name));
                }
            } else {
                match self.mode {
                    Mode::Idle | Mode::GamingPinned => {
                        self.mode = Mode::GamingPinned;
                        if self.util.game_pct >= self.cfg.spill_high_pct {
                            self.hi_ticks += 1;
                        } else {
                            self.hi_ticks = 0;
                        }
                        if self.hi_ticks >= self.cfg.spill_up_ticks {
                            self.mode = Mode::GamingSpill;
                            self.hi_ticks = 0;
                            self.lo_ticks = 0;
                            self.profiles.entry(primary.key.clone()).or_default().spill_count += 1;
                            self.event(
                                now,
                                format!("Spill: {} at {:.0}% → all cores", self.topo.game_label, self.util.game_pct),
                            );
                        }
                    }
                    Mode::GamingSpill => {
                        if self.demand_pct() < self.cfg.spill_low_pct {
                            self.lo_ticks += 1;
                        } else {
                            self.lo_ticks = 0;
                        }
                        if self.lo_ticks >= self.cfg.spill_down_ticks {
                            self.mode = Mode::GamingPinned;
                            self.lo_ticks = 0;
                            self.hi_ticks = 0;
                            self.event(now, format!("Load settled → back to {}", self.topo.game_label));
                        }
                    }
                }
            }
        } else {
            self.mode = Mode::GamingPinned;
        }

        // Targets.
        let game_cpus = if !split {
            None
        } else if self.mode == Mode::GamingSpill {
            Some(self.topo.all_cpus.clone())
        } else {
            Some(self.topo.game_cpus.clone())
        };
        let bg_cpus = if split && self.cfg.evict_background { Some(self.topo.bg_cpus.clone()) } else { None };

        let mut wanted: BTreeMap<u32, (Role, &Classified)> = BTreeMap::new();
        for c in procs {
            let role = match c.class {
                Class::Game => Role::Game,
                Class::GameSupport => Role::Support,
                Class::Background if self.cfg.evict_background => Role::Background,
                _ => continue,
            };
            wanted.insert(c.pid, (role, c));
        }

        // Restore processes that left their role.
        let gone: Vec<u32> = self
            .placed
            .iter()
            .filter(|(pid, p)| match wanted.get(pid) {
                Some((role, c)) => *role != p.role || c.start != p.start,
                None => true,
            })
            .map(|(pid, _)| *pid)
            .collect();
        for pid in gone {
            self.restore_pid(pid);
        }

        let floor = self.backend.nice_floor();
        for (pid, (role, c)) in wanted {
            let (cpus, nice_delta) = match role {
                Role::Game => (game_cpus.clone(), -self.cfg.game_nice_boost),
                Role::Support => (game_cpus.clone(), 0),
                Role::Background => (bg_cpus.clone(), self.cfg.bg_nice),
            };
            self.apply(pid, role, c, cpus.as_ref(), nice_delta, floor);
            if let Some(p) = self.placed.get_mut(&pid) {
                p.cpu_pct = pct.get(&pid).copied().unwrap_or(0.0);
            }
        }

        // Profile learning.
        let demand = self.demand_pct();
        let threads: usize = procs.iter().filter(|c| c.class == Class::Game).map(|c| c.threads).sum();
        let game_cpu: f64 = procs
            .iter()
            .filter(|c| c.class == Class::Game)
            .filter_map(|c| pct.get(&c.pid))
            .sum();
        let high = self.cfg.spill_high_pct;
        let prof = self.profiles.entry(primary.key.clone()).or_default();
        prof.gaming_seconds += dt;
        if demand >= high {
            prof.saturated_seconds += dt;
        }
        prof.peak_threads = prof.peak_threads.max(threads);
        if game_cpu > prof.peak_cpu_pct {
            prof.peak_cpu_pct = (game_cpu * 10.0).round() / 10.0;
        }
        prof.relearn();
        self.profiles_dirty = true;
        if now - self.last_save >= 30.0 {
            self.save_profiles(now);
        }
    }

    fn apply(&mut self, pid: u32, role: Role, c: &Classified, cpus: Option<&CpuSet>, nice_delta: i32, floor: i32) {
        if pid == 0 {
            return; // virtual (simulated) process
        }
        let is_new = !self.placed.contains_key(&pid);
        if is_new {
            let (Ok(base_cpus), Ok(base_nice)) = (self.backend.get_affinity(pid), self.backend.get_nice(pid)) else {
                return; // gone or not ours
            };
            self.placed.insert(
                pid,
                Placed {
                    start: c.start,
                    name: c.name.clone(),
                    reason: c.reason.clone(),
                    role,
                    base_cpus,
                    base_nice,
                    threads: BTreeMap::new(),
                    cpu_pct: 0.0,
                },
            );
        }
        let tids = self.backend.list_tids(pid);
        let Some(placed) = self.placed.get_mut(&pid) else { return };
        placed.threads.retain(|t, _| tids.contains(t));
        let mut errors = 0u64;
        for tid in tids {
            if !placed.threads.contains_key(&tid) {
                // Threads that appear after placement inherited our change: their
                // original state is the process's original state.
                let saved = if is_new {
                    match (self.backend.get_affinity(tid), self.backend.get_nice(tid)) {
                        (Ok(a), Ok(n)) => SavedThread { orig_cpus: a, orig_nice: n, applied_cpus: None, applied_nice: None },
                        _ => continue,
                    }
                } else {
                    SavedThread {
                        orig_cpus: placed.base_cpus.clone(),
                        orig_nice: placed.base_nice,
                        applied_cpus: None,
                        applied_nice: None,
                    }
                };
                placed.threads.insert(tid, saved);
            }
            let Some(st) = placed.threads.get_mut(&tid) else { continue };
            // Affinity.
            match cpus {
                Some(target) if st.applied_cpus.as_ref() != Some(target) => {
                    match self.backend.set_affinity(tid, target) {
                        Ok(()) => st.applied_cpus = Some(target.clone()),
                        Err(_) => errors += 1,
                    }
                }
                None if st.applied_cpus.is_some()
                    && self.backend.set_affinity(tid, &st.orig_cpus).is_ok() =>
                {
                    st.applied_cpus = None;
                }
                _ => {}
            }
            // Nice: lower only within the allowed floor; raise only when reversible.
            if st.applied_nice.is_none() && nice_delta != 0 {
                let target = if nice_delta < 0 {
                    let t = (st.orig_nice + nice_delta).max(floor).max(-20);
                    t.min(st.orig_nice)
                } else if floor <= st.orig_nice {
                    (st.orig_nice + nice_delta).min(19)
                } else {
                    st.orig_nice
                };
                if target != st.orig_nice {
                    match self.backend.set_nice(tid, target) {
                        Ok(()) => st.applied_nice = Some(target),
                        Err(_) => errors += 1,
                    }
                }
            }
        }
        self.errors += errors;
    }

    fn restore_pid(&mut self, pid: u32) {
        let Some(p) = self.placed.remove(&pid) else { return };
        if self.backend.start_time(pid) != Some(p.start) {
            return; // exited (or PID reused): nothing of ours left
        }
        let touched = p.threads.values().any(|t| t.applied_cpus.is_some() || t.applied_nice.is_some());
        for tid in self.backend.list_tids(pid) {
            match p.threads.get(&tid) {
                Some(st) => {
                    if st.applied_cpus.is_some() {
                        let _ = self.backend.set_affinity(tid, &st.orig_cpus);
                    }
                    if st.applied_nice.is_some() {
                        let _ = self.backend.set_nice(tid, st.orig_nice);
                    }
                }
                None if touched => {
                    // Created since the last step: inherited our settings.
                    let _ = self.backend.set_affinity(tid, &p.base_cpus);
                    let _ = self.backend.set_nice(tid, p.base_nice);
                }
                None => {}
            }
        }
    }

    /// Restore every changed process (game exit, shutdown).
    pub fn restore_all(&mut self) {
        let pids: Vec<u32> = self.placed.keys().copied().collect();
        for pid in pids {
            self.restore_pid(pid);
        }
    }

    fn finish_profile(&mut self, now: f64) {
        if let Some(s) = self.session.take() {
            if let Some(p) = self.profiles.get_mut(&s.key) {
                p.relearn();
            }
            let secs = now - s.since;
            self.event(now, format!("Game exited: {} after {:.0}s", s.name, secs));
            self.profiles_dirty = true;
        }
    }

    fn end_session(&mut self, now: f64) {
        self.finish_profile(now);
        let n = self.placed.len();
        self.restore_all();
        if self.mode != Mode::Idle {
            self.event(now, format!("Idle: restored {n} processes to all cores"));
        }
        self.mode = Mode::Idle;
        self.hi_ticks = 0;
        self.lo_ticks = 0;
        self.save_profiles(now);
    }

    pub fn save_profiles(&mut self, now: f64) {
        self.last_save = now;
        if !self.profiles_dirty {
            return;
        }
        if let Some(dir) = &self.profiles_dir {
            if config::save_profiles_to(dir, &self.profiles).is_ok() {
                self.profiles_dirty = false;
            }
        }
    }

    /// Clean shutdown: restore everything and persist profiles.
    pub fn shutdown(&mut self, now: f64) {
        self.end_session(now);
        self.restore_all();
    }

    pub fn placed_count(&self) -> usize {
        self.placed.len()
    }

    /// Effective learned/manual hint for an executable.
    pub fn hint_for(&self, key: &str) -> (Hint, &'static str) {
        match self.cfg.rules.get(key) {
            Some(Rule::All) => (Hint::PreferAllCores, "rule"),
            Some(_) => (Hint::PreferSingleCcd, "rule"),
            None => (self.profiles.get(key).map(|p| p.hint).unwrap_or_default(), "learned"),
        }
    }

    pub fn snapshot(&self, now: f64, running: bool) -> Snapshot {
        let mut games = Vec::new();
        let mut background = Vec::new();
        for (pid, p) in &self.placed {
            let cpus = p
                .threads
                .values()
                .find_map(|t| t.applied_cpus.clone())
                .unwrap_or_else(|| p.base_cpus.clone());
            let nice = p.threads.values().find_map(|t| t.applied_nice);
            let row = Row {
                pid: *pid,
                name: p.name.clone(),
                role: p.role,
                threads: p.threads.len(),
                cpu_pct: (p.cpu_pct * 10.0).round() / 10.0,
                cpus: cpus.to_list(),
                nice,
                reason: p.reason.clone(),
            };
            match p.role {
                Role::Background => background.push(row),
                _ => games.push(row),
            }
        }
        background.sort_by(|a, b| b.cpu_pct.partial_cmp(&a.cpu_pct).unwrap_or(std::cmp::Ordering::Equal));
        let game = self.session.as_ref().map(|s| GameInfo {
            name: s.name.clone(),
            key: s.key.clone(),
            seconds: now - s.since,
            hint: self.hint_for(&s.key).0,
            all_cores_reason: s.forced_all.clone(),
        });
        Snapshot {
            version: 1,
            pid: std::process::id(),
            time: now,
            live: self.backend.is_live(),
            running,
            mode: self.mode,
            mode_label: self.mode.label(self.topo.has_split()).into(),
            topology: TopoSummary::of(&self.topo),
            util: self.util.clone(),
            game,
            games,
            background,
            events: self.events.iter().cloned().collect(),
            errors: self.errors,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::affinity::MockBackend;
    use crate::classifier::{classify, synthetic, Context, NoMaps, ProcInfo};
    use crate::topology::testfs::cpu_tree;
    use crate::topology::{discover, Topology};

    const ME: u32 = 1000;

    fn dual() -> Topology {
        let t = cpu_tree("eng", "Test 16-Core", "AuthenticAMD", 16, &[("0-7", "32768K"), ("8-15", "32768K")]);
        discover(&t.roots(), 0)
    }

    fn all() -> CpuSet {
        CpuSet::parse_list("0-15")
    }

    fn util(game: f64, bg: f64) -> Util {
        Util { game_pct: game, bg_pct: bg, total_pct: (game + bg) / 2.0, per_cpu: vec![] }
    }

    fn desktop_procs() -> Vec<ProcInfo> {
        vec![
            synthetic(10, 1, ME, "systemd", &["systemd", "--user"], "/usr/lib/systemd/systemd", 1),
            synthetic(11, 10, ME, "pipewire", &["pipewire"], "/usr/bin/pipewire", 3),
            synthetic(20, 10, ME, "chrome", &["chrome"], "/opt/browser/chrome", 2),
            synthetic(30, 10, ME, "bash", &["bash"], "/usr/bin/bash", 1),
        ]
    }

    fn game_proc() -> ProcInfo {
        synthetic(50, 10, ME, "cs2", &["/lib/steamapps/common/cs2/cs2"], "/lib/steamapps/common/cs2/cs2", 3)
    }

    fn mock_for(procs: &[ProcInfo], floor: i32) -> MockBackend {
        let mut m = MockBackend::new(floor);
        for p in procs {
            let tids: Vec<u32> = (0..p.threads as u32).map(|i| if i == 0 { p.pid } else { p.pid * 100 + i }).collect();
            m.add_process(p.pid, p.start, &tids, &all(), 0);
        }
        m
    }

    fn classified(procs: &[ProcInfo], cfg: &Config) -> Vec<Classified> {
        classify(procs, cfg, &Context { my_uid: ME, self_pid: 9, ..Default::default() }, &mut NoMaps)
    }

    #[test]
    fn full_lifecycle() {
        let topo = dual();
        let cfg = Config::default();
        let mut procs = desktop_procs();
        let mut backend = mock_for(&procs, -20);
        // A background thread that already had its own pinning and nice.
        backend.threads.get_mut(&2001).unwrap().cpus = CpuSet::parse_list("2-3");
        backend.threads.get_mut(&2001).unwrap().nice = 3;
        let mut e = Engine::new(topo, cfg.clone(), backend, Profiles::new());

        // Idle: nothing touched.
        e.step(&classified(&procs, &cfg), util(20.0, 10.0), 0.0);
        assert_eq!(e.mode, Mode::Idle);
        assert!(e.backend.log.is_empty());

        // Game starts: game → CCD0 + nice -5, chrome → CCD1 + nice +5, protected untouched.
        procs.push(game_proc());
        let g = game_proc();
        e.backend.add_process(g.pid, g.start, &[50, 5001, 5002], &all(), 0);
        e.step(&classified(&procs, &cfg), util(40.0, 10.0), 0.5);
        assert_eq!(e.mode, Mode::GamingPinned);
        for t in [50, 5001, 5002] {
            assert_eq!(e.backend.thread(t).cpus.to_list(), "0-7");
            assert_eq!(e.backend.thread(t).nice, -5);
        }
        assert_eq!(e.backend.thread(20).cpus.to_list(), "8-15");
        assert_eq!(e.backend.thread(20).nice, 5);
        assert_eq!(e.backend.thread(2001).nice, 8);
        assert_eq!(e.backend.thread(11).cpus.to_list(), "0-15", "audio untouched");
        assert_eq!(e.backend.thread(30).cpus.to_list(), "0-15", "neutral untouched");
        let snap = e.snapshot(0.5, true);
        assert_eq!(snap.mode_label, "GAMING · CCD0 LOCKED");
        assert_eq!(snap.games.len(), 1);
        assert_eq!(snap.background.len(), 1);

        // New game thread spawned after pinning inherits the pin; it gets saved too.
        e.backend.spawn_thread(50, 50, 5003);
        e.step(&classified(&procs, &cfg), util(50.0, 10.0), 1.0);
        assert_eq!(e.backend.thread(5003).cpus.to_list(), "0-7");

        // Saturation: one high tick is not enough, two are.
        e.step(&classified(&procs, &cfg), util(90.0, 10.0), 1.5);
        assert_eq!(e.mode, Mode::GamingPinned);
        e.step(&classified(&procs, &cfg), util(92.0, 10.0), 2.0);
        assert_eq!(e.mode, Mode::GamingSpill);
        assert_eq!(e.backend.thread(50).cpus.to_list(), "0-15");
        assert_eq!(e.backend.thread(5003).cpus.to_list(), "0-15");
        assert_eq!(e.backend.thread(20).cpus.to_list(), "8-15", "background stays evicted");
        assert_eq!(e.profiles["cs2"].spill_count, 1);

        // Still heavy across all cores (projected 120% of CCD0) → stays spilled.
        let heavy = Util { game_pct: 60.0, bg_pct: 60.0, total_pct: 60.0, per_cpu: vec![] };
        for i in 0..4 {
            e.step(&classified(&procs, &cfg), heavy.clone(), 2.5 + i as f64 * 0.5);
        }
        assert_eq!(e.mode, Mode::GamingSpill);

        // Cooldown: total 20% (projected 40%) for 3 ticks → snap back.
        let calm = Util { game_pct: 25.0, bg_pct: 15.0, total_pct: 20.0, per_cpu: vec![] };
        e.step(&classified(&procs, &cfg), calm.clone(), 5.0);
        e.step(&classified(&procs, &cfg), calm.clone(), 5.5);
        assert_eq!(e.mode, Mode::GamingSpill);
        e.step(&classified(&procs, &cfg), calm.clone(), 6.0);
        assert_eq!(e.mode, Mode::GamingPinned);
        assert_eq!(e.backend.thread(50).cpus.to_list(), "0-7");

        // Another thread spawned just before exit, never seen by a step.
        e.backend.spawn_thread(50, 50, 5004);
        // Game exits (the process is still alive for the restore check, then removed).
        procs.retain(|p| p.pid != 50);
        e.step(&classified(&procs, &cfg), util(5.0, 5.0), 6.5);
        assert_eq!(e.mode, Mode::Idle);
        assert_eq!(e.placed_count(), 0);
        for t in [50, 5001, 5002, 5003, 5004] {
            assert_eq!(e.backend.thread(t).cpus.to_list(), "0-15", "tid {t}");
            assert_eq!(e.backend.thread(t).nice, 0, "tid {t}");
        }
        assert_eq!(e.backend.thread(20).cpus.to_list(), "0-15");
        assert_eq!(e.backend.thread(20).nice, 0);
        assert_eq!(e.backend.thread(2001).cpus.to_list(), "2-3", "own pinning restored");
        assert_eq!(e.backend.thread(2001).nice, 3);
        let prof = &e.profiles["cs2"];
        assert!(prof.gaming_seconds > 5.0);
        assert_eq!(prof.peak_threads, 3);
        assert!(e.events().any(|ev| ev.text.starts_with("Game exited: cs2")));
    }

    #[test]
    fn exited_process_and_pid_reuse_are_not_touched() {
        let topo = dual();
        let cfg = Config::default();
        let mut procs = desktop_procs();
        procs.push(game_proc());
        let backend = mock_for(&procs, -20);
        let mut e = Engine::new(topo, cfg.clone(), backend, Profiles::new());
        e.step(&classified(&procs, &cfg), util(30.0, 0.0), 0.0);
        assert_eq!(e.mode, Mode::GamingPinned);
        // Game exits and the PID is reused by an unrelated process.
        e.backend.remove_process(50);
        e.backend.add_process(50, 999_999, &[50], &CpuSet::parse_list("0-15"), 0);
        e.backend.log.clear();
        procs.retain(|p| p.pid != 50);
        e.step(&classified(&procs, &cfg), util(5.0, 0.0), 1.0);
        assert!(e.backend.log.iter().all(|a| !matches!(a, crate::affinity::Action::Affinity { tid: 50, .. })));
        assert_eq!(e.backend.thread(20).cpus.to_list(), "0-15", "chrome restored");
    }

    #[test]
    fn unprivileged_nice_is_reversible_only() {
        // RLIMIT_NICE = 0: cannot lower nice at all, so background nice is skipped
        // (raising it could never be undone) and the game keeps nice 0.
        let topo = dual();
        let cfg = Config::default();
        let mut procs = desktop_procs();
        procs.push(game_proc());
        let backend = mock_for(&procs, 20);
        let mut e = Engine::new(topo, cfg.clone(), backend, Profiles::new());
        e.step(&classified(&procs, &cfg), util(30.0, 0.0), 0.0);
        assert_eq!(e.backend.thread(50).nice, 0);
        assert_eq!(e.backend.thread(50).cpus.to_list(), "0-7");
        assert_eq!(e.backend.thread(20).nice, 0);
        assert_eq!(e.backend.thread(20).cpus.to_list(), "8-15");
        assert_eq!(e.errors, 0);
        // Partial RLIMIT_NICE (floor -2): game gets -2 only.
        let backend = mock_for(&procs, -2);
        let mut e = Engine::new(dual(), cfg.clone(), backend, Profiles::new());
        e.step(&classified(&procs, &cfg), util(30.0, 0.0), 0.0);
        assert_eq!(e.backend.thread(50).nice, -2);
        assert_eq!(e.backend.thread(20).nice, 5);
    }

    #[test]
    fn single_ccd_priority_only() {
        let t = cpu_tree("eng1", "Test 8-Core", "AuthenticAMD", 8, &[("0-7", "96M")]);
        let topo = discover(&t.roots(), 0);
        let cfg = Config::default();
        let mut procs = desktop_procs();
        procs.push(game_proc());
        let mut backend = MockBackend::new(-20);
        for p in &procs {
            backend.add_process(p.pid, p.start, &[p.pid], &CpuSet::parse_list("0-7"), 0);
        }
        let mut e = Engine::new(topo, cfg.clone(), backend, Profiles::new());
        for i in 0..5 {
            e.step(&classified(&procs, &cfg), util(99.0, 0.0), i as f64);
        }
        assert_eq!(e.mode, Mode::GamingPinned, "no spill without a second lane");
        assert!(e.backend.log.iter().all(|a| matches!(a, crate::affinity::Action::Nice { .. })));
        assert_eq!(e.backend.thread(50).nice, -5);
        assert_eq!(e.backend.thread(20).nice, 5);
        assert_eq!(e.snapshot(5.0, true).mode_label, "GAMING · PRIORITY BOOST");
    }

    #[test]
    fn rule_all_and_learned_profile() {
        let cfg_base = Config::default();
        let mut procs = desktop_procs();
        procs.push(game_proc());
        // Learned profile says all cores → spill from the start.
        let mut profiles = Profiles::new();
        profiles.insert(
            "cs2".into(),
            config::Profile { gaming_seconds: 600.0, saturated_seconds: 500.0, hint: Hint::PreferAllCores, ..Default::default() },
        );
        let mut e = Engine::new(dual(), cfg_base.clone(), mock_for(&procs, -20), profiles.clone());
        e.step(&classified(&procs, &cfg_base), util(10.0, 0.0), 0.0);
        assert_eq!(e.mode, Mode::GamingSpill);
        assert_eq!(e.backend.thread(50).cpus.to_list(), "0-15");
        // Manual rule `game` beats the learned hint.
        let mut cfg = cfg_base.clone();
        cfg.rules.insert("cs2".into(), Rule::Game);
        let mut e = Engine::new(dual(), cfg.clone(), mock_for(&procs, -20), profiles.clone());
        e.step(&classified(&procs, &cfg), util(10.0, 0.0), 0.0);
        assert_eq!(e.mode, Mode::GamingPinned);
        assert_eq!(e.backend.thread(50).cpus.to_list(), "0-7");
        assert_eq!(e.hint_for("cs2"), (Hint::PreferSingleCcd, "rule"));
        // Manual rule `all` → all cores even with no profile, never snaps back.
        let mut cfg = cfg_base.clone();
        cfg.rules.insert("cs2".into(), Rule::All);
        let mut e = Engine::new(dual(), cfg.clone(), mock_for(&procs, -20), Profiles::new());
        for i in 0..6 {
            e.step(&classified(&procs, &cfg), util(5.0, 0.0), i as f64);
        }
        assert_eq!(e.mode, Mode::GamingSpill);
    }

    #[test]
    fn learning_from_saturation() {
        let cfg = Config::default();
        let mut procs = desktop_procs();
        procs.push(game_proc());
        let mut e = Engine::new(dual(), cfg.clone(), mock_for(&procs, -20), Profiles::new());
        // 100 s, saturated the whole time (spilled, projected >= 85%).
        let busy = Util { game_pct: 100.0, bg_pct: 100.0, total_pct: 95.0, per_cpu: vec![] };
        for i in 0..=200 {
            e.step(&classified(&procs, &cfg), busy.clone(), i as f64 * 0.5);
        }
        assert_eq!(e.profiles["cs2"].hint, Hint::PreferAllCores);
        assert!(e.profiles["cs2"].saturated_seconds > 0.7 * e.profiles["cs2"].gaming_seconds);
    }

    #[test]
    fn shutdown_restores_everything() {
        let cfg = Config::default();
        let mut procs = desktop_procs();
        procs.push(game_proc());
        let mut e = Engine::new(dual(), cfg.clone(), mock_for(&procs, -20), Profiles::new());
        e.step(&classified(&procs, &cfg), util(30.0, 0.0), 0.0);
        assert!(e.placed_count() > 0);
        e.shutdown(1.0);
        assert_eq!(e.placed_count(), 0);
        for t in e.backend.threads.values() {
            assert_eq!(t.cpus.to_list(), "0-15");
            assert_eq!(t.nice, 0);
        }
        assert_eq!(e.mode, Mode::Idle);
    }

    #[test]
    fn proc_stat_util() {
        let topo = dual();
        let mut a = String::from("cpu  1 1 1 1 0 0 0 0 0 0\n");
        let mut b = a.clone();
        for c in 0..16 {
            a.push_str(&format!("cpu{c} 100 0 0 100 0 0 0 0 0 0\n"));
            // CCD0 fully busy (+100 busy), CCD1 idle (+100 idle).
            if c < 8 {
                b.push_str(&format!("cpu{c} 200 0 0 100 0 0 0 0 0 0\n"));
            } else {
                b.push_str(&format!("cpu{c} 100 0 0 200 0 0 0 0 0 0\n"));
            }
        }
        let u = compute_util(&parse_proc_stat(&a), &parse_proc_stat(&b), &topo);
        assert_eq!(u.game_pct, 100.0);
        assert_eq!(u.bg_pct, 0.0);
        assert_eq!(u.total_pct, 50.0);
        assert_eq!(u.per_cpu.len(), 16);
    }
}
