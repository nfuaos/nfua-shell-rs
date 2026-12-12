//! NFUA Smart Core & CCD Dispatcher.
//!
//! Places game processes on the best CPU core group (the first CCD, the large-L3
//! CCD on asymmetric chips, or performance cores on hybrid CPUs), evicts background
//! clutter to the other group while a game runs, spills the game onto all cores under
//! sustained saturation, and restores everything when the game exits.

pub mod affinity;
pub mod classifier;
pub mod config;
pub mod engine;
pub mod monitor;
pub mod topology;

use std::env;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use affinity::AffinityBackend;
use classifier::{classify, Classified, Context, FullscreenProbe, Scanner};
use config::Config;
use engine::{read_cpu_sample, Engine};
use topology::{SysRoots, Topology};

/// Seconds since the Unix epoch.
pub fn now_secs() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// Why changes are (not) applied for real.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    Live,
    DryRun(&'static str),
}

/// Decide whether this run may change real processes.
/// `--dry-run`, `NFUA_DISPATCHER_DRY_RUN=1`, or an automated agent session without
/// `--force` all keep the dispatcher read-only.
pub fn gate(dry_flag: bool, force: bool) -> Gate {
    gate_with(dry_flag, force, env::var("NFUA_DISPATCHER_DRY_RUN").ok().as_deref(), nfua_common_rs::paths::in_automation())
}

pub fn gate_with(dry_flag: bool, force: bool, env_dry: Option<&str>, automation: bool) -> Gate {
    if dry_flag {
        return Gate::DryRun("--dry-run");
    }
    if matches!(env_dry, Some(v) if !v.is_empty() && v != "0") {
        return Gate::DryRun("NFUA_DISPATCHER_DRY_RUN");
    }
    if automation && !force {
        return Gate::DryRun("automated session (pass --force to apply)");
    }
    Gate::Live
}

// ------------------------------------------------------------------ signals

static STOP: AtomicBool = AtomicBool::new(false);
static RELOAD: AtomicBool = AtomicBool::new(false);

extern "C" fn on_stop(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}
extern "C" fn on_hup(_: libc::c_int) {
    RELOAD.store(true, Ordering::SeqCst);
}

/// SIGINT / SIGTERM → stop flag, SIGHUP → reload flag.
pub fn install_signal_handlers() {
    // SAFETY: the handlers only store to atomics (async-signal-safe).
    unsafe {
        libc::signal(libc::SIGINT, on_stop as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_stop as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, on_hup as *const () as libc::sighandler_t);
    }
}

pub fn stop_requested() -> bool {
    STOP.load(Ordering::SeqCst)
}

pub fn take_reload() -> bool {
    RELOAD.swap(false, Ordering::SeqCst)
}

/// Sleep up to `ms`, waking early when a stop is requested.
pub fn sleep_interruptible(ms: u64) {
    let mut left = ms;
    while left > 0 && !stop_requested() {
        let step = left.min(50);
        std::thread::sleep(std::time::Duration::from_millis(step));
        left -= step;
    }
}

// ------------------------------------------------------------------ runner

/// Scanner + classifier + engine glue for one live system.
pub struct Runner<B: AffinityBackend> {
    pub engine: Engine<B>,
    pub scanner: Scanner,
    pub probe: FullscreenProbe,
    pub ctx: Context,
    pub roots: SysRoots,
    pub last: Vec<Classified>,
    pub use_x11: bool,
}

impl<B: AffinityBackend> Runner<B> {
    pub fn new(roots: SysRoots, topo: Topology, cfg: Config, backend: B, profiles: config::Profiles) -> Self {
        let ctx = Context {
            my_uid: nfua_common_rs::paths::effective_uid(),
            self_pid: std::process::id(),
            fullscreen_pid: None,
            simulate: None,
        };
        Runner {
            engine: Engine::new(topo, cfg, backend, profiles),
            scanner: Scanner::new(roots.proc_.clone()),
            probe: FullscreenProbe::new(),
            ctx,
            roots,
            last: Vec::new(),
            use_x11: true,
        }
    }

    /// Take a CPU sample now so the first tick has a load delta.
    pub fn prime(&mut self) {
        let classified = self.classify_now();
        let s = read_cpu_sample(&self.roots.proc_);
        self.engine.observe(&classified, s, now_secs());
    }

    pub fn classify_now(&mut self) -> Vec<Classified> {
        let procs = self.scanner.scan();
        self.ctx.fullscreen_pid = if self.use_x11 && self.engine.cfg.fullscreen_detect {
            self.probe.fullscreen_pid()
        } else {
            None
        };
        classify(&procs, &self.engine.cfg, &self.ctx, &mut self.scanner)
    }

    pub fn tick(&mut self) {
        let classified = self.classify_now();
        let sample = read_cpu_sample(&self.roots.proc_);
        self.engine.tick(&classified, sample, now_secs());
        self.last = classified;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_rules() {
        assert_eq!(gate_with(true, true, None, false), Gate::DryRun("--dry-run"));
        assert!(matches!(gate_with(false, true, Some("1"), false), Gate::DryRun(_)));
        assert_eq!(gate_with(false, false, Some("0"), false), Gate::Live);
        assert!(matches!(gate_with(false, false, None, true), Gate::DryRun(_)));
        assert_eq!(gate_with(false, true, None, true), Gate::Live);
    }
}
