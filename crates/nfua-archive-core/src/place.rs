//! CPU placement: archive work never runs on the cores of a running game.
//!
//! `nfua-sched` publishes its state in `/run/nfua-sched-pub/state` (`mode=…`, `games=N`,
//! `names=…`) and fences `nfua-arcworker` by name. The worker also places itself, so this works
//! with the scheduler off: while a game runs, every thread goes to the CPUs that do not share
//! the game's L3 cache (CCD1 on a two-CCD Ryzen) at nice +10 and idle I/O priority; single-CCD
//! machines keep all CPUs but leave two free and switch to `SCHED_BATCH`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Public scheduler state file.
pub const STATE_PATH: &str = "/run/nfua-sched-pub/state";

/// What the scheduler reports.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SchedState {
    pub mode: String,
    pub games: u32,
    pub names: Vec<String>,
}

/// Parse the state file's text.
pub fn parse_state(text: &str) -> SchedState {
    let mut st = SchedState::default();
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        match k.trim() {
            "mode" => st.mode = v.trim().to_string(),
            "games" => st.games = v.trim().parse().unwrap_or(0),
            "names" => {
                st.names = v
                    .split(',')
                    .map(str::trim)
                    .filter(|n| !n.is_empty() && *n != "none")
                    .map(str::to_string)
                    .collect()
            }
            _ => {}
        }
    }
    st
}

pub fn read_state(path: &Path) -> Option<SchedState> {
    fs::read_to_string(path).ok().map(|t| parse_state(&t))
}

/// `0-7,9,12-13` -> [0..=7, 9, 12, 13].
pub fn parse_cpu_list(s: &str) -> Vec<usize> {
    let mut out = Vec::new();
    for part in s.trim().split(',').filter(|p| !p.is_empty()) {
        match part.split_once('-') {
            Some((a, b)) => {
                if let (Ok(a), Ok(b)) = (a.trim().parse::<usize>(), b.trim().parse::<usize>()) {
                    if b >= a && b - a < 4096 {
                        out.extend(a..=b);
                    }
                }
            }
            None => {
                if let Ok(n) = part.trim().parse() {
                    out.push(n);
                }
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// CPU topology under a sysfs root (`/sys` normally; a fake tree in tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Topology {
    pub online: Vec<usize>,
    /// CPUs that do not share the L3 cache of CPU 0 (where games are pinned).
    pub non_game: Vec<usize>,
}

pub fn topology(sys: &Path) -> Topology {
    let cpu = sys.join("devices/system/cpu");
    let online = fs::read_to_string(cpu.join("online"))
        .map(|s| parse_cpu_list(&s))
        .unwrap_or_else(|_| (0..crate::default_threads()).collect());
    let l3 = |n: usize| fs::read_to_string(cpu.join(format!("cpu{n}/cache/index3/shared_cpu_list"))).ok().map(|s| parse_cpu_list(&s));
    let game = l3(online.first().copied().unwrap_or(0));
    let non_game = match game {
        Some(g) if !g.is_empty() => online.iter().copied().filter(|c| !g.contains(c)).collect(),
        _ => Vec::new(),
    };
    Topology { online, non_game }
}

/// Where and how the worker runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    /// CPUs to pin every thread to (`None` = all online CPUs).
    pub cpus: Vec<usize>,
    pub threads: usize,
    pub nice: i32,
    pub idle_io: bool,
    pub batch: bool,
    pub game_running: bool,
}

/// Placement for the scheduler state and topology.
pub fn decide(state: Option<&SchedState>, topo: &Topology) -> Placement {
    let all = topo.online.len().max(1);
    let game = state.is_some_and(|s| s.games > 0);
    if !game {
        return Placement { cpus: topo.online.clone(), threads: all, nice: 0, idle_io: false, batch: false, game_running: false };
    }
    if !topo.non_game.is_empty() && topo.non_game.len() < topo.online.len() {
        // Leave one CPU of the background set for the scheduler's other tenants.
        let threads = topo.non_game.len().saturating_sub(1).max(1);
        return Placement { cpus: topo.non_game.clone(), threads, nice: 10, idle_io: true, batch: true, game_running: true };
    }
    Placement {
        cpus: topo.online.clone(),
        threads: all.saturating_sub(2).max(1),
        nice: 10,
        idle_io: true,
        batch: true,
        game_running: true,
    }
}

/// Threads of this process.
fn own_threads() -> Vec<libc::pid_t> {
    fs::read_dir("/proc/self/task")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .collect()
}

const IOPRIO_CLASS_SHIFT: i32 = 13;
const IOPRIO_CLASS_BE: i32 = 2;
const IOPRIO_CLASS_IDLE: i32 = 3;
const IOPRIO_WHO_PROCESS: i32 = 1;

/// Apply a placement to every thread of this process (codec worker threads included).
pub fn apply(p: &Placement) -> io::Result<()> {
    // SAFETY: zeroed cpu_set_t is the empty set.
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    for &c in &p.cpus {
        if c < libc::CPU_SETSIZE as usize {
            // SAFETY: `c` is within the set.
            unsafe { libc::CPU_SET(c, &mut set) };
        }
    }
    let prio = if p.idle_io { IOPRIO_CLASS_IDLE << IOPRIO_CLASS_SHIFT } else { (IOPRIO_CLASS_BE << IOPRIO_CLASS_SHIFT) | 4 };
    let mut last_err = None;
    for tid in own_threads() {
        if !p.cpus.is_empty() {
            // SAFETY: valid set of the right size for an existing thread id.
            if unsafe { libc::sched_setaffinity(tid, std::mem::size_of::<libc::cpu_set_t>(), &set) } != 0 {
                last_err = Some(io::Error::last_os_error());
            }
        }
        let policy = if p.batch { libc::SCHED_BATCH } else { libc::SCHED_OTHER };
        let param = libc::sched_param { sched_priority: 0 };
        // SAFETY: valid policy and parameter for an existing thread.
        unsafe { libc::sched_setscheduler(tid, policy, &param) };
        // Raising nice back to 0 needs privileges; lowering priority never does.
        // SAFETY: plain syscall on an existing thread id.
        unsafe { libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, p.nice) };
        // SAFETY: plain syscall.
        unsafe { libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, tid, prio) };
    }
    match last_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Follows the scheduler's state during a job: call [`Placer::tick`] about once a second.
pub struct Placer {
    state: PathBuf,
    topo: Topology,
    last: Option<bool>,
}

impl Placer {
    pub fn new(state: &Path, sys: &Path) -> Self {
        Self { state: state.to_path_buf(), topo: topology(sys), last: None }
    }

    /// The placement to apply when the game state changed since the last call.
    pub fn tick(&mut self) -> Option<Placement> {
        let st = read_state(&self.state);
        let p = decide(st.as_ref(), &self.topo);
        if self.last == Some(p.game_running) {
            return None;
        }
        self.last = Some(p.game_running);
        Some(p)
    }

    /// Threads to start new codec work with right now.
    pub fn threads(&self) -> usize {
        decide(read_state(&self.state).as_ref(), &self.topo).threads
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_sys(tag: &str, online: &str, l3: &[(usize, &str)]) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nfua-arc-place-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let cpu = d.join("devices/system/cpu");
        fs::create_dir_all(&cpu).unwrap();
        fs::write(cpu.join("online"), online).unwrap();
        for (n, list) in l3 {
            let c = cpu.join(format!("cpu{n}/cache/index3"));
            fs::create_dir_all(&c).unwrap();
            fs::write(c.join("shared_cpu_list"), list).unwrap();
        }
        d
    }

    #[test]
    fn state_file_and_cpu_lists() {
        let st = parse_state("mode=esports\ngames=1\nnames=game.exe, other\n");
        assert_eq!(st, SchedState { mode: "esports".into(), games: 1, names: vec!["game.exe".into(), "other".into()] });
        assert_eq!(parse_state("mode=balanced\ngames=0\nnames=none\n").names, Vec::<String>::new());
        assert_eq!(parse_cpu_list("0-3,8,10-11\n"), vec![0, 1, 2, 3, 8, 10, 11]);
        assert_eq!(parse_cpu_list("garbage"), Vec::<usize>::new());
    }

    #[test]
    fn two_ccds_fence_to_the_other_one_during_a_game() {
        let mut l3: Vec<(usize, &str)> = (0..8).map(|n| (n, "0-7")).collect();
        l3.extend((8..16).map(|n| (n, "8-15")));
        let sys = fake_sys("ccd", "0-15", &l3);
        let topo = topology(&sys);
        assert_eq!(topo.non_game, (8..16).collect::<Vec<_>>());
        let idle = decide(Some(&parse_state("games=0")), &topo);
        assert_eq!((idle.cpus.len(), idle.threads, idle.nice, idle.idle_io), (16, 16, 0, false));
        let game = decide(Some(&parse_state("games=1")), &topo);
        assert_eq!(game.cpus, (8..16).collect::<Vec<_>>());
        assert_eq!((game.threads, game.nice, game.idle_io), (7, 10, true));
        let state = sys.join("state");
        fs::write(&state, "mode=esports\ngames=0\n").unwrap();
        let mut p = Placer::new(&state, &sys);
        assert!(!p.tick().unwrap().game_running);
        assert!(p.tick().is_none(), "nothing changed");
        fs::write(&state, "mode=esports\ngames=2\nnames=a,b\n").unwrap();
        assert!(p.tick().unwrap().game_running);
        assert_eq!(p.threads(), 7);
        let _ = fs::remove_dir_all(&sys);
    }

    #[test]
    fn single_ccd_and_missing_state() {
        let l3: Vec<(usize, &str)> = (0..4).map(|n| (n, "0-3")).collect();
        let sys = fake_sys("one", "0-3", &l3);
        let topo = topology(&sys);
        assert!(topo.non_game.is_empty());
        let game = decide(Some(&parse_state("games=1")), &topo);
        assert_eq!((game.cpus.len(), game.threads, game.batch), (4, 2, true));
        assert_eq!(decide(None, &topo).threads, 4, "no scheduler: all CPUs");
        let _ = fs::remove_dir_all(&sys);
    }

    #[test]
    fn applying_to_own_threads_pins_them() {
        // Pin to the CPUs we already have (never something unavailable), then check.
        let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) }, 0);
        let mine: Vec<usize> = (0..libc::CPU_SETSIZE as usize).filter(|&c| unsafe { libc::CPU_ISSET(c, &set) }).collect();
        let p = Placement { cpus: mine.clone(), threads: 1, nice: 0, idle_io: false, batch: false, game_running: false };
        apply(&p).unwrap();
        let status = fs::read_to_string("/proc/thread-self/status").unwrap();
        assert!(status.contains("Cpus_allowed_list"));
    }
}
