//! "Trim Idle Apps": which apps of the current user to offer for closing. The selection is pure
//! over a `/proc`-shaped folder, so it is tested on fixtures.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;

use nfua_common_rs::protected::{self, Protection};

/// `640 MB` / `1.5 GB` (Ukrainian `МБ` / `ГБ`, decimal comma).
pub fn format_mem_kb(kb: u64, uk: bool) -> String {
    let (mb, gb) = if uk { ("МБ", "ГБ") } else { ("MB", "GB") };
    if kb >= 1024 * 1024 {
        let v = format!("{:.1}", kb as f64 / (1024.0 * 1024.0));
        format!("{} {gb}", if uk { v.replace('.', ",") } else { v })
    } else {
        format!("{} {mb}", (kb + 512) / 1024)
    }
}


/// One process as `/proc` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcRec {
    pub pid: u32,
    pub ppid: u32,
    pub uid: u32,
    pub comm: String,
    pub cmdline: Vec<String>,
    pub rss_kb: u64,
    pub kthread: bool,
    /// Start time since boot in clock ticks (`stat` field 22): with the PID, who this process is.
    pub start: u64,
}

const PF_KTHREAD: u64 = 0x0020_0000;

/// The fields of a `stat` line after `comm`, which may hold spaces and parentheses itself.
fn stat_fields(stat: &str) -> Option<std::str::SplitWhitespace<'_>> {
    Some(stat.get(stat.rfind(')')? + 1..)?.split_whitespace())
}

/// Start time (`stat` field 22) of a `/proc/<pid>/stat` line.
pub fn parse_stat_start(stat: &str) -> Option<u64> {
    // Field 3 (state) is the first after `comm`, so field 22 is the 20th.
    stat_fields(stat)?.nth(19)?.parse().ok()
}

/// Start time of `pid` as it is now, or `None` when it is gone.
pub fn read_start(proc_root: &Path, pid: u32) -> Option<u64> {
    parse_stat_start(&fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).ok()?)
}

fn read_proc(dir: &Path, pid: u32) -> Option<ProcRec> {
    let status = fs::read_to_string(dir.join("status")).ok()?;
    let field = |k: &str| status.lines().find_map(|l| l.strip_prefix(k)).map(str::trim);
    let uid = field("Uid:")?.split_whitespace().next()?.parse().ok()?;
    let ppid = field("PPid:")?.parse().ok()?;
    let rss_kb = field("VmRSS:").and_then(|v| v.split_whitespace().next()?.parse().ok()).unwrap_or(0);
    let comm = fs::read_to_string(dir.join("comm"))
        .map(|c| c.trim_end_matches('\n').to_string())
        .unwrap_or_else(|_| field("Name:").unwrap_or("").to_string());
    let stat = fs::read_to_string(dir.join("stat")).ok()?;
    let flags = stat_fields(&stat).and_then(|mut f| f.nth(6)?.parse::<u64>().ok());
    // Without a start time a process cannot be told apart from a later one with its PID.
    let start = parse_stat_start(&stat)?;
    let cmdline: Vec<String> = fs::read(dir.join("cmdline"))
        .map(|raw| {
            raw.split(|b| *b == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect()
        })
        .unwrap_or_default();
    let kthread = pid == 2 || ppid == 2 || flags.is_some_and(|f| f & PF_KTHREAD != 0);
    Some(ProcRec { pid, ppid, uid, comm, cmdline, rss_kb, kthread, start })
}

/// Every process of a `/proc`-shaped folder that can still be read.
pub fn scan_procs(proc_root: &Path) -> Vec<ProcRec> {
    let Ok(rd) = fs::read_dir(proc_root) else { return Vec::new() };
    let mut out: Vec<ProcRec> = rd
        .flatten()
        .filter_map(|e| {
            let pid: u32 = e.file_name().to_str()?.parse().ok()?;
            read_proc(&e.path(), pid)
        })
        .collect();
    out.sort_by_key(|r| r.pid);
    out
}

/// Proportional set size (shared pages split between their users) from `smaps_rollup`.
pub fn read_pss_kb(proc_root: &Path, pid: u32) -> Option<u64> {
    let text = fs::read_to_string(proc_root.join(pid.to_string()).join("smaps_rollup")).ok()?;
    text.lines().find_map(|l| l.strip_prefix("Pss:")?.split_whitespace().next()?.parse().ok())
}

/// Verified game processes of this user's Game Mode (`<runtime>/nfua/gamemode/{sched,state}.json`,
/// `{"on": true, "game_pids": [...]}`); empty while Game Mode is off.
pub fn read_game_pids(runtime_dir: &Path) -> HashSet<u32> {
    let dir = runtime_dir.join("nfua/gamemode");
    for name in ["sched.json", "state.json"] {
        let Ok(meta) = fs::symlink_metadata(dir.join(name)) else { continue };
        if !meta.file_type().is_file() || meta.len() > 64 * 1024 {
            return HashSet::new();
        }
        let Ok(text) = fs::read_to_string(dir.join(name)) else { return HashSet::new() };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { return HashSet::new() };
        if v.get("on").and_then(serde_json::Value::as_bool) != Some(true) {
            return HashSet::new();
        }
        return v
            .get("game_pids")
            .and_then(serde_json::Value::as_array)
            .map(|a| a.iter().filter_map(|p| p.as_u64()).filter_map(|p| u32::try_from(p).ok()).filter(|p| *p > 1).collect())
            .unwrap_or_default();
    }
    HashSet::new()
}

/// The scheduler's public state (`/run/nfua-sched-pub/state`).
pub const SCHED_STATE: &str = "/run/nfua-sched-pub/state";

/// Games the scheduler has detected.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SchedGames {
    pub pids: HashSet<u32>,
    /// Process names to treat as games: only filled by a scheduler that reports games but
    /// publishes no `game_pids=` line.
    pub names: Vec<String>,
}

/// Reads the scheduler's `key=value` state: `game_pids=<pid>,<pid>` (or `none`). An older
/// scheduler has no `game_pids=` line; then the `name(pid)` entries of `names=` give the PIDs, and
/// while `games=` is above zero the names count too.
pub fn parse_sched_state(text: &str) -> SchedGames {
    let mut out = SchedGames::default();
    let mut games = 0u64;
    let mut pid_line = false;
    let mut listed: Vec<(String, Option<u32>)> = Vec::new();
    let pid_of = |s: &str| s.trim().parse::<u32>().ok().filter(|p| *p > 1);
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        let v = v.trim();
        match k.trim() {
            "games" => games = v.parse().unwrap_or(0),
            "game_pids" => {
                pid_line = true;
                out.pids.extend(v.split(',').filter_map(pid_of));
            }
            "names" if v != "none" => {
                for entry in v.split(',').map(str::trim).filter(|e| !e.is_empty()) {
                    let parsed = entry
                        .strip_suffix(')')
                        .and_then(|e| e.rsplit_once('('))
                        .map(|(name, pid)| (name.to_string(), pid_of(pid)));
                    listed.push(parsed.unwrap_or_else(|| (entry.to_string(), None)));
                }
            }
            _ => {}
        }
    }
    if !pid_line {
        out.pids.extend(listed.iter().filter_map(|(_, p)| *p));
        if games > 0 {
            out.names = listed.into_iter().map(|(n, _)| n).filter(|n| !n.is_empty()).collect();
        }
    }
    out
}

/// [`parse_sched_state`] of a file; nothing when it is missing, not a plain file or too big.
pub fn read_sched_games(path: &Path) -> SchedGames {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() && m.len() <= 64 * 1024 => {
            fs::read_to_string(path).map(|t| parse_sched_state(&t)).unwrap_or_default()
        }
        _ => SchedGames::default(),
    }
}

/// Every game process right now: Game Mode's verified PIDs, the scheduler's PIDs, and (for an
/// older scheduler) processes named like one of its games.
pub fn game_pids_now(procs: &[ProcRec], runtime_dir: &Path, sched_state: &Path) -> HashSet<u32> {
    let mut out = read_game_pids(runtime_dir);
    let sched = read_sched_games(sched_state);
    out.extend(sched.pids);
    if !sched.names.is_empty() {
        // The scheduler writes names with blanks turned into `_`.
        let safe = |c: &str| c.chars().map(|ch| if ch.is_whitespace() { '_' } else { ch }).collect::<String>();
        out.extend(procs.iter().filter(|r| sched.names.contains(&safe(&r.comm))).map(|r| r.pid));
    }
    out
}

/// One app the dialog offers to close: a process tree of the current user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// Top of the tree; also what the name and icon are taken from.
    pub root_pid: u32,
    pub name: String,
    /// The whole tree, root first.
    pub pids: Vec<u32>,
    /// Start time of each of `pids`, in the same order.
    pub starts: Vec<u64>,
    pub mem_kb: u64,
}

impl Candidate {
    /// The recorded start time of `pid`, when it is part of this app.
    pub fn start_of(&self, pid: u32) -> Option<u64> {
        self.pids.iter().position(|p| *p == pid).map(|i| self.starts[i])
    }
}

/// What the selection must leave alone.
pub struct Exclude<'a> {
    pub uid: u32,
    /// Task Manager itself (and every tree it runs inside).
    pub own_pid: u32,
    /// Game processes: a tree holding one, or running under one, is never offered.
    pub game_pids: &'a HashSet<u32>,
    /// Processes owning a normal app window. `Some` = only trees with a window count as apps.
    pub window_pids: Option<&'a HashSet<u32>>,
}

/// Protected (critical or session) by the shared list, or a kernel thread.
fn is_system(r: &ProcRec) -> bool {
    r.kthread || r.pid <= 1 || protected::classify_by_names(r.pid, &r.comm, &r.cmdline) != Protection::None
}

/// Parents of `pid`, nearest first; the guard covers a malformed (looping) table.
fn ancestors_in(by_pid: &HashMap<u32, &ProcRec>, pid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let mut at = pid;
    for _ in 0..by_pid.len() {
        match by_pid.get(&at).map(|r| r.ppid) {
            Some(p) if p > 0 && p != at => {
                out.push(p);
                at = p;
            }
            _ => break,
        }
    }
    out
}

/// `c` checked again against a fresh process table and fresh exclusions, right before acting.
/// `None` when its top process is gone or is another process now, when any part of it is
/// protected, another user's or Task Manager, or when it holds a game, runs under one, or would
/// take one (or Task Manager) with it. Parts that ended meanwhile are left out.
pub fn revalidate(c: &Candidate, procs: &[ProcRec], ex: &Exclude<'_>) -> Option<Candidate> {
    if c.pids.len() != c.starts.len() || c.pids.first() != Some(&c.root_pid) {
        return None;
    }
    let by_pid: HashMap<u32, &ProcRec> = procs.iter().map(|r| (r.pid, r)).collect();
    let mut out = Candidate { pids: Vec::new(), starts: Vec::new(), ..c.clone() };
    for (&pid, &start) in c.pids.iter().zip(&c.starts) {
        match by_pid.get(&pid) {
            Some(r) if r.start == start => {
                if r.uid != ex.uid || r.pid == ex.own_pid || is_system(r) || ex.game_pids.contains(&pid) {
                    return None;
                }
                out.pids.push(pid);
                out.starts.push(start);
            }
            // Ended (or its PID was taken again): not part of the app any more.
            _ if pid != c.root_pid => {}
            _ => return None,
        }
    }
    let mut keep_off: HashSet<u32> = ancestors_in(&by_pid, ex.own_pid).into_iter().collect();
    for g in ex.game_pids {
        keep_off.extend(ancestors_in(&by_pid, *g));
    }
    let under_game = ancestors_in(&by_pid, c.root_pid).iter().any(|a| ex.game_pids.contains(a));
    if keep_off.contains(&c.root_pid) || under_game {
        return None;
    }
    Some(out)
}

/// The `limit` app trees of `uid` that use the most memory. Memory is the sum of PSS over the
/// tree (RSS where PSS cannot be read); `pss` is only asked for the trees that can still make it.
pub fn select_candidates(
    procs: &[ProcRec],
    ex: &Exclude<'_>,
    mut pss: impl FnMut(u32) -> Option<u64>,
    limit: usize,
) -> Vec<Candidate> {
    let by_pid: HashMap<u32, &ProcRec> = procs.iter().map(|r| (r.pid, r)).collect();
    let eligible = |pid: u32| {
        by_pid.get(&pid).is_some_and(|r| r.uid == ex.uid && r.pid != ex.own_pid && !is_system(r))
    };
    // Climbs through eligible parents only; the guard covers a malformed (looping) table.
    let parent = |pid: u32| by_pid.get(&pid).map(|r| r.ppid).filter(|p| *p != pid && eligible(*p));

    // Roots: a window owner, raised through parents of the same program (helper processes of a
    // multi-process app), never into a launcher or another program.
    let mut roots: HashSet<u32> = HashSet::new();
    let starts: Vec<u32> = match ex.window_pids {
        Some(w) => w.iter().copied().filter(|p| eligible(*p)).collect(),
        None => procs.iter().map(|r| r.pid).filter(|p| eligible(*p) && parent(*p).is_none()).collect(),
    };
    for start in starts {
        let comm = &by_pid[&start].comm;
        let mut top = start;
        for _ in 0..procs.len() {
            match parent(top) {
                Some(p) if by_pid[&p].comm == *comm => top = p,
                _ => break,
            }
        }
        roots.insert(top);
    }

    // Every eligible process joins its nearest root.
    let mut trees: HashMap<u32, Vec<u32>> = HashMap::new();
    for r in procs.iter().filter(|r| eligible(r.pid)) {
        let mut at = r.pid;
        for _ in 0..procs.len() {
            if roots.contains(&at) {
                trees.entry(at).or_default().push(r.pid);
                break;
            }
            match parent(at) {
                Some(p) => at = p,
                None => break,
            }
        }
    }

    // Never a tree with a game in it, under a game, above a game (a launcher that would take the
    // game with it), or above Task Manager.
    let ancestors = |pid: u32| ancestors_in(&by_pid, pid);
    let mut keep_off: HashSet<u32> = ancestors(ex.own_pid).into_iter().collect();
    for g in ex.game_pids {
        keep_off.extend(ancestors(*g));
    }
    trees.retain(|root, pids| {
        !keep_off.contains(root)
            && !pids.iter().any(|p| ex.game_pids.contains(p))
            && !ancestors(*root).iter().any(|a| ex.game_pids.contains(a))
    });

    let rss = |pids: &[u32]| pids.iter().map(|p| by_pid[p].rss_kb).sum::<u64>();
    let mut ranked: Vec<(u32, Vec<u32>, u64)> = trees.into_iter().map(|(root, pids)| {
        let m = rss(&pids);
        (root, pids, m)
    }).collect();
    ranked.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
    // RSS counts shared pages once per process, so it only pre-selects; PSS decides.
    ranked.truncate(limit.saturating_mul(2).max(limit));
    let mut out: Vec<Candidate> = ranked
        .into_iter()
        .map(|(root, mut pids, _)| {
            pids.sort_unstable();
            pids.retain(|p| *p != root);
            pids.insert(0, root);
            let mem_kb = pids.iter().map(|p| pss(*p).unwrap_or(by_pid[p].rss_kb)).sum();
            let starts = pids.iter().map(|p| by_pid[p].start).collect();
            Candidate { root_pid: root, name: by_pid[&root].comm.clone(), pids, starts, mem_kb }
        })
        .filter(|c| c.mem_kb > 0)
        .collect();
    out.sort_by(|a, b| b.mem_kb.cmp(&a.mem_kb).then(a.root_pid.cmp(&b.root_pid)));
    out.truncate(limit);
    out
}

/// Why a polite `SIGTERM` was not sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotSent {
    /// The process has ended.
    Gone,
    /// Its PID belongs to another process now.
    Changed,
    /// The kernel has no process descriptors; a bare PID signal could hit a newcomer.
    Unsupported,
    Failed,
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// `SIGTERM` to the process `pid` that started at `start`, and to no other: a process descriptor
/// is taken first, then the start time is checked, then the signal goes through the descriptor.
/// If the PID is taken again after the check, the descriptor still names the process checked.
pub fn terminate_verified(proc_root: &Path, pid: u32, start: u64) -> Result<(), NotSent> {
    let raw_pid = libc::pid_t::try_from(pid).ok().filter(|p| *p > 1).ok_or(NotSent::Failed)?;
    // SAFETY: plain syscall without pointers.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, raw_pid, 0) };
    if fd < 0 {
        return Err(match errno() {
            libc::ENOSYS => NotSent::Unsupported,
            libc::ESRCH => NotSent::Gone,
            _ => NotSent::Failed,
        });
    }
    let fd = i32::try_from(fd).map_err(|_| NotSent::Failed)?;
    // SAFETY: `fd` is a fresh descriptor nobody else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    match read_start(proc_root, pid) {
        Some(s) if s == start => {}
        Some(_) => return Err(NotSent::Changed),
        None => return Err(NotSent::Gone),
    }
    // SAFETY: a live descriptor, a valid signal and no siginfo.
    let r = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            libc::SIGTERM,
            std::ptr::null::<libc::siginfo_t>(),
            0u32,
        )
    };
    if r == 0 {
        return Ok(());
    }
    Err(match errno() {
        libc::ENOSYS => NotSent::Unsupported,
        libc::ESRCH => NotSent::Gone,
        _ => NotSent::Failed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static N: AtomicU32 = AtomicU32::new(0);

    struct Tmp(std::path::PathBuf);
    impl Tmp {
        fn new(tag: &str) -> Self {
            let d = std::env::temp_dir().join(format!(
                "nfua-tm-trim-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            Self(d)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// The start time the fixture gives `pid`.
    fn start_of(pid: u32) -> u64 {
        u64::from(pid) * 7 + 1000
    }

    /// A `/proc/<pid>` folder: `status`, `comm`, `stat`, `cmdline`, and `smaps_rollup` with PSS.
    #[allow(clippy::too_many_arguments)]
    fn proc_dir(root: &Path, pid: u32, ppid: u32, uid: u32, comm: &str, rss: u64, pss: Option<u64>, kthread: bool) {
        let d = root.join(pid.to_string());
        fs::create_dir_all(&d).unwrap();
        let rss_line = if kthread { String::new() } else { format!("VmRSS:\t{rss} kB\n") };
        fs::write(d.join("status"), format!("Name:\t{comm}\nPPid:\t{ppid}\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n{rss_line}")).unwrap();
        fs::write(d.join("comm"), format!("{comm}\n")).unwrap();
        let flags = if kthread { PF_KTHREAD } else { 0x400000 };
        let start = start_of(pid);
        fs::write(
            d.join("stat"),
            format!("{pid} ({comm}) S {ppid} 1 1 0 -1 {flags} 0 0 0 0 1 2 0 0 20 0 1 0 {start} 1000 200 0"),
        )
        .unwrap();
        let cmd = if kthread { String::new() } else { format!("/usr/bin/{comm}\0--x\0") };
        fs::write(d.join("cmdline"), cmd).unwrap();
        if let Some(p) = pss {
            fs::write(d.join("smaps_rollup"), format!("00-ff ---p 0 00:00 0 [rollup]\nRss: {rss} kB\nPss: {p} kB\n")).unwrap();
        }
    }

    /// A session: system parts, two multi-process apps, a terminal with a program in it, a game,
    /// another user's app, and Task Manager.
    fn fixture(t: &Tmp) -> Vec<ProcRec> {
        let r = &t.0;
        proc_dir(r, 1, 0, 0, "systemd", 12000, None, false);
        proc_dir(r, 2, 0, 0, "kthreadd", 0, None, true);
        proc_dir(r, 30, 2, 0, "kworker/0:1", 0, None, true);
        proc_dir(r, 100, 1, 1000, "systemd", 9000, Some(9000), false);
        proc_dir(r, 110, 1, 1000, "nfua-sessiond", 20000, Some(20000), false);
        proc_dir(r, 120, 110, 1000, "nfua-startmenu", 30000, Some(30000), false);
        proc_dir(r, 121, 110, 1000, "nfua-wm", 25000, Some(25000), false);
        proc_dir(r, 122, 100, 1000, "pipewire", 40000, Some(40000), false);
        proc_dir(r, 123, 1, 0, "Xorg", 400000, None, false);
        // A browser: main process owns the window, renderers below a zygote.
        proc_dir(r, 200, 120, 1000, "browser", 300000, Some(200000), false);
        proc_dir(r, 201, 200, 1000, "browser", 100000, Some(60000), false);
        proc_dir(r, 202, 201, 1000, "browser", 900000, Some(700000), false);
        proc_dir(r, 203, 200, 1000, "browser", 150000, None, false);
        // An editor with a big language server child (different name, no window).
        proc_dir(r, 300, 120, 1000, "editor", 200000, Some(150000), false);
        proc_dir(r, 301, 300, 1000, "langserver", 2000000, Some(1900000), false);
        // A terminal, a shell, and a paint program started from it (own window).
        proc_dir(r, 400, 120, 1000, "terminal", 50000, Some(40000), false);
        proc_dir(r, 401, 400, 1000, "bash", 5000, Some(4000), false);
        proc_dir(r, 402, 401, 1000, "paint", 500000, Some(450000), false);
        // Steam with a running game below it.
        proc_dir(r, 500, 120, 1000, "steam", 600000, Some(500000), false);
        proc_dir(r, 501, 500, 1000, "game.exe", 4000000, Some(3900000), false);
        // Small app, and another user's big one.
        proc_dir(r, 600, 120, 1000, "notes", 30000, Some(25000), false);
        proc_dir(r, 700, 1, 1001, "bigapp", 9000000, Some(9000000), false);
        // Task Manager itself, started by the session.
        proc_dir(r, 800, 110, 1000, "nfua-taskmgr", 80000, Some(70000), false);
        // A music player.
        proc_dir(r, 900, 120, 1000, "player", 120000, Some(100000), false);
        scan_procs(r)
    }

    fn windows() -> HashSet<u32> {
        // The shell's own windows are listed too; they must be filtered by the protected list.
        [200, 300, 400, 402, 500, 501, 600, 700, 800, 900, 120].into_iter().collect()
    }

    #[test]
    fn scan_reads_the_fixture_tree() {
        let t = Tmp::new("scan");
        let procs = fixture(&t);
        assert_eq!(procs.len(), 24);
        let kw = procs.iter().find(|p| p.pid == 30).unwrap();
        assert!(kw.kthread && kw.rss_kb == 0);
        let b = procs.iter().find(|p| p.pid == 202).unwrap();
        assert_eq!((b.ppid, b.uid, b.rss_kb, b.comm.as_str()), (201, 1000, 900000, "browser"));
        assert_eq!(b.cmdline, ["/usr/bin/browser", "--x"]);
        assert_eq!(b.start, start_of(202));
        assert_eq!(read_start(&t.0, 202), Some(start_of(202)));
        assert_eq!(read_pss_kb(&t.0, 202), Some(700000));
        assert_eq!(read_pss_kb(&t.0, 203), None);
        assert!(scan_procs(&t.0.join("absent")).is_empty());
    }

    #[test]
    fn top_apps_exclude_system_self_other_users_and_games() {
        let t = Tmp::new("select");
        let procs = fixture(&t);
        let games: HashSet<u32> = [501].into_iter().collect();
        let win = windows();
        let ex = Exclude { uid: 1000, own_pid: 800, game_pids: &games, window_pids: Some(&win) };
        let got = select_candidates(&procs, &ex, |p| read_pss_kb(&t.0, p), 5);
        let names: Vec<(&str, u64)> = got.iter().map(|c| (c.name.as_str(), c.mem_kb)).collect();
        assert_eq!(
            names,
            [
                // editor + its language server, by PSS
                ("editor", 150000 + 1900000),
                // browser: PSS of three, RSS of the one without smaps_rollup
                ("browser", 200000 + 60000 + 700000 + 150000),
                // paint is its own app, not part of the terminal it was started from
                ("paint", 450000),
                ("player", 100000),
                ("terminal", 40000 + 4000),
            ]
        );
        assert_eq!(got[1].pids, [200, 201, 202, 203]);
        assert_eq!(got[1].starts, [200, 201, 202, 203].map(start_of));
        assert_eq!(got[1].start_of(202), Some(start_of(202)));
        assert_eq!(got[0].root_pid, 300);
        // The sixth is cut by the limit.
        assert!(got.iter().all(|c| c.name != "notes"));
        // Nothing protected, nothing of uid 1001, not Task Manager, not Steam or the game.
        let all: Vec<u32> = got.iter().flat_map(|c| c.pids.clone()).collect();
        for never in [1, 2, 30, 100, 110, 120, 121, 122, 123, 500, 501, 700, 800] {
            assert!(!all.contains(&never), "{never} offered");
        }
    }

    #[test]
    fn without_a_window_list_the_tops_of_user_trees_count() {
        let t = Tmp::new("nowin");
        let procs = fixture(&t);
        let games = HashSet::new();
        let ex = Exclude { uid: 1000, own_pid: 800, game_pids: &games, window_pids: None };
        let got = select_candidates(&procs, &ex, |p| read_pss_kb(&t.0, p), 3);
        let names: Vec<&str> = got.iter().map(|c| c.name.as_str()).collect();
        // No game mode: Steam with its game is the biggest; the terminal holds paint now.
        assert_eq!(names, ["steam", "editor", "browser"]);
        assert_eq!(got[0].pids, [500, 501]);
    }

    #[test]
    fn a_tree_holding_task_manager_is_never_offered() {
        let t = Tmp::new("self");
        let mut procs = fixture(&t);
        // Task Manager started from the terminal this time.
        procs.iter_mut().find(|p| p.pid == 800).unwrap().ppid = 401;
        let games = HashSet::new();
        let win = windows();
        let ex = Exclude { uid: 1000, own_pid: 800, game_pids: &games, window_pids: Some(&win) };
        let got = select_candidates(&procs, &ex, |_| None, 10);
        assert!(got.iter().all(|c| c.root_pid != 400), "{got:?}");
        assert!(got.iter().any(|c| c.root_pid == 402));
        // Ordering by RSS when no PSS can be read; ties by pid.
        assert!(got.windows(2).all(|w| w[0].mem_kb >= w[1].mem_kb));
    }

    #[test]
    fn game_mode_file_lists_only_while_on() {
        let t = Tmp::new("gm");
        let gm = t.0.join("nfua/gamemode");
        fs::create_dir_all(&gm).unwrap();
        assert!(read_game_pids(&t.0).is_empty());
        fs::write(gm.join("state.json"), r#"{"on": true, "game_pids": [1234, 1, 5678]}"#).unwrap();
        assert_eq!(read_game_pids(&t.0), [1234, 5678].into_iter().collect());
        fs::write(gm.join("sched.json"), r#"{"on": false, "game_pids": [42]}"#).unwrap();
        assert!(read_game_pids(&t.0).is_empty(), "sched.json wins");
        fs::write(gm.join("sched.json"), "garbage").unwrap();
        assert!(read_game_pids(&t.0).is_empty());
    }

    #[test]
    fn start_time_is_read_after_the_last_parenthesis() {
        // A name with spaces, `) (` and digits must not shift the fields.
        let line = "4242 (evil) (1 2 3) x) S 1 4242 4242 0 -1 4194560 10 0 0 0 5 6 0 0 20 0 3 0 987654 1000 200 0\n";
        assert_eq!(parse_stat_start(line), Some(987_654));
        assert_eq!(parse_stat_start("1 (a b) S 0 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 77"), Some(77));
        assert_eq!(parse_stat_start("1 (short) S 0 1"), None);
        assert_eq!(parse_stat_start("no parenthesis"), None);
        // The real stat of this test process.
        let own = std::process::id();
        assert!(read_start(Path::new("/proc"), own).is_some_and(|s| s > 0));
    }

    #[test]
    fn scheduler_state_is_read_with_and_without_game_pids() {
        let s = parse_sched_state("mode=esports\ngames=2\nnames=dota2(4242),my_game(77)\ngame_pids=4242,77\n");
        assert_eq!(s.pids, [4242, 77].into_iter().collect());
        assert!(s.names.is_empty(), "PIDs are given: names are not needed");
        let s = parse_sched_state("mode=balanced\ngames=0\nnames=none\ngame_pids=none\n");
        assert_eq!(s, SchedGames::default());
        // An older scheduler: PIDs come from the names, and the names count as well.
        let s = parse_sched_state("mode=esports\ngames=2\nnames=dota2(4242),odd(name)(77)\n");
        assert_eq!(s.pids, [4242, 77].into_iter().collect());
        assert_eq!(s.names, ["dota2", "odd(name)"]);
        let s = parse_sched_state("mode=balanced\ngames=0\nnames=none\n");
        assert_eq!(s, SchedGames::default());
        // Junk and PID 0/1 never count.
        let s = parse_sched_state("game_pids=0,1,x,,99999999999,55\n");
        assert_eq!(s.pids, [55].into_iter().collect());

        let t = Tmp::new("sched");
        let path = t.0.join("state");
        assert_eq!(read_sched_games(&path), SchedGames::default());
        fs::write(&path, "mode=esports\ngames=1\nnames=game.exe(501)\ngame_pids=501\n").unwrap();
        assert_eq!(read_sched_games(&path).pids, [501].into_iter().collect());
    }

    #[test]
    fn games_come_from_game_mode_and_the_scheduler() {
        let t = Tmp::new("gamesnow");
        let procs = fixture(&t);
        let rt = t.0.join("rt");
        let gm = rt.join("nfua/gamemode");
        fs::create_dir_all(&gm).unwrap();
        fs::write(gm.join("state.json"), r#"{"on": true, "game_pids": [900]}"#).unwrap();
        let state = t.0.join("state");
        fs::write(&state, "mode=esports\ngames=1\nnames=game.exe(501)\ngame_pids=501\n").unwrap();
        assert_eq!(game_pids_now(&procs, &rt, &state), [900, 501].into_iter().collect());
        // An older scheduler that names the game without its PID in a form we can read.
        fs::write(&state, "mode=esports\ngames=1\nnames=game.exe\n").unwrap();
        assert_eq!(game_pids_now(&procs, &rt, &state), [900, 501].into_iter().collect());
        // The scheduler's game is never offered, even with Game Mode off.
        fs::remove_file(gm.join("state.json")).unwrap();
        fs::write(&state, "mode=esports\ngames=1\nnames=game.exe(501)\ngame_pids=501\n").unwrap();
        let games = game_pids_now(&procs, &rt, &state);
        let ex = Exclude { uid: 1000, own_pid: 800, game_pids: &games, window_pids: None };
        let got = select_candidates(&procs, &ex, |p| read_pss_kb(&t.0, p), 10);
        assert!(got.iter().all(|c| !c.pids.contains(&500) && !c.pids.contains(&501)), "{got:?}");
    }

    #[test]
    fn confirmation_drops_apps_that_changed_since_the_list() {
        let t = Tmp::new("reval");
        let procs = fixture(&t);
        let none = HashSet::new();
        let win = windows();
        let ex = Exclude { uid: 1000, own_pid: 800, game_pids: &none, window_pids: Some(&win) };
        let got = select_candidates(&procs, &ex, |p| read_pss_kb(&t.0, p), 10);
        let browser = got.iter().find(|c| c.name == "browser").unwrap().clone();
        let player = got.iter().find(|c| c.name == "player").unwrap().clone();
        let fresh = Exclude { uid: 1000, own_pid: 800, game_pids: &none, window_pids: None };

        // Unchanged: kept as it is.
        assert_eq!(revalidate(&browser, &procs, &fresh).as_ref(), Some(&browser));

        // The top process ended and its PID went to another process.
        let mut later = procs.clone();
        later.iter_mut().find(|p| p.pid == 200).unwrap().start += 1;
        assert_eq!(revalidate(&browser, &later, &fresh), None);
        // The top process is gone.
        let later: Vec<ProcRec> = procs.iter().filter(|p| p.pid != 900).cloned().collect();
        assert_eq!(revalidate(&player, &later, &fresh), None);

        // A helper ended (its PID reused by someone else): it is left out, the rest stays.
        let mut later = procs.clone();
        later.iter_mut().find(|p| p.pid == 202).unwrap().start += 5;
        let kept = revalidate(&browser, &later, &fresh).unwrap();
        assert_eq!(kept.pids, [200, 201, 203]);
        assert_eq!(kept.starts, [200, 201, 203].map(start_of));

        // The player became a game after the list was made (Game Mode or the scheduler).
        let games: HashSet<u32> = [900].into_iter().collect();
        let gm = Exclude { uid: 1000, own_pid: 800, game_pids: &games, window_pids: None };
        assert_eq!(revalidate(&player, &procs, &gm), None);
        // A game started below the browser: closing it would take the game along.
        let mut later = procs.clone();
        later.push(ProcRec { pid: 950, ppid: 202, comm: "game".into(), start: 1, ..procs[10].clone() });
        let games: HashSet<u32> = [950].into_iter().collect();
        let gm = Exclude { uid: 1000, own_pid: 800, game_pids: &games, window_pids: None };
        assert_eq!(revalidate(&browser, &later, &gm), None);
        // A helper turned into a game itself.
        let games: HashSet<u32> = [201].into_iter().collect();
        let gm = Exclude { uid: 1000, own_pid: 800, game_pids: &games, window_pids: None };
        assert_eq!(revalidate(&browser, &procs, &gm), None);
        // Task Manager now runs under the player.
        let mut later = procs.clone();
        later.iter_mut().find(|p| p.pid == 800).unwrap().ppid = 900;
        assert_eq!(revalidate(&player, &later, &fresh), None);
        // Another user's now.
        let mut later = procs.clone();
        later.iter_mut().find(|p| p.pid == 900).unwrap().uid = 1001;
        assert_eq!(revalidate(&player, &later, &fresh), None);
        // A malformed candidate is never acted on.
        let mut bad = player.clone();
        bad.starts.clear();
        assert_eq!(revalidate(&bad, &procs, &fresh), None);
    }

    /// Our own `sleep` child: a wrong start time refuses, the right one ends it through a pidfd.
    #[test]
    fn pidfd_terminate_hits_only_the_checked_process() {
        use std::os::unix::process::ExitStatusExt;
        let Ok(mut child) = std::process::Command::new("sleep")
            .arg("30")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            eprintln!("sleep is not available; skipped");
            return;
        };
        struct Reap<'a>(&'a mut std::process::Child);
        impl Drop for Reap<'_> {
            fn drop(&mut self) {
                // Our own child, by PID.
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let pid = child.id();
        let proc_root = Path::new("/proc");
        let start = read_start(proc_root, pid).expect("child start time");
        let guard = Reap(&mut child);
        match terminate_verified(proc_root, pid, start + 1) {
            Err(NotSent::Changed) => {}
            Err(NotSent::Unsupported) => {
                eprintln!("no pidfd support in this kernel; skipped");
                return;
            }
            other => panic!("a wrong start time must refuse: {other:?}"),
        }
        assert!(guard.0.try_wait().unwrap().is_none(), "the child must still run");
        assert_eq!(terminate_verified(proc_root, pid, start), Ok(()));
        let status = guard.0.wait().unwrap();
        assert_eq!(status.signal(), Some(libc::SIGTERM));
        // Reaped now: the PID is free, nothing more is sent.
        assert!(matches!(terminate_verified(proc_root, pid, start), Err(NotSent::Gone | NotSent::Changed)));
        assert_eq!(terminate_verified(proc_root, 1, start), Err(NotSent::Failed));
        assert_eq!(terminate_verified(proc_root, 0, start), Err(NotSent::Failed));
    }

    #[test]
    fn memory_sizes_read_naturally() {
        assert_eq!(format_mem_kb(655_360, false), "640 MB");
        assert_eq!(format_mem_kb(1_572_864, false), "1.5 GB");
        assert_eq!(format_mem_kb(1_572_864, true), "1,5 ГБ");
        assert_eq!(format_mem_kb(0, true), "0 МБ");
    }
}
