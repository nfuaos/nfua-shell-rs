//! Esports CCD fence: hard-pin non-game memory churners to the non-game CCD.
//!
//! This Zen 3 silicon has no PCID and no INVLPGB, so every cross-CPU TLB flush is an IPI to
//! each CPU in the offender's `mm_cpumask`. BPF placement alone is soft: browsers, Electron apps,
//! compilers, desktop indexers and agent tooling keep game-CCD CPUs in their mask, and their
//! `madvise(MADV_DONTNEED)` / copy-on-write flushes land on game cores. While esports is active,
//! every thread of those processes is restricted to the other CCD with `sched_setaffinity`, which
//! drops game cores from their `mm_cpumask`.
//!
//! Every change is written to a journal before the syscall (no journal, no change). Entries carry
//! the birth time of the thread and process, so a restore never touches a reused TID. Restores
//! that fail stay in the journal and are retried; the journal is only shrunk to what actually
//! remains. After a crash the next start restores from it.
//!
//! Never fenced: game TGIDs and their process tree, protected session processes (X server,
//! NFUA session daemons, audio servers), real-time threads, threads someone already pinned,
//! kernel threads (not in the user snapshot at all).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use nfua_common_rs::agent_gate;

use crate::affinity::{self, AffinitySetter};
use crate::safe_write;

/// User-process snapshot shared with the auto-game scanner: `pid -> (comm, ppid, starttime)`.
pub type ProcSnapshot = HashMap<u32, (String, u32, u64)>;

/// Browsers by comm or executable basename (lowercase; Firefox content processes keep their
/// thread-name comm but run the `firefox` binary).
const BROWSERS: &[&str] = &[
    "chrome",
    "chromium",
    "chromium-browse",
    "chromium-browser",
    "google-chrome",
    "google-chrome-stable",
    "firefox",
    "firefox-bin",
    "firefox-esr",
    "librewolf",
    "brave",
    "brave-browser",
    "vivaldi-bin",
    "opera",
    "msedge",
    "thorium",
    "web content",
    "isolated web co",
    "webextensions",
    "privileged cont",
    "rdd process",
    "socket process",
];

/// Chromium-family browsers and the Electron runtime itself. A `--type=` argument only marks a
/// Chromium helper on one of these, or on a binary that ships the Chromium runtime data.
const CHROMIUM_FAMILY: &[&str] = &[
    "chrome",
    "chromium",
    "chromium-browse",
    "chromium-browser",
    "google-chrome",
    "google-chrome-stable",
    "brave",
    "brave-browser",
    "vivaldi-bin",
    "opera",
    "msedge",
    "thorium",
    "electron",
];

/// Files every Chromium, Electron and CEF build ships next to its executable.
const CHROMIUM_RUNTIME_FILES: &[&str] = &["icudtl.dat", "v8_context_snapshot.bin"];

/// Local install prefixes where those files are looked up. Network and removable mounts are
/// never stat'ed from the scan loop (a dead mount would block it).
const LOCAL_EXE_PREFIXES: &[&str] = &["/opt/", "/usr/", "/snap/", "/home/", "/var/lib/flatpak/"];

/// Toolchain processes: heavy allocators that also fork a lot (copy-on-write flushes).
const TOOLCHAIN: &[&str] = &[
    "rustc",
    "cargo",
    "clippy-driver",
    "rust-analyzer",
    "rust-lld",
    "cc1",
    "cc1plus",
    "cc",
    "c++",
    "gcc",
    "g++",
    "clang",
    "clang++",
    "collect2",
    "ld",
    "ld.lld",
    "ld.gold",
    "ld.bfd",
    "lld",
    "mold",
    "ninja",
    "make",
    "cmake",
    "sccache",
];

/// Stand-alone CPU / memory hogs by name: encoders, archivers, JVM / Go / Node runtimes, the
/// streaming encoder. Games are never matched here: a game's own process tree always wins.
const NAMED_HOGS: &[&str] = &["ffmpeg", "7z", "7za", "7zz", "xz", "tar", "obs", "java", "go", "node"];

/// Script runtimes whose real program name is argv[1].
const INTERPRETERS: &[&str] = &["node", "bun", "deno", "python3", "python"];

/// FNV-1a 64 hashes of agent / assistant CLI executable names. Stored hashed so the vendor
/// names never appear in the binary; see `agent_gate::fnv1a64`.
const AGENT_EXE_HASHES: &[u64] = &[
    0x2391_9480_3edf_98f7,
    0xbdbe_953a_f520_d27d,
    0xd4c8_0b5a_1bd0_7e8e,
    0x2ffb_778d_fae5_4384,
    0xe715_a819_0539_0cf8,
];

/// The NFUA processes that churn CPU, memory or disk: the desktop indexer, the archive worker
/// (compress / extract jobs; the fence is the one owner of its placement during games, child
/// `7z` processes included) and the capture daemon (encodes next to the game, never on its
/// CCD). Every other `nfua-*` process is protected.
pub const FENCED_NFUA_DAEMONS: &[&str] = &["nfua-searchd", "nfua-arcworker", "nfua-capture-d"];

const PROTECTED_EXACT: &[&str] = &[
    "xorg",
    "x",
    "xwayland",
    "pipewire",
    "pipewire-pulse",
    "wireplumber",
    "pulseaudio",
    "jackd",
    "gamescope",
];

const SCHED_FIFO: u32 = 1;
const SCHED_RR: u32 = 2;
const SCHED_DEADLINE: u32 = 6;
const ESRCH: i32 = 3;
const EINVAL: i32 = 22;
const MAX_TREE_DEPTH: usize = 32;
/// Journal size bound when reading it back (thousands of threads fit easily).
const MAX_JOURNAL_BYTES: u64 = 8 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Plain,
    /// Matched by name / environment: fence it and its whole subtree.
    Churner,
    /// Chromium/Electron helper (`--type=...`): fence it, its same-binary parents and subtree.
    ChromiumChild,
    Protected,
}

#[derive(Clone, Debug)]
struct ProcFacts {
    starttime: u64,
    comm: String,
    exe_base: String,
    role: Role,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decision {
    Fence,
    Keep,
    /// Inside a game's tree. `Some(pid)`: the nearest process on the chain from this process up
    /// (itself and the game included) that this fence tracks, so it may carry the fence mask.
    GameTree(Option<u32>),
}

/// One fenced thread.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Fenced {
    tgid: u32,
    /// Thread birth time (`starttime`, clock ticks since boot); `None` for old journal entries.
    start: Option<u64>,
    original: BTreeSet<u32>,
}

/// One fenced process (also covers threads and children born after the last pass).
#[derive(Clone, Debug, PartialEq, Eq)]
struct FencedProc {
    /// Process birth time; `None` for old journal entries.
    start: Option<u64>,
    original: BTreeSet<u32>,
}

/// Restores still owed for one fence mask: release failed, or loaded from the journal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Owed {
    threads: BTreeMap<u32, Fenced>,
    procs: BTreeMap<u32, FencedProc>,
}

impl Owed {
    fn is_empty(&self) -> bool {
        self.threads.is_empty() && self.procs.is_empty()
    }

    fn merge(&mut self, other: Owed) {
        for (tid, f) in other.threads {
            self.threads.entry(tid).or_insert(f);
        }
        for (tgid, p) in other.procs {
            self.procs.entry(tgid).or_insert(p);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Restored,
    /// Gone, reused, or moved by someone else since: nothing to restore.
    NotOurs,
    /// The kernel refused (EPERM, EAGAIN, ...): keep it and retry.
    Failed,
}

/// Counters from one fence pass, for logging.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FenceStats {
    pub threads_fenced: usize,
    pub threads_restored: usize,
    pub processes: usize,
}

pub struct CcdFence {
    proc_root: PathBuf,
    /// Filesystem root for executable lookups (a fake tree in tests).
    exe_root: PathBuf,
    state_path: Option<PathBuf>,
    agent_hashes: Vec<u64>,
    facts: HashMap<u32, ProcFacts>,
    fenced: BTreeMap<u32, Fenced>,
    /// Original affinity per fenced TGID (also restores threads/children born after the pass).
    tgid_original: HashMap<u32, FencedProc>,
    skipped: HashSet<u32>,
    /// Game-tree processes whose inherited fence was fully undone: `pid -> starttime`.
    games_checked: HashMap<u32, u64>,
    active_mask: Option<BTreeSet<u32>>,
    /// Restores not done yet, by the fence mask the threads were pinned to.
    owed: BTreeMap<BTreeSet<u32>, Owed>,
    last_online: BTreeSet<u32>,
    /// Setter used by `Drop` to restore on a clean exit (unset in tests).
    drop_setter: Option<Box<dyn AffinitySetter>>,
    warned_setter: bool,
    warned_journal: bool,
}

fn base_lower(arg: &str) -> String {
    let norm = arg.replace('\\', "/");
    norm.rsplit('/')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn is_protected(comm_lower: &str) -> bool {
    if PROTECTED_EXACT.contains(&comm_lower) {
        return true;
    }
    comm_lower.starts_with("nfua-") && !FENCED_NFUA_DAEMONS.contains(&comm_lower)
}

fn task_path(proc_root: &Path, pid: u32, tid: u32, leaf: &str) -> PathBuf {
    proc_root
        .join(pid.to_string())
        .join("task")
        .join(tid.to_string())
        .join(leaf)
}

/// `Cpus_allowed_list` of one thread from `/proc/<pid>/task/<tid>/status`.
fn read_task_cpus(proc_root: &Path, pid: u32, tid: u32) -> Option<BTreeSet<u32>> {
    let text = fs::read_to_string(task_path(proc_root, pid, tid, "status")).ok()?;
    let line = text.lines().find(|l| l.starts_with("Cpus_allowed_list:"))?;
    let set = affinity::parse_cpus_bounded(line.split_once(':')?.1);
    (!set.is_empty()).then_some(set)
}

/// Fields of a `stat` line after `comm` (`state` first). `comm` may contain spaces and `)`, so
/// the split starts after the last `)`.
fn stat_fields(stat: &str) -> Option<Vec<&str>> {
    let rest = stat.get(stat.rfind(')')? + 1..)?;
    Some(rest.split_whitespace().collect())
}

/// `starttime` (field 22) of a `stat` line, in clock ticks since boot.
fn stat_starttime(stat: &str) -> Option<u64> {
    stat_fields(stat)?.get(19)?.parse().ok()
}

/// Scheduling policy (field 41) of a `stat` line.
fn stat_policy(stat: &str) -> Option<u32> {
    stat_fields(stat)?.get(38)?.parse().ok()
}

/// `(starttime, policy)` of one thread from `/proc/<pid>/task/<tid>/stat`.
fn read_task_stat(proc_root: &Path, pid: u32, tid: u32) -> Option<(u64, Option<u32>)> {
    let stat = fs::read_to_string(task_path(proc_root, pid, tid, "stat")).ok()?;
    Some((stat_starttime(&stat)?, stat_policy(&stat)))
}

/// Whether `/proc/<pid>` is still the process born at `start` (any live process if unknown).
fn proc_is(proc_root: &Path, pid: u32, start: Option<u64>) -> bool {
    let Ok(stat) = fs::read_to_string(proc_root.join(pid.to_string()).join("stat")) else {
        return false;
    };
    match (start, stat_starttime(&stat)) {
        (Some(want), Some(now)) => want == now,
        (None, _) => true,
        (Some(_), None) => false,
    }
}

fn list_tids(proc_root: &Path, pid: u32) -> Vec<u32> {
    let Ok(rd) = fs::read_dir(proc_root.join(pid.to_string()).join("task")) else {
        return Vec::new();
    };
    let mut out: Vec<u32> = rd
        .flatten()
        .filter_map(|e| e.file_name().to_str().and_then(|s| s.parse().ok()))
        .filter(|&t| t > 0)
        .collect();
    out.sort_unstable();
    out
}

fn is_rt_policy(policy: u32) -> bool {
    matches!(policy, SCHED_FIFO | SCHED_RR | SCHED_DEADLINE)
}

fn restore_target(original: &BTreeSet<u32>, online: &BTreeSet<u32>) -> BTreeSet<u32> {
    if original.is_superset(online) || original.is_empty() {
        original.union(online).copied().collect()
    } else {
        original.clone()
    }
}

/// Undo of the fence for threads pinned to `mask`.
struct Undo<'a> {
    proc_root: &'a Path,
    mask: &'a BTreeSet<u32>,
    online: &'a BTreeSet<u32>,
}

impl Undo<'_> {
    /// Restore one thread if it is still the same thread (birth time, when known) and still on
    /// the fence mask. Both are re-read right before the syscall: the TID is only a number, and
    /// for it to name another thread in between, the whole PID space would have to wrap within
    /// that window.
    fn thread(
        &self,
        tgid: u32,
        tid: u32,
        start: Option<u64>,
        original: &BTreeSet<u32>,
        setter: &mut dyn AffinitySetter,
    ) -> Outcome {
        let Some((now_start, _)) = read_task_stat(self.proc_root, tgid, tid) else {
            return Outcome::NotOurs;
        };
        if start.is_some_and(|s| s != now_start) {
            return Outcome::NotOurs;
        }
        if read_task_cpus(self.proc_root, tgid, tid).as_ref() != Some(self.mask) {
            return Outcome::NotOurs;
        }
        let target = restore_target(original, self.online);
        let res = match setter.set_affinity(tid, &target) {
            // Original set no longer valid (CPUs went offline): fall back to every online CPU.
            Err(e) if e.raw_os_error() == Some(EINVAL) && &target != self.online => {
                setter.set_affinity(tid, self.online)
            }
            r => r,
        };
        match res {
            Ok(()) => Outcome::Restored,
            Err(e) if e.raw_os_error() == Some(ESRCH) => Outcome::NotOurs,
            Err(_) => Outcome::Failed,
        }
    }
}

fn fmt_start(start: Option<u64>) -> String {
    start.map_or_else(|| "-".to_string(), |s| s.to_string())
}

fn parse_start(text: &str) -> Option<Option<u64>> {
    if text == "-" {
        Some(None)
    } else {
        text.parse().ok().map(Some)
    }
}

fn parse_id(text: &str) -> Option<u32> {
    text.parse::<u32>().ok().filter(|&v| v > 0)
}

/// Journal text for one fence mask.
///
/// ```text
/// F <mask>
/// P <tgid> <starttime|-> <original>
/// T <tgid> <tid> <starttime|-> <original>
/// ```
fn write_group<'a>(
    out: &mut String,
    mask: &BTreeSet<u32>,
    threads: &BTreeMap<u32, Fenced>,
    procs: impl Iterator<Item = (&'a u32, &'a FencedProc)>,
) {
    out.push_str(&format!("F\t{}\n", affinity::format_cpulist(mask)));
    for (tgid, p) in procs {
        out.push_str(&format!(
            "P\t{tgid}\t{}\t{}\n",
            fmt_start(p.start),
            affinity::format_cpulist(&p.original)
        ));
    }
    for (tid, f) in threads {
        out.push_str(&format!(
            "T\t{}\t{tid}\t{}\t{}\n",
            f.tgid,
            fmt_start(f.start),
            affinity::format_cpulist(&f.original)
        ));
    }
}

/// Parse a journal. Old journals (`T <tgid> <tid> <original>`, no birth times) are read too:
/// their threads are restored only while still on the fence mask, and their processes swept.
fn parse_journal(text: &str) -> BTreeMap<BTreeSet<u32>, Owed> {
    let mut out: BTreeMap<BTreeSet<u32>, Owed> = BTreeMap::new();
    let mut mask: Option<BTreeSet<u32>> = None;
    for line in text.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if let ["F", list] = parts.as_slice() {
            let m = affinity::parse_cpus_bounded(list);
            mask = (!m.is_empty()).then_some(m);
            continue;
        }
        let Some(m) = &mask else {
            continue;
        };
        let owed = out.entry(m.clone()).or_default();
        match parts.as_slice() {
            ["P", tgid, start, orig] => {
                let (Some(tgid), Some(start)) = (parse_id(tgid), parse_start(start)) else {
                    continue;
                };
                let original = affinity::parse_cpus_bounded(orig);
                owed.procs.entry(tgid).or_insert(FencedProc { start, original });
            }
            ["T", tgid, tid, start, orig] => {
                let (Some(tgid), Some(tid), Some(start)) =
                    (parse_id(tgid), parse_id(tid), parse_start(start))
                else {
                    continue;
                };
                let original = affinity::parse_cpus_bounded(orig);
                owed.threads.insert(tid, Fenced { tgid, start, original });
            }
            ["T", tgid, tid, orig] => {
                let (Some(tgid), Some(tid)) = (parse_id(tgid), parse_id(tid)) else {
                    continue;
                };
                let original = affinity::parse_cpus_bounded(orig);
                owed.procs
                    .entry(tgid)
                    .or_insert_with(|| FencedProc { start: None, original: original.clone() });
                owed.threads.insert(tid, Fenced { tgid, start: None, original });
            }
            _ => {}
        }
    }
    out.retain(|_, o| !o.is_empty());
    out
}

impl CcdFence {
    pub fn new(proc_root: impl Into<PathBuf>, state_path: Option<PathBuf>) -> Self {
        Self {
            proc_root: proc_root.into(),
            exe_root: PathBuf::from("/"),
            state_path,
            agent_hashes: AGENT_EXE_HASHES.to_vec(),
            facts: HashMap::new(),
            fenced: BTreeMap::new(),
            tgid_original: HashMap::new(),
            skipped: HashSet::new(),
            games_checked: HashMap::new(),
            active_mask: None,
            owed: BTreeMap::new(),
            last_online: BTreeSet::new(),
            drop_setter: None,
            warned_setter: false,
            warned_journal: false,
        }
    }

    #[cfg(test)]
    fn with_agent_hashes(mut self, hashes: Vec<u64>) -> Self {
        self.agent_hashes = hashes;
        self
    }

    #[cfg(test)]
    fn with_exe_root(mut self, root: PathBuf) -> Self {
        self.exe_root = root;
        self
    }

    /// Restore everything with `setter` when the fence is dropped (clean exit without release).
    pub fn restore_on_drop(&mut self, setter: Box<dyn AffinitySetter>) {
        self.drop_setter = Some(setter);
    }

    pub fn is_active(&self) -> bool {
        self.active_mask.is_some()
    }

    /// Restores that failed and are retried on later ticks.
    pub fn has_owed(&self) -> bool {
        !self.owed.is_empty()
    }

    pub fn owed_threads(&self) -> usize {
        self.owed.values().map(|o| o.threads.len()).sum()
    }

    pub fn fenced_threads(&self) -> usize {
        self.fenced.len()
    }

    fn agent_name(&self, name: &str) -> bool {
        !name.is_empty() && self.agent_hashes.contains(&agent_gate::fnv1a64(name.as_bytes()))
    }

    /// Whether a process is a Chromium-family binary: known by name, or an absolute local
    /// executable with the Chromium runtime files next to it (Electron and CEF apps).
    fn is_chromium_binary(&self, comm_l: &str, base0: &str, argv0: Option<&str>) -> bool {
        if CHROMIUM_FAMILY.contains(&comm_l) || CHROMIUM_FAMILY.contains(&base0) {
            return true;
        }
        let Some(exe) = argv0 else {
            return false;
        };
        let path = Path::new(exe);
        let local = LOCAL_EXE_PREFIXES.iter().any(|p| exe.starts_with(p));
        let plain = path
            .components()
            .all(|c| matches!(c, std::path::Component::RootDir | std::path::Component::Normal(_)));
        if !local || !plain {
            return false;
        }
        let Some(dir) = path.parent() else {
            return false;
        };
        let dir = self.exe_root.join(dir.strip_prefix("/").unwrap_or(dir));
        CHROMIUM_RUNTIME_FILES
            .iter()
            .any(|f| fs::metadata(dir.join(f)).is_ok_and(|m| m.is_file()))
    }

    fn classify(&self, pid: u32, comm: &str) -> (Role, String) {
        let comm_l = comm.trim().to_ascii_lowercase();
        let raw = fs::read(self.proc_root.join(pid.to_string()).join("cmdline")).unwrap_or_default();
        let args: Vec<String> = raw
            .split(|&b| b == 0)
            .filter(|a| !a.is_empty())
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        let base0 = args.first().map(|a| base_lower(a)).unwrap_or_default();
        let exe_base = if base0.is_empty() { comm_l.clone() } else { base0.clone() };
        // A fenced NFUA name wins over the multi-call binary's own (protected) name.
        let fenced_nfua = FENCED_NFUA_DAEMONS.contains(&comm_l.as_str());
        if !fenced_nfua && (is_protected(&comm_l) || (!base0.is_empty() && is_protected(&base0))) {
            return (Role::Protected, exe_base);
        }
        if args.iter().skip(1).any(|a| a.starts_with("--type="))
            && self.is_chromium_binary(&comm_l, &base0, args.first().map(String::as_str))
        {
            return (Role::ChromiumChild, exe_base);
        }
        let names = [comm_l.as_str(), base0.as_str()];
        if names.iter().any(|n| {
            !n.is_empty()
                && (BROWSERS.contains(n)
                    || TOOLCHAIN.contains(n)
                    || NAMED_HOGS.contains(n)
                    || FENCED_NFUA_DAEMONS.contains(n))
        }) {
            return (Role::Churner, exe_base);
        }
        let script = if INTERPRETERS.contains(&base0.as_str()) {
            args.get(1).map(|a| base_lower(a)).unwrap_or_default()
        } else {
            String::new()
        };
        if self.agent_name(&comm_l) || self.agent_name(&base0) || self.agent_name(&script) {
            return (Role::Churner, exe_base);
        }
        // Agent sessions are also recognised by their environment (needs ptrace-level read
        // access to other users' environ; silently skipped when the kernel refuses).
        if let Ok(env) = fs::read(self.proc_root.join(pid.to_string()).join("environ")) {
            if agent_gate::environ_blob_is_agent(&env) {
                return (Role::Churner, exe_base);
            }
        }
        (Role::Plain, exe_base)
    }

    fn refresh_facts(&mut self, snap: &ProcSnapshot) {
        self.facts.retain(|pid, f| {
            snap.get(pid)
                .map(|(comm, _, st)| *st == f.starttime && *comm == f.comm)
                .unwrap_or(false)
        });
        for (&pid, (comm, _, st)) in snap {
            if self.facts.contains_key(&pid) {
                continue;
            }
            let (role, exe_base) = self.classify(pid, comm);
            self.facts.insert(
                pid,
                ProcFacts {
                    starttime: *st,
                    comm: comm.clone(),
                    exe_base,
                    role,
                },
            );
        }
    }

    /// Chromium/Electron main processes: same-binary ancestors of `--type=` helpers.
    fn chromium_mains(&self, snap: &ProcSnapshot) -> HashSet<u32> {
        let mut mains = HashSet::new();
        for (&pid, f) in &self.facts {
            if f.role != Role::ChromiumChild {
                continue;
            }
            let mut cur = snap.get(&pid).map(|e| e.1).unwrap_or(0);
            for _ in 0..MAX_TREE_DEPTH {
                let Some(pf) = self.facts.get(&cur) else { break };
                if pf.role == Role::Protected || pf.exe_base != f.exe_base {
                    break;
                }
                mains.insert(cur);
                cur = snap.get(&cur).map(|e| e.1).unwrap_or(0);
            }
        }
        mains
    }

    fn decide(
        &self,
        pid: u32,
        snap: &ProcSnapshot,
        games: &BTreeSet<u32>,
        mains: &HashSet<u32>,
    ) -> Decision {
        if self.facts.get(&pid).map(|f| f.role) == Some(Role::Protected) {
            return Decision::Keep;
        }
        // Ancestor chain (self first), bounded and cycle-safe.
        let mut chain = Vec::with_capacity(8);
        let mut cur = pid;
        while chain.len() < MAX_TREE_DEPTH && cur > 1 && !chain.contains(&cur) {
            chain.push(cur);
            match snap.get(&cur) {
                Some(&(_, ppid, _)) => cur = ppid,
                None => break,
            }
        }
        // The game's tree always wins, even over a churner-looking helper (embedded browser).
        // The whole chain counts for an inherited fence: the process itself, the game (fenced
        // before it was recognised) and everything above it.
        if chain.iter().any(|p| games.contains(p)) {
            let tracked = chain
                .iter()
                .copied()
                .find(|p| self.tgid_original.contains_key(p));
            return Decision::GameTree(tracked);
        }
        let churner = chain.iter().any(|p| {
            mains.contains(p)
                || self
                    .facts
                    .get(p)
                    .is_some_and(|f| matches!(f.role, Role::Churner | Role::ChromiumChild))
        });
        if churner {
            Decision::Fence
        } else {
            Decision::Keep
        }
    }

    fn note_setter_error(&mut self, tid: u32, e: &io::Error) {
        if !self.warned_setter {
            self.warned_setter = true;
            eprintln!("nfua-sched: warning: ccd fence: sched_setaffinity({tid}) failed: {e} (further errors not logged)");
        }
    }

    /// Write the journal; the first failure is logged.
    fn save(&mut self) -> bool {
        match self.persist() {
            Ok(()) => true,
            Err(e) => {
                if !self.warned_journal {
                    self.warned_journal = true;
                    eprintln!("nfua-sched: warning: ccd fence: journal write failed: {e} (no new threads are fenced until it works)");
                }
                false
            }
        }
    }

    fn persist(&self) -> io::Result<()> {
        let Some(path) = &self.state_path else {
            return Ok(());
        };
        let mut out = String::new();
        for (mask, owed) in &self.owed {
            if !owed.is_empty() {
                write_group(&mut out, mask, &owed.threads, owed.procs.iter());
            }
        }
        if let Some(mask) = &self.active_mask {
            if !self.fenced.is_empty() || !self.tgid_original.is_empty() {
                let procs: BTreeMap<&u32, &FencedProc> = self.tgid_original.iter().collect();
                write_group(&mut out, mask, &self.fenced, procs.into_iter());
            }
        }
        if out.is_empty() {
            safe_write::remove(path)
        } else {
            safe_write::write_atomic(path, out.as_bytes(), 0o600)
        }
    }

    /// Fence (or keep fencing) all churner threads onto `mask`. Call on every scan tick while
    /// esports is active; only threads not seen before cost syscalls.
    pub fn apply(
        &mut self,
        mask: &BTreeSet<u32>,
        online: &BTreeSet<u32>,
        snap: &ProcSnapshot,
        games: &BTreeSet<u32>,
        setter: &mut dyn AffinitySetter,
    ) -> FenceStats {
        let mut stats = FenceStats::default();
        if mask.is_empty() || online.is_empty() {
            return stats;
        }
        self.last_online = online.clone();
        if self.active_mask.as_ref().is_some_and(|m| m != mask) {
            // Topology changed under us (hotplug): restore, then fence onto the new mask.
            stats.threads_restored += self.release(online, snap, setter).threads_restored;
        }
        if self.active_mask.is_none() {
            // Restores still owed on this very mask go back under the fence instead of flapping.
            if let Some(owed) = self.owed.remove(mask) {
                self.fenced.extend(owed.threads);
                for (tgid, p) in owed.procs {
                    self.tgid_original.entry(tgid).or_insert(p);
                }
            }
            self.active_mask = Some(mask.clone());
        }
        if !self.owed.is_empty() {
            stats.threads_restored += self.retry_owed(online, setter, false);
        }
        self.refresh_facts(snap);
        let mains = self.chromium_mains(snap);

        // Forget dead or reused TGIDs.
        self.tgid_original
            .retain(|tgid, p| snap.get(tgid).is_some_and(|e| p.start.is_none_or(|s| s == e.2)));
        self.fenced.retain(|_, f| snap.contains_key(&f.tgid));
        self.games_checked
            .retain(|pid, st| snap.get(pid).is_some_and(|e| e.2 == *st));
        let proc_root = self.proc_root.clone();

        let mut pids: Vec<u32> = snap.keys().copied().collect();
        pids.sort_unstable();
        let mut changed = false;
        let mut scanned_tgids: HashSet<u32> = HashSet::new();
        let mut seen_tids: HashSet<u32> = HashSet::new();
        let mut batch: Vec<(u32, u32, u64, BTreeSet<u32>)> = Vec::new();
        for pid in pids {
            match self.decide(pid, snap, games, &mains) {
                Decision::Keep | Decision::GameTree(None) => {}
                Decision::GameTree(Some(tracked)) => {
                    // A game fenced before it was recognised, or forked from a fenced process,
                    // carries the fence mask: give it its own affinity back. Done once per game
                    // process, but only once every restore went through.
                    let Some(&(_, _, start)) = snap.get(&pid) else {
                        continue;
                    };
                    if self.games_checked.get(&pid) == Some(&start) {
                        continue;
                    }
                    let (restored, done, touched) =
                        self.unfence_game(pid, tracked, mask, online, setter);
                    stats.threads_restored += restored;
                    changed |= touched;
                    if done {
                        self.games_checked.insert(pid, start);
                    }
                }
                Decision::Fence => {
                    stats.processes += 1;
                    scanned_tgids.insert(pid);
                    let ppid = snap.get(&pid).map(|e| e.1).unwrap_or(0);
                    for tid in list_tids(&proc_root, pid) {
                        seen_tids.insert(tid);
                        if self.fenced.contains_key(&tid) || self.skipped.contains(&tid) {
                            continue;
                        }
                        let Some(cur) = read_task_cpus(&proc_root, pid, tid) else {
                            continue;
                        };
                        let Some((born, policy)) = read_task_stat(&proc_root, pid, tid) else {
                            continue;
                        };
                        if policy.is_some_and(is_rt_policy) {
                            self.skipped.insert(tid);
                            continue;
                        }
                        if &cur == mask {
                            // Born from a fenced thread/process (inherited mask) -> track it so
                            // it is restored too. Otherwise someone pinned it there on purpose.
                            let inherited = self
                                .tgid_original
                                .get(&pid)
                                .or_else(|| self.tgid_original.get(&ppid))
                                .map(|p| p.original.clone());
                            match inherited {
                                Some(orig) => {
                                    let pstart = snap.get(&pid).map(|e| e.2);
                                    self.tgid_original.entry(pid).or_insert_with(|| FencedProc {
                                        start: pstart,
                                        original: orig.clone(),
                                    });
                                    self.fenced.insert(
                                        tid,
                                        Fenced { tgid: pid, start: Some(born), original: orig },
                                    );
                                    changed = true;
                                }
                                None => {
                                    self.skipped.insert(tid);
                                }
                            }
                            continue;
                        }
                        if !cur.is_superset(online) {
                            // Explicitly pinned by the user or the app: leave it alone.
                            self.skipped.insert(tid);
                            continue;
                        }
                        batch.push((pid, tid, born, cur));
                    }
                }
            }
        }
        if !batch.is_empty() {
            changed |= self.fence_batch(batch, mask, snap, setter, &mut stats);
        }
        // Exited threads of scanned processes.
        let before = self.fenced.len();
        self.fenced
            .retain(|tid, f| !scanned_tgids.contains(&f.tgid) || seen_tids.contains(tid));
        self.skipped.retain(|tid| seen_tids.contains(tid));
        if changed || self.fenced.len() != before {
            self.save();
        }
        stats
    }

    /// Journal a batch of threads, then pin them. A failed journal write pins nothing.
    fn fence_batch(
        &mut self,
        batch: Vec<(u32, u32, u64, BTreeSet<u32>)>,
        mask: &BTreeSet<u32>,
        snap: &ProcSnapshot,
        setter: &mut dyn AffinitySetter,
        stats: &mut FenceStats,
    ) -> bool {
        let mut new_procs = Vec::new();
        for (pid, tid, born, cur) in &batch {
            if !self.tgid_original.contains_key(pid) {
                let start = snap.get(pid).map(|e| e.2);
                self.tgid_original
                    .insert(*pid, FencedProc { start, original: cur.clone() });
                new_procs.push(*pid);
            }
            self.fenced.insert(
                *tid,
                Fenced { tgid: *pid, start: Some(*born), original: cur.clone() },
            );
        }
        if !self.save() {
            for (_, tid, _, _) in &batch {
                self.fenced.remove(tid);
            }
            for pid in &new_procs {
                self.tgid_original.remove(pid);
            }
            return false;
        }
        let proc_root = self.proc_root.clone();
        let mut pinned: HashSet<u32> = HashSet::new();
        for (pid, tid, born, cur) in batch {
            // Same thread, still unpinned: re-read right before the syscall.
            let same = read_task_stat(&proc_root, pid, tid).is_some_and(|(s, _)| s == born)
                && read_task_cpus(&proc_root, pid, tid).as_ref() == Some(&cur);
            if !same {
                self.fenced.remove(&tid);
                continue;
            }
            match setter.set_affinity(tid, mask) {
                Ok(()) => {
                    stats.threads_fenced += 1;
                    pinned.insert(pid);
                }
                Err(e) if e.raw_os_error() == Some(ESRCH) => {
                    self.fenced.remove(&tid);
                }
                Err(e) => {
                    self.note_setter_error(tid, &e);
                    self.fenced.remove(&tid);
                    self.skipped.insert(tid);
                }
            }
        }
        for pid in new_procs {
            if !pinned.contains(&pid) {
                self.tgid_original.remove(&pid);
            }
        }
        true
    }

    /// Restore the threads of one game-tree process that carry the fence mask: tracked threads
    /// to their saved mask, the rest to the mask of the nearest tracked process. Returns
    /// `(restored, all_done, tracking_changed)`; threads the kernel refused are kept for a retry.
    fn unfence_game(
        &mut self,
        pid: u32,
        tracked: u32,
        mask: &BTreeSet<u32>,
        online: &BTreeSet<u32>,
        setter: &mut dyn AffinitySetter,
    ) -> (usize, bool, bool) {
        let proc_root = self.proc_root.clone();
        let fallback = self
            .tgid_original
            .get(&tracked)
            .map(|p| p.original.clone())
            .unwrap_or_else(|| online.clone());
        let undo = Undo { proc_root: &proc_root, mask, online };
        let (mut restored, mut done, mut touched) = (0usize, true, false);
        for tid in list_tids(&proc_root, pid) {
            let saved = self.fenced.get(&tid).filter(|f| f.tgid == pid).cloned();
            let (start, original) = match &saved {
                Some(f) => (f.start, f.original.clone()),
                None => (None, fallback.clone()),
            };
            match undo.thread(pid, tid, start, &original, setter) {
                Outcome::Restored => {
                    restored += 1;
                    touched |= self.fenced.remove(&tid).is_some();
                }
                Outcome::NotOurs => {
                    touched |= self.fenced.remove(&tid).is_some();
                }
                Outcome::Failed => {
                    done = false;
                    if saved.is_none() {
                        // Track it so the retry (and a crash) still knows where it belongs.
                        if let Some((born, _)) = read_task_stat(&proc_root, pid, tid) {
                            self.fenced
                                .insert(tid, Fenced { tgid: pid, start: Some(born), original });
                            touched = true;
                        }
                    }
                }
            }
        }
        if done {
            let before = self.fenced.len();
            self.fenced.retain(|_, f| f.tgid != pid);
            touched |= self.fenced.len() != before;
        }
        (restored, done, touched)
    }

    /// Restore every fenced thread (and fence-mask children born since the last pass). Threads
    /// the kernel refuses stay journaled and are retried by later calls; with the fence already
    /// released this only retries those.
    pub fn release(
        &mut self,
        online: &BTreeSet<u32>,
        snap: &ProcSnapshot,
        setter: &mut dyn AffinitySetter,
    ) -> FenceStats {
        let online = if online.is_empty() {
            self.last_online.clone()
        } else {
            self.last_online = online.clone();
            online.clone()
        };
        let mut moved = false;
        if let Some(mask) = self.active_mask.take() {
            let mut procs: BTreeMap<u32, FencedProc> = self.tgid_original.drain().collect();
            // Child processes that inherited the mask after the last pass.
            let children: Vec<(u32, FencedProc)> = snap
                .iter()
                .filter(|(pid, _)| !procs.contains_key(*pid))
                .filter_map(|(&pid, (_, ppid, st))| {
                    procs.get(ppid).map(|p| {
                        (pid, FencedProc { start: Some(*st), original: p.original.clone() })
                    })
                })
                .collect();
            procs.extend(children);
            let owed = self.owed.entry(mask).or_default();
            owed.merge(Owed { threads: std::mem::take(&mut self.fenced), procs });
            self.skipped.clear();
            self.games_checked.clear();
            moved = true;
        }
        FenceStats {
            threads_restored: self.retry_owed(&online, setter, moved),
            ..FenceStats::default()
        }
    }

    /// Try every owed restore once; rewrite the journal to what remains when anything changed
    /// (or when `force_save`).
    fn retry_owed(
        &mut self,
        online: &BTreeSet<u32>,
        setter: &mut dyn AffinitySetter,
        force_save: bool,
    ) -> usize {
        if self.owed.is_empty() {
            if force_save {
                self.save();
            }
            return 0;
        }
        let proc_root = self.proc_root.clone();
        let before = self.owed.clone();
        let mut all = std::mem::take(&mut self.owed);
        let mut restored = 0usize;
        for (mask, owed) in all.iter_mut() {
            let undo = Undo { proc_root: &proc_root, mask, online };
            let mut handled: HashSet<u32> = HashSet::new();
            for (tid, f) in std::mem::take(&mut owed.threads) {
                handled.insert(tid);
                match undo.thread(f.tgid, tid, f.start, &f.original, setter) {
                    Outcome::Restored => restored += 1,
                    Outcome::NotOurs => {}
                    Outcome::Failed => {
                        owed.threads.insert(tid, f);
                    }
                }
            }
            for (tgid, p) in std::mem::take(&mut owed.procs) {
                if !proc_is(&proc_root, tgid, p.start) {
                    continue; // gone or reused
                }
                for tid in list_tids(&proc_root, tgid) {
                    if handled.contains(&tid) {
                        continue;
                    }
                    let Some((born, _)) = read_task_stat(&proc_root, tgid, tid) else {
                        continue;
                    };
                    match undo.thread(tgid, tid, Some(born), &p.original, setter) {
                        Outcome::Restored => restored += 1,
                        Outcome::NotOurs => {}
                        Outcome::Failed => {
                            owed.threads.insert(
                                tid,
                                Fenced { tgid, start: Some(born), original: p.original.clone() },
                            );
                        }
                    }
                }
                if owed.threads.values().any(|f| f.tgid == tgid) {
                    owed.procs.insert(tgid, p);
                }
            }
        }
        all.retain(|_, o| !o.is_empty());
        self.owed = all;
        if force_save || self.owed != before {
            self.save();
        }
        restored
    }

    /// Restore what a previous instance left fenced (crash, `panic = "abort"`, SIGKILL). The
    /// journal stays until the restores are done; what the kernel refuses is kept in it and
    /// retried by later [`Self::release`] calls.
    pub fn recover(&mut self, online: &BTreeSet<u32>, setter: &mut dyn AffinitySetter) -> usize {
        let Some(path) = self.state_path.clone() else {
            return 0;
        };
        let Ok(text) = safe_write::read_bounded(&path, MAX_JOURNAL_BYTES) else {
            return 0;
        };
        if !online.is_empty() {
            self.last_online = online.clone();
        }
        for (mask, owed) in parse_journal(&text) {
            self.owed.entry(mask).or_default().merge(owed);
        }
        self.retry_owed(online, setter, true)
    }

    /// Best-effort restore straight from the journal, for paths that cannot reach the live
    /// fence (the panic hook).
    pub fn restore_from_journal(
        proc_root: &Path,
        state_path: &Path,
        online: &BTreeSet<u32>,
        setter: &mut dyn AffinitySetter,
    ) -> usize {
        CcdFence::new(proc_root, Some(state_path.to_path_buf())).recover(online, setter)
    }
}

impl Drop for CcdFence {
    fn drop(&mut self) {
        let Some(mut setter) = self.drop_setter.take() else {
            return;
        };
        if self.active_mask.is_some() || !self.owed.is_empty() {
            let online = self.last_online.clone();
            self.release(&online, &ProcSnapshot::new(), setter.as_mut());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::affinity::mock::MockAffinity;
    use crate::testfs::FakeRoot;

    fn cpus(r: std::ops::Range<u32>) -> BTreeSet<u32> {
        r.collect()
    }

    fn snap_of(root: &FakeRoot, pids: &[(u32, u32, &str)]) -> ProcSnapshot {
        let _ = root;
        pids.iter()
            .map(|&(pid, ppid, comm)| (pid, (comm.to_string(), ppid, 1000 + pid as u64)))
            .collect()
    }

    /// A desktop with a browser, an Electron IDE (main + helpers + its agent CLI child running a
    /// build), the indexer, protected session processes, and a game.
    fn desktop(root: &FakeRoot) -> ProcSnapshot {
        let list: Vec<(u32, u32, &str, Vec<&str>)> = vec![
            (100, 1, "nfua-sessiond", vec!["/usr/bin/nfua-sessiond"]),
            (101, 100, "nfua-wm", vec!["/usr/bin/nfua-wm"]),
            (102, 100, "nfua-searchd", vec!["/usr/bin/nfua-searchd"]),
            (103, 100, "pipewire", vec!["/usr/bin/pipewire"]),
            (200, 100, "chrome", vec!["/opt/google/chrome/chrome"]),
            (201, 200, "chrome", vec!["/opt/google/chrome/chrome", "--type=renderer"]),
            (300, 100, "fooide", vec!["/opt/fooide/fooide"]),
            (301, 300, "fooide", vec!["/opt/fooide/fooide", "--type=zygote"]),
            (302, 301, "fooide", vec!["/opt/fooide/fooide", "--type=renderer"]),
            (303, 300, "lang_server", vec!["/opt/fooide/bin/lang_server"]),
            (304, 303, "bash", vec!["bash", "-c", "x"]),
            (305, 304, "helperbot", vec!["helperbot", "-p"]),
            (306, 305, "cargo", vec!["cargo", "build"]),
            (307, 306, "rustc", vec!["rustc", "--crate-name", "x"]),
            (400, 100, "steam", vec!["/home/u/.steam/steam"]),
            (401, 400, "reaper", vec!["reaper", "SteamLaunch"]),
            (402, 401, "Game.exe", vec![r"Z:\steamapps\common\G\Game.exe"]),
            (403, 402, "Game.exe", vec![r"Z:\steamapps\common\G\cef.exe", "--type=renderer"]),
            (500, 100, "xterm", vec!["xterm"]),
            (501, 500, "bash", vec!["bash"]),
            (510, 501, "helperbot", vec!["/home/u/.local/bin/helperbot"]),
            (511, 510, "node", vec!["node", "tool.js"]),
            (520, 501, "node", vec!["node", "/opt/helperbot/bin/helperbot"]),
        ];
        let mut snap = ProcSnapshot::new();
        for (pid, ppid, comm, argv) in list {
            root.add_proc(pid, ppid, comm, &argv, 1000 + pid as u64);
            snap.insert(pid, (comm.to_string(), ppid, 1000 + pid as u64));
        }
        // The Electron IDE ships the Chromium runtime next to its binary.
        root.write("opt/fooide/icudtl.dat", "icu");
        // Extra threads: a second chrome worker, an RT audio thread in chrome, a pinned thread.
        root.add_thread(200, 210, "ThreadPoolForeg", "0-15", 0);
        root.add_thread(200, 211, "AudioOutputDev", "0-15", SCHED_RR);
        root.add_thread(200, 212, "pinned", "3", 0);
        snap
    }

    fn fence_at(root: &FakeRoot, journal: &str) -> CcdFence {
        CcdFence::new(root.proc(), Some(root.path(journal)))
            .with_agent_hashes(vec![agent_gate::fnv1a64(b"helperbot")])
            .with_exe_root(root.base.clone())
    }

    fn fence_for(root: &FakeRoot) -> CcdFence {
        fence_at(root, "fence-saved.tsv")
    }

    /// Mirror what the kernel would show after the mock's calls.
    fn reflect(root: &FakeRoot, fence: &CcdFence, cpus: &str) {
        for (tid, f) in fence.fenced.clone() {
            root.add_thread(f.tgid, tid, "x", cpus, 0);
        }
    }

    #[test]
    fn fences_churners_and_spares_games_session_and_pinned_threads() {
        let root = FakeRoot::new("fence");
        let snap = desktop(&root);
        let games = BTreeSet::from([402u32]);
        let online = cpus(0..16);
        let mask = cpus(8..16);
        let mut fence = fence_for(&root);
        let mut mock = MockAffinity::default();
        let st = fence.apply(&mask, &online, &snap, &games, &mut mock);

        let touched: BTreeSet<u32> = mock.calls.iter().map(|(t, _)| *t).collect();
        let expect: BTreeSet<u32> =
            [102, 200, 210, 201, 300, 301, 302, 303, 304, 305, 306, 307, 510, 511, 520]
                .into_iter()
                .collect();
        assert_eq!(touched, expect);
        assert!(mock.calls.iter().all(|(_, c)| *c == mask));
        assert_eq!(st.threads_fenced, expect.len());
        // Never: session daemons, audio server, RT thread, pinned thread, steam, game tree, shell.
        for t in [100, 101, 103, 211, 212, 400, 401, 402, 403, 500, 501] {
            assert!(!touched.contains(&t), "tid {t} must not be fenced");
        }
        let journal = root.read("fence-saved.tsv");
        assert!(journal.starts_with("F\t8-15\n"));
        assert!(journal.contains("P\t200\t1200\t0-15\n"));
        assert!(journal.contains("T\t200\t210\t100\t0-15\n"));

        // Second tick: nothing new -> no syscalls.
        for (tid, c) in &mock.current {
            root.add_thread(fence.fenced[tid].tgid, *tid, "x", &affinity::format_cpulist(c), 0);
        }
        let n = mock.calls.len();
        fence.apply(&mask, &online, &snap, &games, &mut mock);
        assert_eq!(mock.calls.len(), n);
    }

    #[test]
    fn capture_archive_and_named_hogs_are_fenced_but_a_java_game_is_not() {
        let root = FakeRoot::new("fence-hogs");
        let list: Vec<(u32, u32, &str, Vec<&str>)> = vec![
            (100, 1, "nfua-sessiond", vec!["/usr/bin/nfua-sessiond"]),
            (600, 100, "nfua-capture-d", vec!["/usr/libexec/nfua/nfua-capture-d"]),
            (601, 100, "ffmpeg", vec!["/usr/bin/ffmpeg", "-i", "x"]),
            (602, 100, "java", vec!["/usr/bin/java", "-jar", "ide.jar"]),
            (603, 100, "obs", vec!["/usr/bin/obs"]),
            (604, 100, "node", vec!["node", "server.js"]),
            (605, 100, "tar", vec!["tar", "-xf", "a.tar.xz"]),
            (606, 605, "xz", vec!["xz", "-d"]),
            (607, 100, "nfua-arcworker", vec!["/usr/libexec/nfua/nfua-shell-bin", "--arcworker"]),
            (608, 607, "7zz", vec!["7zz", "x", "a.7z"]),
            (609, 100, "nfua-taskbar", vec!["/usr/libexec/nfua/nfua-taskbar"]),
            (700, 100, "java", vec!["/home/u/game/bin/java", "-jar", "game.jar"]),
        ];
        let mut snap = ProcSnapshot::new();
        for (pid, ppid, comm, argv) in list {
            root.add_proc(pid, ppid, comm, &argv, 1000 + pid as u64);
            snap.insert(pid, (comm.to_string(), ppid, 1000 + pid as u64));
        }
        let mut fence = fence_for(&root);
        let mut mock = MockAffinity::default();
        fence.apply(&cpus(8..16), &cpus(0..16), &snap, &BTreeSet::from([700u32]), &mut mock);
        let touched: BTreeSet<u32> = mock.calls.iter().map(|(t, _)| *t).collect();
        assert_eq!(touched, BTreeSet::from([600, 601, 602, 603, 604, 605, 606, 607, 608]));
    }

    #[test]
    fn journal_write_failure_fences_nothing() {
        let root = FakeRoot::new("fence-nojournal");
        let snap = desktop(&root);
        // The journal directory does not exist: every write fails.
        let mut fence = fence_at(&root, "missing/fence-saved.tsv");
        let mut mock = MockAffinity::default();
        let st = fence.apply(&cpus(8..16), &cpus(0..16), &snap, &BTreeSet::from([402]), &mut mock);
        assert!(mock.calls.is_empty(), "no affinity change without a journal entry");
        assert_eq!(st.threads_fenced, 0);
        assert!(fence.fenced.is_empty());
        assert!(fence.tgid_original.is_empty());
        // Once the journal works, the same threads are fenced on the next tick.
        fs::create_dir_all(root.path("missing")).unwrap();
        let st = fence.apply(&cpus(8..16), &cpus(0..16), &snap, &BTreeSet::from([402]), &mut mock);
        assert_eq!(st.threads_fenced, 15);
        assert!(root.read("missing/fence-saved.tsv").contains("T\t307\t307\t100\t0-15\n"));
    }

    #[test]
    fn stat_fields_are_counted_after_the_last_paren() {
        let line = FakeRoot::stat_line(42, "we) ird (name", 7, 987_654, 0, SCHED_RR);
        assert_eq!(stat_starttime(&line), Some(987_654));
        assert_eq!(stat_policy(&line), Some(SCHED_RR));
        assert_eq!(stat_starttime("42 (x) S 1"), None);
        assert_eq!(stat_starttime("garbage"), None);
    }

    #[test]
    fn new_threads_and_children_are_fenced_on_later_ticks_and_all_restored() {
        let root = FakeRoot::new("fence-new");
        let mut snap = desktop(&root);
        let games = BTreeSet::from([402u32]);
        let online = cpus(0..16);
        let mask = cpus(8..16);
        let mut fence = fence_for(&root);
        let mut mock = MockAffinity::default();
        fence.apply(&mask, &online, &snap, &games, &mut mock);
        // Reflect the kernel state in the fake tree.
        reflect(&root, &fence, "8-15");
        // Chrome spawns a brand-new unpinned thread, and cargo forks a child that inherits 8-15.
        root.add_thread(200, 220, "NewWorker", "0-15", 0);
        root.add_proc(308, 306, "rustc", &["rustc"], 1308);
        root.add_thread(308, 308, "rustc", "8-15", 0);
        snap.insert(308, ("rustc".into(), 306, 1308));
        let n = mock.calls.len();
        fence.apply(&mask, &online, &snap, &games, &mut mock);
        let new_calls: Vec<u32> = mock.calls[n..].iter().map(|(t, _)| *t).collect();
        assert_eq!(new_calls, vec![220]);
        assert!(fence.fenced.contains_key(&308), "inherited child tracked for restore");
        root.add_thread(200, 220, "NewWorker", "8-15", 0);
        // A grandchild born after the last pass with the inherited mask.
        root.add_proc(309, 306, "cc", &["cc"], 1309);
        root.add_thread(309, 309, "cc", "8-15", 0);
        snap.insert(309, ("cc".into(), 306, 1309));

        let mut restore = MockAffinity::default();
        let st = fence.release(&online, &snap, &mut restore);
        let restored: BTreeSet<u32> = restore.calls.iter().map(|(t, _)| *t).collect();
        for t in [102, 200, 210, 220, 201, 300, 301, 302, 303, 304, 305, 306, 307, 308, 309] {
            assert!(restored.contains(&t), "tid {t} must be restored");
        }
        assert!(restore.calls.iter().all(|(_, c)| *c == online));
        assert_eq!(st.threads_restored, restored.len());
        assert!(!fence.is_active());
        assert!(!fence.has_owed());
        assert!(!root.exists("fence-saved.tsv"));
    }

    #[test]
    fn release_skips_threads_changed_by_someone_else() {
        let root = FakeRoot::new("fence-changed");
        let snap = desktop(&root);
        let online = cpus(0..16);
        let mask = cpus(8..16);
        let mut fence = fence_for(&root);
        let mut mock = MockAffinity::default();
        fence.apply(&mask, &online, &snap, &BTreeSet::from([402]), &mut mock);
        reflect(&root, &fence, "8-15");
        root.add_thread(200, 210, "x", "12", 0); // user re-pinned it during the match
        root.remove("proc/307"); // rustc exited
        let mut restore = MockAffinity::default();
        fence.release(&online, &snap, &mut restore);
        let restored: BTreeSet<u32> = restore.calls.iter().map(|(t, _)| *t).collect();
        assert!(!restored.contains(&210));
        assert!(!restored.contains(&307));
        assert!(restored.contains(&200));
    }

    #[test]
    fn failed_release_stays_journaled_is_retried_and_readopted_on_reentry() {
        let root = FakeRoot::new("fence-owed");
        let snap = desktop(&root);
        let online = cpus(0..16);
        let mask = cpus(8..16);
        let mut fence = fence_for(&root);
        let mut mock = MockAffinity::default();
        fence.apply(&mask, &online, &snap, &BTreeSet::from([402]), &mut mock);
        reflect(&root, &fence, "8-15");

        let mut refuse = MockAffinity::default();
        refuse.fail_with.insert(307, 1); // EPERM
        refuse.fail_with.insert(210, 11); // EAGAIN
        fence.release(&online, &snap, &mut refuse);
        assert_eq!(fence.owed_threads(), 2);
        let journal = root.read("fence-saved.tsv");
        assert!(journal.contains("T\t307\t307\t100\t0-15\n"));
        assert!(journal.contains("T\t200\t210\t100\t0-15\n"));
        assert!(!journal.contains("T\t306\t306"), "restored threads leave the journal");
        for tid in [200, 201, 300, 306] {
            root.add_thread(tid, tid, "x", "0-15", 0);
        }

        // Esports comes back on the same mask: the still-fenced threads are taken back as-is.
        let mut again = MockAffinity::default();
        fence.apply(&mask, &online, &snap, &BTreeSet::from([402]), &mut again);
        assert!(!again.calls.iter().any(|(t, _)| [210, 307].contains(t)));
        assert!(fence.fenced.contains_key(&307) && fence.fenced.contains_key(&210));
        assert!(!fence.has_owed());
        reflect(&root, &fence, "8-15");

        // A later release that works restores them and removes the journal.
        let mut ok = MockAffinity::default();
        fence.release(&online, &snap, &mut ok);
        assert!(ok.calls.contains(&(307, online.clone())));
        assert!(ok.calls.contains(&(210, online.clone())));
        assert!(!fence.has_owed());
        assert!(!root.exists("fence-saved.tsv"));
    }

    #[test]
    fn game_forked_from_fenced_process_gets_whole_machine_back() {
        let root = FakeRoot::new("fence-game");
        let mut snap = desktop(&root);
        let online = cpus(0..16);
        let mask = cpus(8..16);
        let mut fence = fence_for(&root);
        let mut mock = MockAffinity::default();
        fence.apply(&mask, &online, &snap, &BTreeSet::from([402]), &mut mock);
        // A game launched from the IDE's terminal shell (fenced) inherited 8-15.
        root.add_proc(600, 304, "native_game", &["/games/native_game"], 1600);
        root.add_thread(600, 600, "native_game", "8-15", 0);
        root.add_thread(600, 601, "render", "8-15", 0);
        snap.insert(600, ("native_game".into(), 304, 1600));
        let n = mock.calls.len();
        fence.apply(&mask, &online, &snap, &BTreeSet::from([402, 600]), &mut mock);
        let calls = mock.calls[n..].to_vec();
        assert!(calls.contains(&(600, online.clone())));
        assert!(calls.contains(&(601, online.clone())));
        assert!(!calls.iter().any(|(t, c)| [600, 601].contains(t) && *c == mask));
        // Checked once: the next tick costs nothing for the game.
        root.add_thread(600, 600, "native_game", "0-15", 0);
        root.add_thread(600, 601, "render", "0-15", 0);
        let n2 = mock.calls.len();
        fence.apply(&mask, &online, &snap, &BTreeSet::from([402, 600]), &mut mock);
        assert!(!mock.calls[n2..].iter().any(|(t, _)| [600, 601].contains(t)));
    }

    #[test]
    fn game_recognised_after_being_fenced_is_unfenced_with_retries() {
        let root = FakeRoot::new("fence-late-game");
        // A game binary that also matched a churner name, fenced before detection confirmed it.
        root.add_proc(700, 1, "make", &["/games/make"], 1700);
        root.add_thread(700, 701, "render", "0-15", 0);
        let snap = snap_of(&root, &[(700, 1, "make")]);
        let online = cpus(0..16);
        let mask = cpus(8..16);
        let mut fence = fence_for(&root);
        let mut mock = MockAffinity::default();
        fence.apply(&mask, &online, &snap, &BTreeSet::new(), &mut mock);
        assert_eq!(fence.fenced.len(), 2);
        reflect(&root, &fence, "8-15");

        // Now it is a game. One thread refuses the first restore.
        let games = BTreeSet::from([700u32]);
        let mut first = MockAffinity::default();
        first.fail_with.insert(701, 1);
        let st = fence.apply(&mask, &online, &snap, &games, &mut first);
        assert_eq!(st.threads_restored, 1);
        assert_eq!(first.calls, vec![(700, online.clone()), (701, online.clone())]);
        assert!(fence.fenced.contains_key(&701), "refused restore stays tracked");
        assert!(root.read("fence-saved.tsv").contains("T\t700\t701\t100\t0-15\n"));
        root.add_thread(700, 700, "make", "0-15", 0);

        // Retried on the next tick, then never again.
        let mut second = MockAffinity::default();
        fence.apply(&mask, &online, &snap, &games, &mut second);
        assert_eq!(second.calls, vec![(701, online.clone())]);
        assert!(fence.fenced.is_empty());
        root.add_thread(700, 701, "render", "0-15", 0);
        let mut third = MockAffinity::default();
        fence.apply(&mask, &online, &snap, &games, &mut third);
        assert!(third.calls.is_empty());
    }

    #[test]
    fn crash_recovery_restores_from_state_file() {
        let root = FakeRoot::new("fence-crash");
        let snap = desktop(&root);
        let online = cpus(0..16);
        let mask = cpus(8..16);
        let mut fence = fence_for(&root);
        let mut mock = MockAffinity::default();
        fence.apply(&mask, &online, &snap, &BTreeSet::from([402]), &mut mock);
        reflect(&root, &fence, "8-15");
        root.add_thread(300, 350, "late", "8-15", 0); // inherited after the last persist
        drop(fence); // simulated crash: no release
        assert!(root.exists("fence-saved.tsv"));
        let mut rec = MockAffinity::default();
        let mut next = fence_for(&root);
        let n = next.recover(&online, &mut rec);
        let restored: BTreeSet<u32> = rec.calls.iter().map(|(t, _)| *t).collect();
        assert!(restored.contains(&200) && restored.contains(&307) && restored.contains(&350));
        assert_eq!(n, restored.len());
        assert!(!root.exists("fence-saved.tsv"));
        // No file: no-op.
        assert_eq!(fence_for(&root).recover(&online, &mut rec), 0);
    }

    #[test]
    fn recovery_keeps_refused_restores_and_drops_reused_threads() {
        let root = FakeRoot::new("fence-recover");
        let snap = desktop(&root);
        let online = cpus(0..16);
        let mask = cpus(8..16);
        let mut fence = fence_for(&root);
        let mut mock = MockAffinity::default();
        fence.apply(&mask, &online, &snap, &BTreeSet::from([402]), &mut mock);
        reflect(&root, &fence, "8-15");
        drop(fence);
        // TID 210 died and the number now names a newer thread (born later) on the same mask.
        root.add_thread_born(200, 210, "other", "8-15", 0, 5_000);
        // Process 520 is gone and its PID was reused by an unrelated process.
        root.remove("proc/520");
        root.add_proc(520, 1, "other", &["other"], 9_520);
        root.add_thread_born(520, 520, "other", "8-15", 0, 9_520);

        let mut rec = MockAffinity::default();
        rec.fail_with.insert(307, 1); // EPERM
        let mut next = fence_for(&root);
        next.recover(&online, &mut rec);
        let called: BTreeSet<u32> = rec.calls.iter().map(|(t, _)| *t).collect();
        assert!(!called.contains(&210), "reused TID is never touched");
        assert!(!called.contains(&520), "reused PID is never touched");
        assert!(called.contains(&200) && called.contains(&307));
        let journal = root.read("fence-saved.tsv");
        assert!(journal.contains("T\t307\t307\t100\t0-15\n"), "refused restore is kept");
        assert!(journal.contains("P\t307\t1307\t0-15\n"));
        assert!(!journal.contains("210") && !journal.contains("\t200\t"));
        assert_eq!(next.owed_threads(), 1);

        // The retry on a later tick succeeds and the journal goes away.
        let mut ok = MockAffinity::default();
        next.release(&online, &ProcSnapshot::new(), &mut ok);
        assert_eq!(ok.calls, vec![(307, online.clone())]);
        assert!(!next.has_owed());
        assert!(!root.exists("fence-saved.tsv"));
    }

    #[test]
    fn old_format_journal_is_still_restored() {
        let root = FakeRoot::new("fence-oldjournal");
        root.add_proc(200, 1, "chrome", &["chrome"], 1200);
        root.add_thread(200, 200, "chrome", "8-15", 0);
        root.add_thread(200, 210, "worker", "8-15", 0);
        root.add_thread(200, 211, "late", "8-15", 0);
        root.add_thread(200, 212, "pinned", "3", 0);
        root.write("fence-saved.tsv", "F\t8-15\nT\t200\t200\t0-15\nT\t200\t210\t0-15\n");
        let mut rec = MockAffinity::default();
        let mut fence = fence_for(&root);
        let n = fence.recover(&cpus(0..16), &mut rec);
        let called: BTreeSet<u32> = rec.calls.iter().map(|(t, _)| *t).collect();
        assert_eq!(called, BTreeSet::from([200, 210, 211]));
        assert_eq!(n, 3);
        assert!(!root.exists("fence-saved.tsv"));

        // Old entries are restored only while they still sit on the fence mask.
        for tid in [200, 210, 211] {
            root.add_thread(200, tid, "x", "0-15", 0);
        }
        root.write("fence-saved.tsv", "F\t8-15\nT\t200\t212\t0-15\n");
        let mut rec2 = MockAffinity::default();
        assert_eq!(fence_for(&root).recover(&cpus(0..16), &mut rec2), 0);
        assert!(rec2.calls.is_empty());
        assert!(!root.exists("fence-saved.tsv"));
    }

    #[test]
    fn drop_restores_when_a_setter_is_installed() {
        use std::cell::RefCell;
        use std::rc::Rc;

        struct Shared(Rc<RefCell<Vec<u32>>>);
        impl AffinitySetter for Shared {
            fn set_affinity(&mut self, tid: u32, _cpus: &BTreeSet<u32>) -> io::Result<()> {
                self.0.borrow_mut().push(tid);
                Ok(())
            }
        }

        let root = FakeRoot::new("fence-drop");
        let snap = desktop(&root);
        let mut fence = fence_for(&root);
        let mut mock = MockAffinity::default();
        fence.apply(&cpus(8..16), &cpus(0..16), &snap, &BTreeSet::from([402]), &mut mock);
        reflect(&root, &fence, "8-15");
        let log = Rc::new(RefCell::new(Vec::new()));
        fence.restore_on_drop(Box::new(Shared(log.clone())));
        drop(fence);
        let restored: BTreeSet<u32> = log.borrow().iter().copied().collect();
        assert!(restored.contains(&200) && restored.contains(&307));
        assert!(!root.exists("fence-saved.tsv"));
    }

    #[test]
    fn type_flag_counts_only_on_chromium_binaries() {
        let root = FakeRoot::new("fence-typeflag");
        root.add_proc(800, 1, "mkfs", &["/usr/sbin/mkfs", "--type=ext4"], 1800);
        root.add_proc(810, 1, "chrome", &["chrome", "--type=gpu-process"], 1810);
        root.add_proc(820, 1, "fooapp", &["/opt/fooapp/fooapp", "--type=renderer"], 1820);
        root.add_proc(830, 1, "barapp", &["/mnt/share/bar/barapp", "--type=renderer"], 1830);
        root.write("opt/fooapp/icudtl.dat", "icu");
        root.write("mnt/share/bar/icudtl.dat", "icu");
        let snap = snap_of(&root, &[(800, 1, "mkfs"), (810, 1, "chrome"), (820, 1, "fooapp"), (830, 1, "barapp")]);
        let mut fence = fence_for(&root);
        let mut mock = MockAffinity::default();
        fence.apply(&cpus(8..16), &cpus(0..16), &snap, &BTreeSet::new(), &mut mock);
        let touched: BTreeSet<u32> = mock.calls.iter().map(|(t, _)| *t).collect();
        // Chrome by name, the Electron app by its runtime files; never a generic program, never a
        // lookup on a network share.
        assert_eq!(touched, BTreeSet::from([810, 820]));
    }

    #[test]
    fn agent_environment_marks_a_process_as_churner() {
        let root = FakeRoot::new("fence-env");
        let snap = snap_of(&root, &[(700, 1, "worker")]);
        root.add_proc(700, 1, "worker", &["/opt/x/worker"], 1700);
        root.write("proc/700/environ", "HOME=/tmp\0NFUA_AGENT_READONLY=1\0");
        let mut fence = CcdFence::new(root.proc(), None);
        let mut mock = MockAffinity::default();
        fence.apply(&cpus(8..16), &cpus(0..16), &snap, &BTreeSet::new(), &mut mock);
        assert_eq!(mock.calls, vec![(700, cpus(8..16))]);

        // Without the marker the same process is left alone.
        let root2 = FakeRoot::new("fence-env2");
        root2.add_proc(700, 1, "worker", &["/opt/x/worker"], 1700);
        root2.write("proc/700/environ", "HOME=/tmp\0");
        let mut fence2 = CcdFence::new(root2.proc(), None);
        let mut mock2 = MockAffinity::default();
        fence2.apply(&cpus(8..16), &cpus(0..16), &snap, &BTreeSet::new(), &mut mock2);
        assert!(mock2.calls.is_empty());
    }

    #[test]
    fn builtin_agent_hashes_are_well_formed() {
        assert_eq!(AGENT_EXE_HASHES.len(), 5);
        let uniq: HashSet<u64> = AGENT_EXE_HASHES.iter().copied().collect();
        assert_eq!(uniq.len(), AGENT_EXE_HASHES.len());
        // A neutral name never matches.
        let f = CcdFence::new("/nonexistent", None);
        assert!(!f.agent_name("bash"));
        assert!(!f.agent_name(""));
    }

    #[test]
    fn archive_worker_is_fenced_and_audio_filters_stay_protected() {
        let root = FakeRoot::new("fence-arc");
        root.add_proc(600, 1, "nfua-arcworker", &["nfua-arcworker"], 1600);
        root.add_proc(604, 1, "nfua-arcworker", &["/usr/lib/nfua-os/nfua-shell-bin"], 1604);
        root.add_proc(601, 600, "7z", &["/usr/bin/7z", "a", "-t7z"], 1601);
        let conf = root.path("home/.config/nfua/sound/mic-gate.conf");
        let conf = conf.to_string_lossy();
        root.add_proc(602, 1, "pipewire", &["pipewire", "-c", &conf], 1602);
        root.add_proc(603, 1, "nfua-explorer", &["/usr/bin/nfua-shell-bin", "nfua-explorer"], 1603);
        let fence = fence_for(&root);
        assert_eq!(fence.classify(600, "nfua-arcworker").0, Role::Churner);
        assert_eq!(fence.classify(604, "nfua-arcworker").0, Role::Churner, "whatever argv[0] says");
        assert_eq!(fence.classify(602, "pipewire").0, Role::Protected, "mic filters are audio");
        assert_eq!(fence.classify(603, "nfua-explorer").0, Role::Protected);
        let snap: ProcSnapshot = [(600, ("nfua-arcworker".into(), 1, 1600)), (601, ("7z".into(), 600, 1601))].into_iter().collect();
        let mut fence = fence_for(&root);
        let mut mock = MockAffinity::default();
        fence.apply(&cpus(8..16), &cpus(0..16), &snap, &BTreeSet::new(), &mut mock);
        assert!(fence.fenced.contains_key(&600), "worker fenced to the background CCD");
        assert!(fence.fenced.contains_key(&601), "and the 7z it runs");
    }

    #[test]
    fn failed_setter_is_tolerated_and_skipped() {
        let root = FakeRoot::new("fence-fail");
        let snap = desktop(&root);
        let mut fence = fence_for(&root);
        let mut mock = MockAffinity::default();
        mock.fail.insert(200);
        fence.apply(&cpus(8..16), &cpus(0..16), &snap, &BTreeSet::from([402]), &mut mock);
        assert!(!fence.fenced.contains_key(&200));
        assert!(fence.fenced.contains_key(&210));
        assert!(!root.read("fence-saved.tsv").contains("T\t200\t200\t"));
    }
}
