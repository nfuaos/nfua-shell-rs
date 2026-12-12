//! `nfua-snapshot`: the snapshot jobs around package changes and starts.
//!
//! ```text
//! apt-pre        DPkg::Pre-Invoke        instant read-only snapshot of @ (btrfs); nothing on ext4
//! apt-plan       DPkg::Pre-Install-Pkgs  v3 list on stdin: labels the open run (btrfs) / makes the copy
//!                                        point exactly as `nfua-helperd --restore-apt-hook` (ext4)
//! apt-post       DPkg::Post-Invoke       closes the run (result + what changed), boot entries, prune
//! dpkg-pre       dpkg pre-invoke         a direct `dpkg -i`; nothing inside apt
//! dpkg-post      dpkg post-invoke        closes that run (result + what changed); nothing inside apt
//! boot-entries   [--init] [--check]      rewrite the GRUB snapshot entries / ESP block
//! boot-good      nfua-snapshot-good      bless this start (failed-start counter back to 0)
//! boot-sync      nfua-snapshot-sync      close stale runs, rebuild the index, refresh the entries
//! initrd-overlay / initrd-fallback --rootmnt DIR   trial start from the initramfs
//! list [--json]
//! ```
//!
//! One snapshot per package run: the run is keyed by the pid and start time of the package manager
//! process (apt runs dpkg several times; only the first makes the snapshot). A new run always gets its
//! own snapshot, so the newest one is the system as it was right before that run. A program started
//! from an automation session (marker anywhere in the parent chain) never makes a snapshot or changes
//! the boot state.

use crate::bootmenu;
use crate::points::{self, JobLock, Kind, Points};
use crate::polkit::{AutomationGate, Caller, Gate};
use crate::restore_modes::{self, parse_hook_input, Job, Log, HOOK_INPUT_MAX};
use crate::runner::{Runner, Tool};
use crate::{store, Config};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Exit code that stops apt (only with `strict_apt`, in a trial, or when a removal would break the
/// kernel invariants).
pub const STOP_APT: i32 = 100;
/// The one kernel ABI a typed Full Control request may remove (set by Install1 for the package run;
/// a user at a terminal may set it too, knowingly). Never the running kernel.
pub const KERNEL_OVERRIDE_ENV: &str = "NFUA_KERNEL_OVERRIDE";
const STALE_SECS: f64 = 6.0 * 3600.0;
/// Written by `nfua-dm` while its login screen is up (see [`Snap::nfua_greeter_up`]).
pub const NFUA_DM_GREETER_READY: &str = "/run/nfua-dm/greeter-ready";
const PACKAGE_MANAGERS: &[&str] = &["apt", "apt-get", "aptitude", "nfua-helperd", "unattended-upgr", "packagekitd"];

/// Everything a job needs; the tests give stand-ins for all of it.
pub struct Snap {
    pub cfg: Config,
    pub runner: Arc<dyn Runner>,
    pub disk: points::Disk,
    pub env: Vec<(String, String)>,
    pub euid: u32,
    /// The hook's own process (the start of the parent chain that is checked).
    pub pid: u32,
    pub log: Log,
    /// Test stand-in for the btrfs operations.
    pub subvols: Option<Arc<dyn points::SubvolOps>>,
}

/// What the start-health check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Health {
    /// A graphical session (X11 or Wayland) or the login screen is up; the display manager is fine.
    Good,
    /// Not (yet) a working start.
    NotYet(String),
    /// A query failed: neither good nor bad; asked again later.
    Unknown(String),
}

/// The package run a hook belongs to: the package manager process and its start time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxKey {
    pub pid: u32,
    pub start: u64,
}

impl TxKey {
    pub fn name(&self) -> String {
        format!("apt-{}-{}", self.pid, self.start)
    }
}

impl Snap {
    /// The real system (root's jobs started by systemd units).
    pub fn system(cfg: &Config) -> Self {
        Snap {
            disk: points::real_disk(cfg),
            cfg: cfg.clone(),
            runner: Arc::new(crate::runner::SystemRunner),
            env: std::env::vars().collect(),
            // SAFETY: `geteuid` has no preconditions.
            euid: unsafe { libc::geteuid() },
            pid: std::process::id(),
            log: Arc::new(|t: &str| println!("{t}")),
            subvols: None,
        }
    }

    fn say(&self, t: &str) {
        (self.log)(t);
    }

    fn env(&self, key: &str) -> Option<&str> {
        self.env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    pub fn points(&self) -> Points {
        let p = Points::new(&self.cfg, self.runner.clone(), self.disk.clone());
        match &self.subvols {
            Some(s) => p.with_subvols(s.clone()),
            None => p,
        }
    }

    fn job(&self) -> Job {
        Job {
            cfg: self.cfg.clone(),
            runner: self.runner.clone(),
            disk: self.disk.clone(),
            env: self.env.clone(),
            euid: self.euid,
            log: self.log.clone(),
        }
    }

    /// The writing guard: the real system only as root and never from an automation session. The
    /// session check walks the whole parent chain (`apt` -> `sudo` -> shell -> ...), because `sudo`
    /// drops the markers from the hook's own environment.
    pub fn guard(&self) -> Result<(), String> {
        self.job().guard(true)?;
        let gate = AutomationGate::new(&self.cfg);
        let caller = Caller { uid: self.euid, pid: self.pid, sender: String::new() };
        gate.check(&caller).map_err(|e| format!("refused: {}", e.message))
    }

    fn proc_stat(&self, pid: u32) -> Option<(String, u32, u64)> {
        let stat = fs::read_to_string(self.cfg.path(&format!("/proc/{pid}/stat"))).ok()?;
        let open = stat.find('(')?;
        let close = stat.rfind(')')?;
        let comm = stat.get(open + 1..close)?.to_string();
        let rest: Vec<&str> = stat.get(close + 1..)?.split_whitespace().collect();
        // Fields after the name: state(3) ppid(4) ... starttime(22).
        let ppid = rest.get(1)?.parse().ok()?;
        let start = rest.get(19)?.parse().ok()?;
        Some((comm, ppid, start))
    }

    /// The package run above this hook: the nearest package manager (apt, ...); a dpkg started on its
    /// own (`dpkg -i`) when there is none, so its pre- and post-invoke hooks share one run; else the
    /// hook's parent.
    pub fn tx_key(&self) -> Option<TxKey> {
        let (_, parent, _) = self.proc_stat(self.pid)?;
        let mut pid = parent;
        let mut dpkg = None;
        for _ in 0..16 {
            if pid <= 1 {
                break;
            }
            let Some((comm, ppid, start)) = self.proc_stat(pid) else { break };
            if PACKAGE_MANAGERS.contains(&comm.as_str()) {
                return Some(TxKey { pid, start });
            }
            if comm == "dpkg" && dpkg.is_none() {
                dpkg = Some(TxKey { pid, start });
            }
            pid = ppid;
        }
        if dpkg.is_some() {
            return dpkg;
        }
        let (_, _, start) = self.proc_stat(parent)?;
        Some(TxKey { pid: parent, start })
    }

    fn tx_dir(&self, p: &Points) -> Option<PathBuf> {
        Some(p.store().ok()?.join(".nfua/tx"))
    }

    /// Whether the package manager of a recorded run is gone (or the run is older than 6 hours).
    fn stale(&self, tx: &Value) -> bool {
        let old = store::unix_now_f64() - tx["opened"].as_f64().unwrap_or(0.0) > STALE_SECS;
        let pid = tx["apt_pid"].as_u64().unwrap_or(0) as u32;
        let start = tx["apt_start"].as_u64().unwrap_or(0);
        old || self.proc_stat(pid).is_none_or(|(_, _, s)| s != start)
    }

    fn strict(&self, p: &Points) -> i32 {
        if p.flag("strict_apt") { STOP_APT } else { 0 }
    }

    // ---------------------------------------------------------------------------------------------
    // apt-pre / dpkg-pre
    // ---------------------------------------------------------------------------------------------

    pub fn apt_pre(&self) -> i32 {
        let p = self.points();
        if let Some(t) = &p.trial {
            if self.env("NFUA_SNAPSHOT_ALLOW_APT") == Some("1") {
                return 0;
            }
            self.say(&format!(
                "You are running snapshot {} as a trial: changes are lost at restart. Use System Restore → \
                 Restore & Reboot first.",
                t.id
            ));
            return STOP_APT;
        }
        if !p.enabled() || !p.flag("auto_before_changes") || p.kind != Kind::Btrfs {
            return 0;
        }
        if let Err(why) = self.guard() {
            self.say(&format!("NFUA OS: no snapshot: {why}"));
            return self.strict(&p);
        }
        let Some(key) = self.tx_key() else {
            self.say("NFUA OS: no snapshot: the package run could not be told");
            return self.strict(&p);
        };
        let Some(tx_dir) = self.tx_dir(&p) else {
            self.say("NFUA OS: no snapshot: the snapshot folder is not reachable");
            return self.strict(&p);
        };
        let tx_file = tx_dir.join(format!("{}.json", key.name()));
        if tx_file.exists() {
            return 0;
        }
        let _lock = match JobLock::take(&self.cfg, Duration::from_millis(50)) {
            Ok(l) => l,
            Err(e) => {
                self.say(&format!("NFUA OS: no snapshot: {}", e.message));
                return self.strict(&p);
            }
        };
        self.close_stale(&p, None);
        let record = |id: &str, made: bool| {
            let tx = json!({"id": id, "opened": store::unix_now_f64(), "apt_pid": key.pid, "apt_start": key.start, "made": made});
            let _ = store::ensure_dir(&tx_dir, 0o700);
            if let Err(e) = points::write_json(&tx_file, &tx, 0o600) {
                self.say(&format!("NFUA OS: the package run was not recorded: {}", e.message));
            }
        };
        // One snapshot per package run (the run is keyed above). A new run always gets its own: the
        // same package state says nothing about the files and settings changed since an older snapshot.
        let started = std::time::Instant::now();
        match p.create("Before package changes", "Update", false, &|_, _, _| {}, &|| false) {
            Ok(m) => {
                let id = m["id"].as_str().unwrap_or_default().to_string();
                record(&id, true);
                let ms = m["subvol"]["create_ms"].as_u64().unwrap_or(0);
                self.say(&format!(
                    "NFUA OS: snapshot {id} made in {ms} ms ({} ms in all; restore: System Restore or the boot menu)",
                    started.elapsed().as_millis()
                ));
                0
            }
            Err(e) => {
                self.say(&format!("NFUA OS: no snapshot: {}", e.message));
                self.strict(&p)
            }
        }
    }

    /// A direct `dpkg -i`. Inside apt (which tells dpkg so in its environment) there is nothing to do.
    pub fn dpkg_pre(&self) -> i32 {
        if self.env("DPKG_FRONTEND_LOCKED").is_some() {
            return 0;
        }
        self.apt_pre()
    }

    /// The end of a direct `dpkg -i` (dpkg's post-invoke): the run is closed with its real result
    /// (not left to look interrupted). Inside apt, apt's own Post-Invoke does it.
    pub fn dpkg_post(&self) -> i32 {
        if self.env("DPKG_FRONTEND_LOCKED").is_some() {
            return 0;
        }
        self.apt_post()
    }

    // ---------------------------------------------------------------------------------------------
    // apt-plan
    // ---------------------------------------------------------------------------------------------

    pub fn apt_plan(&self, input: &str) -> i32 {
        let actions = parse_hook_input(input);
        if let Err(why) = self.kernel_guard(&actions) {
            self.say(&format!("NFUA OS: stopped before dpkg ran: {why}"));
            return STOP_APT;
        }
        let p = self.points();
        if p.kind != Kind::Btrfs || p.trial.is_some() {
            // ext4: exactly the classic restore point before package changes.
            let _ = self.job().apt_hook(input);
            return 0;
        }
        let Some(key) = self.tx_key() else { return 0 };
        let Some(tx) = self.tx_dir(&p).and_then(|d| points::read_json(&d.join(format!("{}.json", key.name())))) else {
            return 0;
        };
        if tx["made"] != true {
            return 0;
        }
        let Some(id) = tx["id"].as_str().filter(|i| points::is_id(i)) else { return 0 };
        let (kind, about) =
            restore_modes::label(&actions, self.env("NFUA_RESTORE_TYPE"), self.env("NFUA_RESTORE_DESCRIPTION"));
        let planned: Vec<Value> = actions.iter().filter(|a| a.3 != "configure").map(|a| json!([a.0, a.1, a.2, a.3])).take(2000).collect();
        let done = p.update_meta(id, |m| {
            m["type"] = kind.into();
            m["description"] = about.clone().into();
            m["apt"]["tx"] = key.name().into();
            m["apt"]["planned"] = json!(planned);
        });
        if let Err(e) = done {
            self.say(&format!("NFUA OS: snapshot {id} was not labelled: {}", e.message));
        }
        0
    }

    /// The kernel invariants on what dpkg is really about to remove, checked under apt's lock (so no
    /// other package run can change the picture between the check and dpkg): never the running
    /// kernel, never the last usable NFUA kernel, never the last usable signed generic kernel.
    /// Fails closed: when a kernel package is removed and the kernels cannot be read, dpkg is stopped.
    pub fn kernel_guard(&self, actions: &[(String, String, String, &'static str)]) -> Result<(), String> {
        let removing: std::collections::BTreeSet<String> = actions
            .iter()
            .filter(|a| a.3 == "remove")
            .map(|a| crate::packages::base(&a.0).to_string())
            .filter(|n| n.starts_with("linux-"))
            .collect();
        if removing.is_empty() {
            return Ok(());
        }
        let k = crate::kernels::Kernels::new(&self.cfg, self.runner.clone());
        let facts = k.facts().map_err(|(_, t)| format!("kernel packages would be removed, but {t}"))?;
        let allow = self.env(KERNEL_OVERRIDE_ENV).filter(|a| *a != facts.running);
        crate::kernels::invariant_check(&facts, &removing, allow)
    }

    // ---------------------------------------------------------------------------------------------
    // apt-post
    // ---------------------------------------------------------------------------------------------

    /// Close the runs of this package manager (and stale ones), refresh the boot entries, prune.
    pub fn apt_post(&self) -> i32 {
        let p = self.points();
        if p.kind != Kind::Btrfs || p.trial.is_some() || self.guard().is_err() {
            return 0;
        }
        let key = self.tx_key();
        let closed = self.close_stale(&p, key.as_ref());
        p.prune_after(&closed);
        // After the prune, so a snapshot it deleted never lingers in the menu.
        if let Err(e) = bootmenu::refresh(&p, &self.runner) {
            self.say(&format!("NFUA OS: the boot menu snapshot entries were not refreshed: {}", e.message));
        }
        0
    }

    /// Close runs: the one of `key` (normal end) and every stale one (`interrupted`). Returns their ids.
    fn close_stale(&self, p: &Points, key: Option<&TxKey>) -> Vec<String> {
        let Some(dir) = self.tx_dir(p) else { return Vec::new() };
        let mut ids = Vec::new();
        for f in crate::safety::list(&dir) {
            let Some(tx) = points::read_json(&f) else {
                let _ = fs::remove_file(&f);
                continue;
            };
            let mine = key.is_some_and(|k| f.file_name().and_then(|n| n.to_str()) == Some(&format!("{}.json", k.name())));
            if !mine && !self.stale(&tx) {
                continue;
            }
            if let Some(id) = tx["id"].as_str().filter(|i| points::is_id(i)) {
                if tx["made"] == true {
                    self.close_one(p, id, &tx, if mine { None } else { Some("interrupted") });
                }
                ids.push(id.to_string());
            }
            let _ = fs::remove_file(&f);
        }
        ids
    }

    fn close_one(&self, p: &Points, id: &str, tx: &Value, forced: Option<&str>) {
        let Ok(tree) = p.tree(id) else { return };
        let before = points::packages(&tree);
        let after = points::packages(&self.cfg.path("/"));
        let changed = diff(&before, &after);
        let result = forced.unwrap_or(if dpkg_clean(&self.cfg.path("/var/lib/dpkg/status")) { "ok" } else { "failed" });
        let kernels_after: Vec<String> = crate::safety::list(&self.cfg.path("/boot"))
            .iter()
            .filter_map(|p| p.file_name()?.to_str()?.strip_prefix("vmlinuz-").map(str::to_string))
            .collect();
        let done = p.update_meta(id, |m| {
            m["apt"]["tx"] = tx["apt_pid"].as_u64().map(|pid| format!("apt-{pid}-{}", tx["apt_start"])).into();
            m["apt"]["result"] = result.into();
            m["apt"]["finished"] = store::unix_now_f64().into();
            m["apt"]["changed"] = changed.clone();
            m["apt"]["kernels_after"] = json!(kernels_after);
        });
        if let Err(e) = done {
            self.say(&format!("NFUA OS: the record of snapshot {id} was not updated: {}", e.message));
        }
    }

    // ---------------------------------------------------------------------------------------------
    // Starts
    // ---------------------------------------------------------------------------------------------

    /// Whether this start reached a working desktop (or login screen), as logind and the display
    /// manager see it. Works the same for X11 and Wayland sessions.
    pub fn health(&self) -> Health {
        let unknown = |what: &str, why: String| Health::Unknown(format!("{what} could not be told ({why})"));
        match self.runner.run(Tool::Systemctl, &["is-active", "--quiet", "graphical.target"]) {
            Ok(o) if o.ok => {}
            Ok(_) => return Health::NotYet("graphical.target is not active".into()),
            Err(e) => return unknown("graphical.target", e),
        }
        // The display manager: up, and not crash-looping (a missing unit = no display manager here).
        let dm = match self.runner.run(Tool::Systemctl, &["show", "-p", "LoadState", "-p", "ActiveState", "-p", "NRestarts", "display-manager.service"]) {
            Ok(o) if o.ok => o.stdout,
            Ok(o) => return unknown("the display manager", o.why()),
            Err(e) => return unknown("the display manager", e),
        };
        let field = |text: &str, k: &str| text.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix('=')).map(|v| v.trim().to_string());
        let dm_present = field(&dm, "LoadState").as_deref() != Some("not-found");
        if dm_present {
            match field(&dm, "ActiveState").as_deref() {
                Some("active") => {}
                Some(state) => return Health::NotYet(format!("the display manager is {state}")),
                None => return unknown("the display manager", "no state".into()),
            }
            match field(&dm, "NRestarts").map(|n| n.parse::<u32>()) {
                Some(Ok(n)) if n >= 3 => return Health::NotYet(format!("the display manager restarted {n} times")),
                Some(Ok(_)) => {}
                _ => return unknown("the display manager restarts", "no number".into()),
            }
        }
        // The NFUA login screen is up (nfua-dm records its live greeter), whether or not the
        // greeter got a logind session of its own.
        if dm_present && self.nfua_greeter_up() {
            return Health::Good;
        }
        // A graphical session (X11 or Wayland) or the login screen's greeter session, as logind has it.
        let list = match self.runner.run(Tool::Loginctl, &["list-sessions", "--no-legend", "--no-pager"]) {
            Ok(o) if o.ok => o.stdout,
            Ok(o) => return unknown("the sessions", o.why()),
            Err(e) => return unknown("the sessions", e),
        };
        let ids: Vec<&str> = list
            .lines()
            .filter_map(|l| l.split_whitespace().next())
            .filter(|id| !id.is_empty() && id.len() <= 32 && id.bytes().all(|b| b.is_ascii_alphanumeric()))
            .collect();
        let mut indeterminate = None;
        for id in ids {
            match self.runner.run(Tool::Loginctl, &["show-session", id, "-p", "Type", "-p", "Class", "-p", "State"]) {
                Ok(o) if o.ok => {
                    let graphical = matches!(field(&o.stdout, "Type").as_deref(), Some("x11" | "wayland" | "mir"));
                    let class = matches!(field(&o.stdout, "Class").as_deref(), Some("user" | "greeter"));
                    let state = matches!(field(&o.stdout, "State").as_deref(), Some("active" | "online"));
                    if graphical && class && state {
                        return Health::Good;
                    }
                }
                Ok(o) => indeterminate = Some(o.why()),
                Err(e) => indeterminate = Some(e),
            }
        }
        match indeterminate {
            Some(why) => unknown("a session", why),
            None => Health::NotYet("no graphical session or login screen yet".into()),
        }
    }

    /// `nfua-dm` writes `pid=<greeter pid>` to `/run/nfua-dm/greeter-ready` (root-only runtime
    /// dir) once its greeter connected, and removes it when the greeter goes. The start counts as
    /// reaching the login screen only while that pid is a live `nfua-greeter` process.
    pub fn nfua_greeter_up(&self) -> bool {
        let Ok(text) = fs::read_to_string(self.cfg.path(NFUA_DM_GREETER_READY)) else {
            return false;
        };
        let Some(pid) = text
            .lines()
            .find_map(|l| l.strip_prefix("pid=")?.trim().parse::<u32>().ok())
            .filter(|&p| p > 1)
        else {
            return false;
        };
        let comm = fs::read_to_string(self.cfg.path(&format!("/proc/{pid}/comm"))).unwrap_or_default();
        // State letter after "(comm)": a zombie or a dead entry is no login screen.
        let state = fs::read_to_string(self.cfg.path(&format!("/proc/{pid}/stat")))
            .ok()
            .and_then(|st| st.rsplit_once(')').and_then(|(_, rest)| rest.trim_start().chars().next()));
        let running = state.is_some_and(|c| !matches!(c, 'Z' | 'X' | 'x'));
        comm.trim().starts_with("nfua-greeter") && running
    }

    /// `nfua-snapshot-good.service`: bless this start. Exit 1 = not good: the unit fails and is retried, and
    /// `nfua-boot-bless.service` (systemd-boot start counting) waits for it.
    pub fn boot_good(&self) -> i32 {
        if let Err(why) = self.guard() {
            self.say(&format!("nfua-snapshot: {why}"));
            return 3;
        }
        match self.health() {
            Health::Good => {}
            Health::NotYet(why) => {
                self.say(&format!("nfua-snapshot: this start is not marked good: {why}"));
                return 1;
            }
            Health::Unknown(why) => {
                // Asked again by the unit's restart; never counted as good or as zero restarts.
                self.say(&format!("nfua-snapshot: not decided yet, asking again: {why}"));
                return 1;
            }
        }
        let p = self.points();
        if let Some(t) = &p.trial {
            let _ = fs::write(self.cfg.path(crate::trial::RUN_DIR).join("trial-ok"), format!("{}\n", t.id));
            let cmdline = fs::read_to_string(self.cfg.path("/proc/cmdline")).unwrap_or_default();
            if cmdline.split_whitespace().any(|w| w == nfua_btrfs::bootcount::AUTO_PARAM) {
                // The boot guard chose this trial: the counter stays, so the machine keeps starting the
                // working snapshot until the user decides.
                self.say(&format!("nfua-snapshot: trial of {} (chosen by the boot guard) started fine", t.id));
                return 0;
            }
            // A trial picked by hand: the person is at the machine; the counter goes back to 0.
            self.say(&format!("nfua-snapshot: trial of {} (picked by hand) started fine", t.id));
            return match bootmenu::esp_bless(&self.cfg) {
                Ok(_) => 0,
                Err(e) => {
                    self.say(&format!("nfua-snapshot: {}", e.message));
                    1
                }
            };
        }
        if p.kind == Kind::Btrfs {
            if let Err(e) = bootmenu::record_good_boot(&p) {
                self.say(&format!("nfua-snapshot: this start was not recorded: {}", e.message));
            }
        }
        match bootmenu::esp_bless(&self.cfg) {
            Ok(_) => {
                self.say("nfua-snapshot: this start is good");
                0
            }
            Err(e) => {
                self.say(&format!("nfua-snapshot: {}", e.message));
                1
            }
        }
    }

    /// `nfua-snapshot-sync.service`: close stale runs, rebuild the index, refresh the boot entries.
    pub fn boot_sync(&self) -> i32 {
        if let Err(why) = self.guard() {
            self.say(&format!("nfua-snapshot: {why}"));
            return 3;
        }
        let p = self.points();
        if p.kind != Kind::Btrfs || p.trial.is_some() {
            return 0;
        }
        let closed = self.close_stale(&p, None);
        let sealed = p.seal_pending();
        if !sealed.is_empty() {
            self.say(&format!("nfua-snapshot: undo points made read-only: {}", sealed.join(", ")));
        }
        let added = p.reindex();
        let _ = bootmenu::esp_update(&self.cfg, true, |_| Ok(()));
        let menu = bootmenu::refresh(&p, &self.runner).unwrap_or_else(|e| json!({"error": e.message}));
        self.say(&format!("nfua-snapshot: closed {} runs, reindexed {}, menu {menu}", closed.len(), added.len()));
        0
    }

    /// `boot-entries [--init] [--check]`.
    pub fn boot_entries(&self, init: bool, check: bool) -> i32 {
        let p = self.points();
        if check {
            let want = bootmenu::menu_input(&p, &self.runner).map(|m| bootmenu::grub_cfg(&m));
            let have = fs::read_to_string(self.cfg.path(bootmenu::GRUB_CFG)).ok();
            return match (want, have) {
                (Ok(w), Some(h)) if w == h => 0,
                _ => 1,
            };
        }
        if let Err(why) = self.guard() {
            self.say(&format!("nfua-snapshot: {why}"));
            return 3;
        }
        if init {
            if let Err(e) = bootmenu::esp_bless(&self.cfg) {
                self.say(&format!("nfua-snapshot: {}", e.message));
            }
            if p.kind == Kind::Btrfs {
                if let Ok(s) = p.store() {
                    let _ = store::ensure_dir(&s.join(".nfua/tx"), 0o700);
                }
            }
        }
        match bootmenu::refresh(&p, &self.runner) {
            Ok(v) => {
                self.say(&format!("nfua-snapshot: {v}"));
                0
            }
            Err(e) => {
                self.say(&format!("nfua-snapshot: {}", e.message));
                1
            }
        }
    }

    pub fn list(&self, as_json: bool) -> String {
        let p = self.points();
        let all = p.all();
        if as_json {
            let v = json!({
                "engine": p.kind.name(), "layout": p.layout.name(), "trial": p.trial.as_ref().map(|t| json!({"id": t.id, "mode": t.mode})),
                "previous_working": p.previous_working().and_then(|m| m["id"].as_str().map(str::to_string)),
                "points": all,
            });
            return serde_json::to_string_pretty(&v).unwrap_or_default() + "\n";
        }
        let mut out = format!("engine {} · layout {}\n", p.kind.name(), p.layout.name().unwrap_or("-"));
        for m in all {
            out += &format!(
                "{}  {:<8} {}{}\n",
                m["id"].as_str().unwrap_or(""),
                m["type"].as_str().unwrap_or(""),
                m["description"].as_str().unwrap_or(""),
                if m["pinned"] == true { "  [pinned]" } else { "" }
            );
        }
        out
    }
}

/// What changed between two package lists: `{added, removed, changed: [[name, old, new]]}`.
pub fn diff(before: &BTreeMap<String, String>, after: &BTreeMap<String, String>) -> Value {
    let added: Vec<Value> = after.iter().filter(|(k, _)| !before.contains_key(*k)).map(|(k, v)| json!([k, v])).collect();
    let removed: Vec<Value> = before.iter().filter(|(k, _)| !after.contains_key(*k)).map(|(k, v)| json!([k, v])).collect();
    let changed: Vec<Value> = before
        .iter()
        .filter_map(|(k, v)| after.get(k).filter(|n| *n != v).map(|n| json!([k, v, n])))
        .collect();
    json!({"added": added, "removed": removed, "changed": changed})
}

/// No package is half-way (unpacked, half-configured, triggers pending ...).
pub fn dpkg_clean(status: &Path) -> bool {
    let text = fs::read_to_string(status).unwrap_or_default();
    text.split("\n\n").all(|block| {
        let st = block.lines().find_map(|l| l.strip_prefix("Status:")).map(str::trim);
        st.is_none_or(|s| matches!(s.split_whitespace().nth(2), Some("installed" | "config-files" | "not-installed")))
    })
}

const USAGE: &str = "\
nfua-snapshot: system snapshots around package changes and starts (NFUA OS)

  apt-pre                    snapshot of the system before dpkg changes anything (DPkg::Pre-Invoke)
  apt-plan                   label the run from the package list on stdin (DPkg::Pre-Install-Pkgs)
  apt-post                   record what changed, refresh the boot menu, prune (DPkg::Post-Invoke)
  dpkg-pre                   the same before a direct dpkg run
  dpkg-post                  the same as apt-post after a direct dpkg run
  boot-entries [--init] [--check]   rewrite the boot menu snapshot entries
  boot-good                  mark this start as good (nfua-snapshot-good.service)
  boot-sync                  close stale runs, rebuild the index, refresh the menu (nfua-snapshot-sync.service)
  initrd-overlay --rootmnt DIR     start a snapshot as a read-only trial (initramfs)
  initrd-fallback --rootmnt DIR    start the current system instead (initramfs)
  list [--json]              the snapshots

  --root DIR                 a test system tree instead of / (never / itself)
  --state-dir DIR            parent of the state folders (default /var/lib)
";

/// The command line of `nfua-snapshot`.
pub fn cli(args: Vec<String>) -> i32 {
    let mut cfg = Config::default();
    let mut mode = None;
    let (mut init, mut check, mut as_json) = (false, false, false);
    let mut rootmnt = None;
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "apt-pre" | "apt-plan" | "apt-post" | "dpkg-pre" | "dpkg-post" | "boot-entries" | "boot-good" | "boot-sync"
            | "initrd-overlay" | "initrd-fallback" | "list" => {
                if mode.replace(a).is_some() {
                    return usage("only one job at a time");
                }
            }
            "--init" => init = true,
            "--check" => check = true,
            "--json" => as_json = true,
            "--rootmnt" => match it.next().filter(|d| d.starts_with('/')) {
                Some(d) => rootmnt = Some(PathBuf::from(d)),
                None => return usage("--rootmnt needs a full path"),
            },
            "--root" => match it.next().filter(|d| d.starts_with('/')) {
                Some(d) if std::fs::canonicalize(&d).is_ok_and(|p| p != Path::new("/")) => cfg = Config::with_root(d),
                _ => return usage("--root must be an existing test folder, never /"),
            },
            "--state-dir" => match it.next().filter(|d| d.starts_with('/')) {
                Some(d) => cfg.state_base = d.into(),
                None => return usage("--state-dir needs a full path"),
            },
            "--help" | "-h" => {
                print!("{USAGE}");
                return 0;
            }
            _ => return usage(&format!("unknown option {a}")),
        }
    }
    let Some(mode) = mode else { return usage("nothing to do") };
    // Files these jobs make are readable by the restore window.
    // SAFETY: `umask` only sets this process's file mode mask.
    unsafe { libc::umask(0o022) };
    let hook = matches!(mode.as_str(), "apt-pre" | "apt-plan" | "apt-post" | "dpkg-pre" | "dpkg-post");
    let log: Log = if hook { Arc::new(|t: &str| eprintln!("{t}")) } else { Arc::new(|t: &str| println!("{t}")) };
    let snap = Snap {
        disk: points::real_disk(&cfg),
        cfg: cfg.clone(),
        runner: Arc::new(crate::runner::SystemRunner),
        env: std::env::vars().collect(),
        // SAFETY: `geteuid` has no preconditions.
        euid: unsafe { libc::geteuid() },
        pid: std::process::id(),
        log,
        subvols: None,
    };
    let guarded = |f: &dyn Fn() -> i32| -> i32 {
        // A hook never takes the package manager down with a panic.
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|_| {
            eprintln!("NFUA OS: no snapshot (internal error)");
            0
        })
    };
    match mode.as_str() {
        "apt-pre" => guarded(&|| snap.apt_pre()),
        "dpkg-pre" => guarded(&|| snap.dpkg_pre()),
        "dpkg-post" => guarded(&|| snap.dpkg_post()),
        "apt-plan" => {
            use std::io::Read;
            let mut buf = Vec::new();
            let _ = std::io::stdin().lock().take(HOOK_INPUT_MAX as u64).read_to_end(&mut buf);
            let input = String::from_utf8_lossy(&buf).into_owned();
            // The kernel check fails closed: an internal error while kernel packages are being
            // removed stops dpkg (anything else never takes the package manager down).
            let kernels_removed = parse_hook_input(&input).iter().any(|a| a.3 == "remove" && a.0.starts_with("linux-"));
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| snap.apt_plan(&input))).unwrap_or_else(|_| {
                eprintln!("NFUA OS: internal error in the package hook");
                if kernels_removed { STOP_APT } else { 0 }
            })
        }
        "apt-post" => guarded(&|| snap.apt_post()),
        "boot-good" => snap.boot_good(),
        "boot-sync" => snap.boot_sync(),
        "boot-entries" => snap.boot_entries(init, check),
        "list" => {
            print!("{}", snap.list(as_json));
            0
        }
        "initrd-overlay" | "initrd-fallback" => {
            let Some(rootmnt) = rootmnt else { return usage("--rootmnt is needed") };
            initrd(&cfg, &mode, &rootmnt)
        }
        _ => usage("nothing to do"),
    }
}

/// The initramfs side. Refused anywhere but inside an initramfs (or a test root).
fn initrd(cfg: &Config, mode: &str, rootmnt: &Path) -> i32 {
    if !cfg.path("/scripts/functions").is_file() {
        eprintln!("nfua-snapshot: {mode} only runs inside the initramfs");
        return 3;
    }
    let cmdline = fs::read_to_string(cfg.path("/proc/cmdline")).unwrap_or_default();
    let m = crate::trial::SysMounter;
    let out = if mode == "initrd-overlay" {
        crate::trial::overlay(cfg, rootmnt, &m, &cmdline)
    } else {
        crate::trial::fallback(cfg, rootmnt, &m, &cmdline, "the snapshot could not be started")
    };
    match out {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("NFUA OS: {e}");
            1
        }
    }
}

fn usage(why: &str) -> i32 {
    eprintln!("nfua-snapshot: {why}\n\n{USAGE}");
    2
}

#[cfg(test)]
mod tests;
