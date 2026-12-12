//! `io.github.nfuaos.Memory1`: "Free RAM" in Task Manager.
//!
//! One fixed job and no arguments: write back dirty pages, drop the clean page cache and the
//! reclaimable slab objects (`drop_caches = 3`), then ask the kernel to compact free memory. It never
//! touches a process. The kernel refills the caches as files are read again, so this helps right
//! before something needs a large block of memory, not in general; the window says so.
//!
//! One reclaim runs at a time: a request while one is open (password prompt included) gets `Busy`
//! at once. A request within `COOLDOWN` after the last one finished is refused too, so a stuck
//! button cannot hammer the page cache. The game state is read first: while a game runs (the
//! scheduler's public state says `mode=esports` or lists game PIDs) clean caches are still
//! dropped, but there is no `sync` (a full write-back stalls the game's own disk reads) and no
//! compaction (page migration sends TLB shootdowns to the game's cores).

use super::{method, not_supported, Access, Info, Method, Prepared, Reply, Service};
use crate::error::{HelperError, Kind, Result};
use crate::Config;
use serde_json::{json, Value};
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use zbus::message::Body;

const RECLAIM: &str = "io.github.nfuaos.memory.reclaim";
const SERVICE_VERSION: &str = "1.0";
/// The shortest time between two reclaims.
pub const COOLDOWN: Duration = Duration::from_secs(10);

const MEMINFO: &str = "/proc/meminfo";
const DROP_CACHES: &str = "/proc/sys/vm/drop_caches";
const COMPACT_MEMORY: &str = "/proc/sys/vm/compact_memory";
/// The scheduler's world-readable state (`key=value` lines).
const SCHED_STATE: &str = "/run/nfua-sched-pub/state";
/// What the answer says when compaction was left out for a game.
pub const SKIPPED_FOR_GAME: &str =
    "Caches were dropped; write-back and memory compaction were skipped because a game is running.";

const METHODS: &[Method] = &[
    method("GetInfo", &[], &[("info", "s")]),
    method("ReclaimMemory", &[], &[("result", "s")]),
];

pub static INFO: Info = Info {
    key: "memory",
    iface: "io.github.nfuaos.Memory1",
    path: "/io/github/nfuaos/Memory1",
    state_dir: "nfua-memory",
    methods: METHODS,
    signals: &[],
    properties: &[],
};

/// `MemAvailable` in kB, the kernel's own estimate of memory that can be used without swapping.
pub fn mem_available_kb(meminfo: &str) -> Option<u64> {
    meminfo.lines().find_map(|l| {
        let rest = l.strip_prefix("MemAvailable:")?;
        let mut w = rest.split_whitespace();
        let n = w.next()?.parse().ok()?;
        matches!(w.next(), Some("kB") | None).then_some(n)
    })
}

/// True when the scheduler's state text says a game is running: `mode=esports`, a non-empty
/// `game_pids=` list, or (older schedulers without `game_pids`) `games=` above zero.
pub fn game_running(state: &str) -> bool {
    let mut esports = false;
    let mut pids = false;
    let mut games = 0u64;
    for line in state.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        let v = v.trim();
        match k.trim() {
            "mode" => esports = v == "esports",
            "games" => games = v.parse().unwrap_or(0),
            "game_pids" => pids = v.split(',').any(|p| p.trim().parse::<u32>().is_ok_and(|p| p > 0)),
            _ => {}
        }
    }
    esports || pids || games > 0
}

/// What one reclaim did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reclaimed {
    pub before_kb: u64,
    pub after_kb: u64,
    pub freed_kb: u64,
    pub compacted: bool,
    /// Compaction was left out because a game is running.
    pub compact_skipped: bool,
}

impl Reclaimed {
    fn json(&self) -> Value {
        let mut v = json!({
            "before_kb": self.before_kb, "after_kb": self.after_kb,
            "freed_kb": self.freed_kb, "compacted": self.compacted,
            "compact_skipped": self.compact_skipped,
        });
        if self.compact_skipped {
            v["status"] = json!(SKIPPED_FOR_GAME);
        }
        v
    }
}

/// Holds the one reclaim slot; gives it back when dropped, whatever happened.
struct Claim(Arc<Memory>);

impl Drop for Claim {
    fn drop(&mut self) {
        self.0.in_flight.store(false, Ordering::Release);
    }
}

type SyncFn = Box<dyn Fn() + Send + Sync>;

pub struct Memory {
    cfg: Config,
    /// Writes dirty pages back first, so dropping the cache drops as much as it can.
    sync: SyncFn,
    cooldown: Duration,
    /// When the last reclaim finished.
    last: Mutex<Option<Instant>>,
    /// A reclaim is open (from before the password prompt until it finished).
    in_flight: AtomicBool,
    /// The missing or refused `compact_memory` is reported once per process, not on every click.
    compact_noted: AtomicBool,
}

impl Memory {
    pub fn new(cfg: Config) -> Self {
        // SAFETY: `sync` has no preconditions and cannot fail.
        Self::with_hooks(cfg, Box::new(|| unsafe { libc::sync() }), COOLDOWN)
    }

    /// The same service with a stand-in for `sync()` and its own cooldown (tests).
    pub fn with_hooks(cfg: Config, sync: SyncFn, cooldown: Duration) -> Self {
        Self {
            cfg,
            sync,
            cooldown,
            last: Mutex::new(None),
            in_flight: AtomicBool::new(false),
            compact_noted: AtomicBool::new(false),
        }
    }

    fn available(&self) -> Result<u64> {
        let path = self.cfg.path(MEMINFO);
        let text = std::fs::read_to_string(&path)
            .map_err(|e| HelperError::failed(format!("{MEMINFO} cannot be read: {e}")))?;
        mem_available_kb(&text).ok_or_else(|| HelperError::failed(format!("{MEMINFO} has no MemAvailable line")))
    }

    /// Seconds still to wait, or `None` when a reclaim may run now.
    fn wait_left(&self, last: Option<Instant>) -> Option<u64> {
        let since = last?.elapsed();
        (since < self.cooldown).then(|| (self.cooldown - since).as_secs_f64().ceil().max(1.0) as u64)
    }

    /// The one reclaim slot, or `None` while another request holds it. Never waits.
    fn try_claim(self: &Arc<Self>) -> Option<Claim> {
        self.in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Claim(self.clone()))
    }

    /// Task Manager tells this apart from the cooldown `Busy` by the start of the message.
    fn running() -> HelperError {
        HelperError::new(Kind::Busy, "Memory is being freed right now. Nothing else was started.")
    }

    fn game_now(&self) -> bool {
        std::fs::read_to_string(self.cfg.path(SCHED_STATE)).is_ok_and(|s| game_running(&s))
    }

    fn too_soon(secs: u64) -> HelperError {
        HelperError::new(
            Kind::Busy,
            format!("Memory was freed a moment ago; try again in {secs} s. Nothing was changed."),
        )
    }

    /// An existing kernel file, written once: never created, never through a link.
    fn write_knob(path: &Path, value: &[u8]) -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        f.write_all(value)
    }

    fn last(&self) -> Option<Instant> {
        *self.last.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs only while the caller holds the reclaim slot.
    fn reclaim(&self, caller_uid: u32) -> Result<Reclaimed> {
        if let Some(secs) = self.wait_left(self.last()) {
            return Err(Self::too_soon(secs));
        }
        let before_kb = self.available()?;
        // The page cache is touched from here on: a retry must wait, whatever happens next,
        // counted from the moment this one is over.
        let result = self.drop_and_compact(before_kb, caller_uid);
        *self.last.lock().unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
        result
    }

    fn drop_and_compact(&self, before_kb: u64, caller_uid: u32) -> Result<Reclaimed> {
        // Decided before anything heavy runs: a game must not sit through the write-back.
        let compact_skipped = self.game_now();
        if !compact_skipped {
            (self.sync)();
        }
        Self::write_knob(&self.cfg.path(DROP_CACHES), b"3")
            .map_err(|e| HelperError::failed(format!("{DROP_CACHES} cannot be written: {e}")))?;
        let compacted = if compact_skipped {
            false
        } else {
            self.compact()
        };
        let after_kb = self.available()?;
        let done = Reclaimed {
            before_kb,
            after_kb,
            freed_kb: after_kb.saturating_sub(before_kb),
            compacted,
            compact_skipped,
        };
        eprintln!(
            "nfua-helperd: memory: caches dropped for uid {caller_uid}: available {} -> {} kB (+{} kB){}",
            done.before_kb,
            done.after_kb,
            done.freed_kb,
            if compacted {
                ", compacted"
            } else if compact_skipped {
                ", no write-back, not compacted (a game is running)"
            } else {
                ""
            }
        );
        Ok(done)
    }

    /// Asks the kernel to compact free memory; `false` when it cannot.
    fn compact(&self) -> bool {
        match Self::write_knob(&self.cfg.path(COMPACT_MEMORY), b"1") {
            Ok(()) => true,
            Err(e) => {
                let tolerated = matches!(e.raw_os_error(), Some(libc::ENOENT | libc::EINVAL));
                if !tolerated {
                    eprintln!("nfua-helperd: memory: {COMPACT_MEMORY} cannot be written: {e}");
                } else if !self.compact_noted.swap(true, Ordering::Relaxed) {
                    eprintln!("nfua-helperd: memory: this kernel cannot compact memory on request ({e}); caches are still dropped");
                }
                false
            }
        }
    }
}

impl Service for Memory {
    fn info(&self) -> &'static Info {
        &INFO
    }

    /// Answers `Busy` instead of waiting for the reclaim that is open.
    fn locks_itself(&self) -> bool {
        true
    }

    fn prepare(self: Arc<Self>, method: &str, _body: &Body) -> Result<Prepared> {
        match method {
            "GetInfo" => Ok(Prepared::new(Access::Open, json!({}), move |_| {
                let available = self.available().ok();
                Ok(Reply::Text(
                    json!({
                        "version": SERVICE_VERSION, "available_kb": available,
                        "cooldown_secs": self.cooldown.as_secs(),
                    })
                    .to_string(),
                ))
            })),
            "ReclaimMemory" => {
                // Both refusals come before the password prompt. The slot is held from here until
                // the request ends: refused, failed or done (the claim lives in the job).
                let claim = self.try_claim().ok_or_else(Self::running)?;
                if let Some(secs) = self.wait_left(self.last()) {
                    return Err(Self::too_soon(secs));
                }
                Ok(Prepared::new(Access::Change(RECLAIM), json!({}), move |caller| {
                    let _claim = claim;
                    self.reclaim(caller.uid).map(|r| Reply::Text(r.json().to_string()))
                }))
            }
            _ => Err(not_supported(method)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::polkit::{AutomationGate, Verdict};
    use crate::testing::{refusals, temp_root, Bench, OpenGate, TempRoot};

    const BEFORE: &str = "MemTotal:       65000000 kB\nMemFree:         1000000 kB\nMemAvailable:   20000000 kB\nCached:         18000000 kB\n";
    const AFTER: &str = "MemTotal:       65000000 kB\nMemFree:        19000000 kB\nMemAvailable:   20655360 kB\nCached:          1000000 kB\n";

    /// A fake `/proc` with the kernel files the job writes, empty, as procfs shows them.
    fn fake_proc(tag: &str) -> TempRoot {
        let r = temp_root(tag);
        r.write(MEMINFO, BEFORE);
        r.write(DROP_CACHES, "");
        r.write(COMPACT_MEMORY, "");
        r
    }

    /// Every call of the stand-in for `sync()`, with what `drop_caches` held at that moment.
    type Synced = Arc<Mutex<Vec<String>>>;

    /// The stand-in for `sync()` records its calls and makes the fake kernel free the caches.
    fn service(r: &TempRoot, cooldown: Duration) -> (Arc<Memory>, Synced) {
        let synced: Synced = Arc::default();
        let (seen, meminfo, drop) = (synced.clone(), r.path(MEMINFO), r.path(DROP_CACHES));
        let sync: SyncFn = Box::new(move || {
            seen.lock().unwrap().push(std::fs::read_to_string(&drop).unwrap_or_else(|_| "absent".into()));
            std::fs::write(&meminfo, AFTER).unwrap();
        });
        (Arc::new(Memory::with_hooks(r.config(), sync, cooldown)), synced)
    }

    #[test]
    fn mem_available_is_read_in_kilobytes() {
        assert_eq!(mem_available_kb(BEFORE), Some(20_000_000));
        assert_eq!(mem_available_kb("MemAvailable: 12"), Some(12));
        assert_eq!(mem_available_kb("MemFree: 5 kB\n"), None);
        assert_eq!(mem_available_kb("MemAvailable: lots kB\n"), None);
        assert_eq!(mem_available_kb("MemAvailable: 5 MB\n"), None);
    }

    #[test]
    fn reclaim_syncs_drops_compacts_and_measures() {
        let r = fake_proc("mem-ok");
        let (svc, synced) = service(&r, Duration::ZERO);
        let b = Bench::new(&r.config(), svc);
        let v = b.json("ReclaimMemory", &());
        assert_eq!(
            v,
            json!({"before_kb": 20_000_000, "after_kb": 20_655_360, "freed_kb": 655_360, "compacted": true, "compact_skipped": false})
        );
        // `sync` ran once, before the caches were dropped.
        assert_eq!(*synced.lock().unwrap(), [""]);
        // Exactly the bytes the kernel expects, written once each.
        assert_eq!(std::fs::read(r.path(DROP_CACHES)).unwrap(), b"3");
        assert_eq!(std::fs::read(r.path(COMPACT_MEMORY)).unwrap(), b"1");
        assert_eq!(*b.auth.asked.lock().unwrap(), [(RECLAIM.to_string(), true)]);
        // The change is in the audit log.
        let log = r.read("/var/lib/nfua-memory/changes.log");
        assert!(log.contains("\"event\":\"begin\"") && log.contains("\"event\":\"done\""), "{log}");
        assert!(log.contains(RECLAIM));
    }

    #[test]
    fn less_available_afterwards_frees_nothing() {
        let r = fake_proc("mem-less");
        let meminfo = r.path(MEMINFO);
        let sync: SyncFn = Box::new(move || std::fs::write(&meminfo, "MemAvailable: 19999000 kB\n").unwrap());
        let b = Bench::new(&r.config(), Arc::new(Memory::with_hooks(r.config(), sync, Duration::ZERO)));
        let v = b.json("ReclaimMemory", &());
        assert_eq!((&v["before_kb"], &v["after_kb"], &v["freed_kb"]), (&json!(20_000_000), &json!(19_999_000), &json!(0)));
    }

    #[test]
    fn a_kernel_without_compaction_still_drops_caches() {
        let r = fake_proc("mem-nocompact");
        std::fs::remove_file(r.path(COMPACT_MEMORY)).unwrap();
        let (svc, _) = service(&r, Duration::ZERO);
        let b = Bench::new(&r.config(), svc.clone());
        let v = b.json("ReclaimMemory", &());
        assert_eq!((&v["compacted"], &v["freed_kb"]), (&json!(false), &json!(655_360)));
        assert_eq!(r.read(DROP_CACHES), "3");
        // Never created.
        assert!(!r.path(COMPACT_MEMORY).exists());
        assert!(svc.compact_noted.load(Ordering::Relaxed));
        assert_eq!(b.json("ReclaimMemory", &())["compacted"], false);
    }

    #[test]
    fn missing_kernel_files_fail_without_creating_them() {
        let r = temp_root("mem-missing");
        let (svc, synced) = service(&r, Duration::ZERO);
        let b = Bench::new(&r.config(), svc);
        // No meminfo: nothing is touched, not even sync.
        assert_eq!(b.error("ReclaimMemory", &()), "Failed");
        assert_eq!(synced.lock().unwrap().len(), 0);
        r.write(MEMINFO, BEFORE);
        assert_eq!(b.error("ReclaimMemory", &()), "Failed");
        assert!(!r.path(DROP_CACHES).exists() && !r.path(COMPACT_MEMORY).exists());
        // A link in place of the kernel file is not followed.
        r.write("/victim", "keep");
        r.link(DROP_CACHES, r.path("/victim").to_str().unwrap());
        assert_eq!(b.error("ReclaimMemory", &()), "Failed");
        assert_eq!(r.read("/victim"), "keep");
    }

    #[test]
    fn a_second_reclaim_within_the_cooldown_is_refused() {
        let r = fake_proc("mem-cool");
        let (svc, synced) = service(&r, COOLDOWN);
        let b = Bench::new(&r.config(), svc);
        b.json("ReclaimMemory", &());
        std::fs::write(r.path(DROP_CACHES), "").unwrap();
        let e = b.call("ReclaimMemory", &()).unwrap_err();
        assert!(e.name().ends_with("Memory1.Error.Busy"), "{}", e.name());
        assert!(e.message().contains("try again in 10 s"), "{}", e.message());
        // Refused before polkit was asked, and nothing was written.
        assert_eq!(b.auth.asked.lock().unwrap().len(), 1);
        assert_eq!((synced.lock().unwrap().len(), r.read(DROP_CACHES)), (1, String::new()));
    }

    #[test]
    fn refused_callers_change_nothing() {
        for (answer, gate, kind) in refusals() {
            let r = fake_proc("mem-deny");
            let (svc, synced) = service(&r, COOLDOWN);
            let b = Bench::with(&r.config(), svc.clone(), answer, gate);
            assert_eq!(b.error("ReclaimMemory", &()), kind);
            assert_eq!(synced.lock().unwrap().len(), 0, "{kind}");
            assert_eq!((r.read(DROP_CACHES), r.read(COMPACT_MEMORY)), (String::new(), String::new()), "{kind}");
            // A refusal does not start the cooldown and gives the slot back.
            assert!(svc.last.lock().unwrap().is_none(), "{kind}");
            assert!(!svc.in_flight.load(Ordering::Acquire), "{kind}");
        }
    }

    #[test]
    fn the_real_gate_refuses_an_automation_session() {
        let r = fake_proc("mem-gate");
        // The test authority reports pid 50 as the caller; its parent is pid 1.
        r.write("/proc/50/stat", "50 (caller) S 1 50 50 0");
        for (env, want) in [("HOME=/home/u\0NFUA_AUTOMATION=1\0", Some("AutomationSession")), ("HOME=/home/u\0", None)] {
            r.write("/proc/50/environ", env);
            let (svc, synced) = service(&r, Duration::ZERO);
            let gate = Arc::new(AutomationGate::new(&r.config()));
            let b = Bench::with(&r.config(), svc, Ok(Verdict::Authorized), gate);
            match want {
                Some(kind) => {
                    assert_eq!(b.error("ReclaimMemory", &()), kind);
                    assert_eq!(synced.lock().unwrap().len(), 0);
                    assert!(b.auth.asked.lock().unwrap().is_empty());
                }
                None => assert_eq!(b.json("ReclaimMemory", &())["freed_kb"], 655_360),
            }
        }
    }

    #[test]
    fn the_scheduler_state_tells_whether_a_game_runs() {
        assert!(!game_running(""));
        assert!(!game_running("mode=balanced\ngames=0\nnames=none\n"));
        assert!(!game_running("mode=balanced\ngames=0\nnames=none\ngame_pids=none\n"));
        assert!(game_running("mode=esports\ngames=0\nnames=none\ngame_pids=none\n"));
        assert!(game_running("mode=balanced\ngames=1\nnames=game(4242)\ngame_pids=4242\n"));
        assert!(game_running("mode=creator\ngame_pids=4242,77\n"));
        // An older scheduler without game_pids: the count decides.
        assert!(game_running("mode=balanced\ngames=2\nnames=a(1),b(2)\n"));
        assert!(!game_running("mode=balanced\ngame_pids=0,x,\n"));
    }

    #[test]
    fn compaction_is_skipped_while_a_game_runs() {
        for (state, skipped) in [
            ("mode=esports\ngames=0\nnames=none\ngame_pids=none\n", true),
            ("mode=balanced\ngames=1\nnames=game(4242)\ngame_pids=4242\n", true),
            ("mode=balanced\ngames=0\nnames=none\ngame_pids=none\n", false),
        ] {
            let r = fake_proc("mem-game");
            r.write(SCHED_STATE, state);
            let (svc, synced) = service(&r, Duration::ZERO);
            let b = Bench::new(&r.config(), svc);
            let v = b.json("ReclaimMemory", &());
            // The game state is checked before `sync`: no write-back while a game runs.
            assert_eq!(synced.lock().unwrap().len(), usize::from(!skipped), "{state}");
            // Caches are dropped either way.
            assert_eq!(r.read(DROP_CACHES), "3", "{state}");
            // (The stand-in `sync` is what frees memory in the fake kernel.)
            assert_eq!(v["freed_kb"], if skipped { 0 } else { 655_360 }, "{state}");
            assert_eq!((&v["compacted"], &v["compact_skipped"]), (&json!(!skipped), &json!(skipped)), "{state}");
            if skipped {
                assert_eq!(r.read(COMPACT_MEMORY), "", "{state}");
                assert_eq!(v["status"], SKIPPED_FOR_GAME);
            } else {
                assert_eq!(r.read(COMPACT_MEMORY), "1", "{state}");
                assert!(v.get("status").is_none());
            }
        }
    }

    #[test]
    fn a_second_request_while_one_runs_is_busy_at_once() {
        let r = fake_proc("mem-busy");
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let go_rx = Mutex::new(go_rx);
        let meminfo = r.path(MEMINFO);
        let sync: SyncFn = Box::new(move || {
            // Parks the first request until it is let go; later ones find the line closed.
            let _ = entered_tx.send(());
            let _ = go_rx.lock().unwrap().recv();
            std::fs::write(&meminfo, AFTER).unwrap();
        });
        let svc = Arc::new(Memory::with_hooks(r.config(), sync, Duration::ZERO));
        let b = Bench::new(&r.config(), svc.clone());
        /// Lets the first request go on however this scope ends, so a failed check cannot hang.
        struct Release(std::sync::mpsc::Sender<()>);
        impl Drop for Release {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }
        std::thread::scope(|s| {
            let release = Release(go_tx);
            let first = s.spawn(|| b.json("ReclaimMemory", &()));
            // The first request is inside sync() now.
            entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            let t = Instant::now();
            let e = b.call_as(":1.9", "ReclaimMemory", &()).unwrap_err();
            assert!(t.elapsed() < Duration::from_secs(1), "the second request waited");
            assert!(e.name().ends_with("Memory1.Error.Busy"), "{}", e.name());
            assert!(e.message().contains("right now"), "{}", e.message());
            // Polkit was asked once: for the first request only.
            assert_eq!(b.auth.asked.lock().unwrap().len(), 1);
            drop(release);
            assert_eq!(first.join().unwrap()["freed_kb"], 655_360);
        });
        // The slot is free again.
        assert!(!svc.in_flight.load(Ordering::Acquire));
        assert_eq!(b.json("ReclaimMemory", &())["compacted"], true);
    }

    #[test]
    fn the_slot_is_given_back_when_the_job_fails() {
        let r = temp_root("mem-fail-slot");
        let (svc, _) = service(&r, Duration::ZERO);
        let b = Bench::new(&r.config(), svc.clone());
        assert_eq!(b.error("ReclaimMemory", &()), "Failed");
        assert!(!svc.in_flight.load(Ordering::Acquire));
        // A held slot answers Busy; dropping it frees the slot.
        let held = svc.try_claim().unwrap();
        assert_eq!(b.error("ReclaimMemory", &()), "Busy");
        drop(held);
        assert_eq!(b.error("ReclaimMemory", &()), "Failed");
    }

    #[test]
    fn the_cooldown_counts_from_the_end_of_a_slow_reclaim() {
        let r = fake_proc("mem-slow");
        let ended: Arc<Mutex<Option<Instant>>> = Arc::default();
        let (meminfo, mark) = (r.path(MEMINFO), ended.clone());
        // The job takes longer than the cooldown.
        let sync: SyncFn = Box::new(move || {
            std::thread::sleep(Duration::from_millis(600));
            std::fs::write(&meminfo, AFTER).unwrap();
            *mark.lock().unwrap() = Some(Instant::now());
        });
        let svc = Arc::new(Memory::with_hooks(r.config(), sync, Duration::from_millis(400)));
        let b = Bench::new(&r.config(), svc.clone());
        b.json("ReclaimMemory", &());
        let last = svc.last().unwrap();
        assert!(last >= ended.lock().unwrap().unwrap(), "the cooldown started before the job ended");
        // Right after a job that outlasted the cooldown, the next one is still refused.
        let e = b.call("ReclaimMemory", &()).unwrap_err();
        assert!(e.name().ends_with("Memory1.Error.Busy"), "{}", e.name());
        assert!(e.message().contains("try again"), "{}", e.message());
        std::thread::sleep(Duration::from_millis(450));
        assert_eq!(b.json("ReclaimMemory", &())["freed_kb"], 0);
    }

    #[test]
    fn the_shipped_files_match_the_service() {
        let policy = include_str!("../../data/memory/io.github.nfuaos.memory.policy");
        assert!(policy.contains(&format!("<action id=\"{RECLAIM}\">")));
        assert!(policy.contains("<allow_active>auth_admin_keep</allow_active>"));
        let activation = include_str!("../../data/memory/io.github.nfuaos.Memory1.service");
        assert!(activation.contains(&format!("Name={}\n", INFO.iface)));
        assert!(activation.contains(&format!("--service {}\n", INFO.key)));
        let bus = include_str!("../../data/memory/io.github.nfuaos.Memory1.conf");
        assert!(bus.contains(&format!("send_interface=\"{}\"", INFO.iface)));
    }

    #[test]
    fn info_is_open_and_changes_nothing() {
        let r = fake_proc("mem-info");
        let (svc, synced) = service(&r, COOLDOWN);
        let b = Bench::with(&r.config(), svc, Ok(Verdict::Denied), Arc::new(OpenGate));
        let v = b.json("GetInfo", &());
        assert_eq!((&v["available_kb"], &v["cooldown_secs"]), (&json!(20_000_000), &json!(10)));
        assert!(b.auth.asked.lock().unwrap().is_empty());
        assert_eq!(synced.lock().unwrap().len(), 0);
        assert_eq!(b.error("Nothing", &()), "UnknownMethod");
    }
}
