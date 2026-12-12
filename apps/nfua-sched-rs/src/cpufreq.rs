//! Esports CPU governor / EPP and PM QoS lock, with a crash-safe journal.
//!
//! While esports is active every cpufreq policy runs the `performance` governor and EPP, and
//! `/dev/cpu_dma_latency` holds 10 us (C1 allowed, deep C-states blocked). The original values
//! are written to the journal BEFORE any sysfs write (no journal, no change), so a crash at any
//! point leaves a record. A restore only touches a field that still holds what we applied
//! (someone else's later change wins), and a field whose restore fails, or whose policy folder
//! is gone for now (CPU offline), stays in the journal and is retried on the next pass. The
//! journal shrinks only to what is actually still owed. The next start restores from it before
//! the scheduler is attached, so a failed attach cannot strand the CPUs on `performance`.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::safe_write;

const MAX_JOURNAL_BYTES: u64 = 64 * 1024;
const APPLIED: &str = "performance";
const GOV: &str = "scaling_governor";
const EPP: &str = "energy_performance_preference";

/// Originals still owed for one policy folder (`None`: nothing owed for that field).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Owed {
    dir: PathBuf,
    gov: Option<String>,
    epp: Option<String>,
}

impl Owed {
    fn is_empty(&self) -> bool {
        self.gov.is_none() && self.epp.is_none()
    }
}

/// Counters from one restore pass.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RestoreStats {
    pub restored: usize,
    pub retained: usize,
}

fn read_trim(p: &Path) -> Option<String> {
    fs::read_to_string(p).ok().map(|s| s.trim().to_string())
}

/// A sysfs value as stored in the journal: one token of letters, digits, `_` and `-`.
fn valid_value(v: &str) -> bool {
    !v.is_empty() && v.len() <= 64 && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub struct EsportsCpuFreqGuard {
    cpufreq_root: PathBuf,
    journal: Option<PathBuf>,
    dma_path: PathBuf,
    active: bool,
    owed: Vec<Owed>,
    dma_latency_fd: Option<fs::File>,
    warned_journal: bool,
}

impl EsportsCpuFreqGuard {
    /// Live guard over `/sys/devices/system/cpu/cpufreq`; restores what an interrupted run left.
    pub fn new(journal: &Path) -> Self {
        Self::with_paths(
            "/sys/devices/system/cpu/cpufreq",
            Some(journal.to_path_buf()),
            "/dev/cpu_dma_latency",
        )
    }

    pub fn with_paths(cpufreq_root: impl Into<PathBuf>, journal: Option<PathBuf>, dma_path: impl Into<PathBuf>) -> Self {
        let mut g = Self {
            cpufreq_root: cpufreq_root.into(),
            journal,
            dma_path: dma_path.into(),
            active: false,
            owed: Vec::new(),
            dma_latency_fd: None,
            warned_journal: false,
        };
        let loaded = g.load_journal();
        if loaded > 0 {
            let st = g.restore_owed();
            eprintln!(
                "nfua-sched: cpufreq journal from an interrupted session: restored={} retrying={}",
                st.restored, st.retained
            );
        }
        g
    }

    /// Policy folders still owed a restore.
    #[cfg(test)]
    pub fn owed(&self) -> usize {
        self.owed.len()
    }

    fn policy_dirs(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = fs::read_dir(&self.cpufreq_root)
            .map(|rd| {
                rd.flatten()
                    .filter(|e| e.file_name().to_string_lossy().starts_with("policy") && e.path().is_dir())
                    .map(|e| e.path())
                    .collect()
            })
            .unwrap_or_default();
        dirs.sort();
        dirs
    }

    /// `policyN` directly under the cpufreq root, so a journal line can never point elsewhere.
    fn valid_dir(&self, dir: &Path) -> bool {
        dir.parent() == Some(self.cpufreq_root.as_path())
            && dir
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix("policy"))
                .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
    }

    fn load_journal(&mut self) -> usize {
        let Some(path) = self.journal.clone() else {
            return 0;
        };
        let Ok(text) = safe_write::read_bounded(&path, MAX_JOURNAL_BYTES) else {
            return 0;
        };
        for line in text.lines() {
            let mut parts = line.split('\t');
            let (Some(dir), gov, epp) = (parts.next(), parts.next().unwrap_or("-"), parts.next().unwrap_or("-")) else {
                continue;
            };
            let dir = PathBuf::from(dir);
            if !self.valid_dir(&dir) || self.owed.iter().any(|o| o.dir == dir) {
                continue;
            }
            let field = |v: &str| (v != "-" && valid_value(v)).then(|| v.to_string());
            let o = Owed { dir, gov: field(gov), epp: field(epp) };
            if !o.is_empty() {
                self.owed.push(o);
            }
        }
        self.owed.len()
    }

    /// Write the journal to exactly what is owed; false when it could not be written.
    fn persist(&mut self) -> bool {
        let Some(path) = self.journal.clone() else {
            return true;
        };
        let mut out = String::new();
        for o in self.owed.iter().filter(|o| !o.is_empty()) {
            out.push_str(&format!(
                "{}\t{}\t{}\n",
                o.dir.display(),
                o.gov.as_deref().unwrap_or("-"),
                o.epp.as_deref().unwrap_or("-")
            ));
        }
        let res = if out.is_empty() {
            safe_write::remove(&path)
        } else {
            safe_write::write_atomic(&path, out.as_bytes(), 0o600)
        };
        match res {
            Ok(()) => true,
            Err(e) => {
                if !self.warned_journal {
                    self.warned_journal = true;
                    eprintln!("nfua-sched: warning: cpufreq journal write failed: {e} (governors are not changed until it works)");
                }
                false
            }
        }
    }

    fn acquire_dma_latency_lock(&self) -> Option<fs::File> {
        match fs::OpenOptions::new().write(true).open(&self.dma_path) {
            Ok(mut f) => {
                // 10 us allows instant C1 (1 us exit) so AMD Precision Boost 2 / Intel Turbo
                // keeps full few-core boost headroom, while still blocking deep C2/C3+ stalls.
                if let Err(e) = f.write_all(&10i32.to_ne_bytes()) {
                    eprintln!("nfua-sched: warning: /dev/cpu_dma_latency write failed: {e}");
                    None
                } else {
                    Some(f)
                }
            }
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    eprintln!("nfua-sched: warning: /dev/cpu_dma_latency open failed ({e}); C-state lock inactive");
                }
                None
            }
        }
    }

    /// Enter (`want`) or leave esports power settings; while inactive, retries owed restores.
    pub fn sync_with(&mut self, want: bool) {
        if want == self.active {
            if !want && !self.owed.is_empty() {
                self.restore_owed();
            }
            return;
        }
        if want {
            self.enter();
        } else {
            self.restore();
        }
    }

    fn enter(&mut self) {
        // 1. Record every original first. A field still owed from an earlier failed restore
        //    keeps its recorded original (the live value may be ours); every other field's live
        //    value is the original.
        let dirs = self.policy_dirs();
        let mut fresh: Vec<(PathBuf, &'static str)> = Vec::new();
        for dir in &dirs {
            let idx = match self.owed.iter().position(|o| &o.dir == dir) {
                Some(i) => i,
                None => {
                    self.owed.push(Owed { dir: dir.clone(), gov: None, epp: None });
                    self.owed.len() - 1
                }
            };
            let o = &mut self.owed[idx];
            if o.gov.is_none() {
                o.gov = read_trim(&dir.join(GOV)).filter(|v| valid_value(v));
                if o.gov.is_some() {
                    fresh.push((dir.clone(), GOV));
                }
            }
            if o.epp.is_none() {
                o.epp = read_trim(&dir.join(EPP)).filter(|v| valid_value(v));
                if o.epp.is_some() {
                    fresh.push((dir.clone(), EPP));
                }
            }
        }
        let forget = |owed: &mut Vec<Owed>, dir: &Path, field: &str| {
            if let Some(o) = owed.iter_mut().find(|o| o.dir == dir) {
                if field == GOV {
                    o.gov = None;
                } else {
                    o.epp = None;
                }
            }
        };
        self.owed.retain(|o| !o.is_empty());
        if !self.persist() {
            for (dir, field) in &fresh {
                forget(&mut self.owed, dir, field);
            }
            self.owed.retain(|o| !o.is_empty());
            return; // nothing changed; the next poll tries again
        }
        // 2. Apply, governor before EPP. A fresh field whose write failed was never changed:
        //    it leaves the journal again.
        let mut applied = 0usize;
        let mut failed: Vec<(PathBuf, &'static str)> = Vec::new();
        for o in self.owed.iter().filter(|o| dirs.contains(&o.dir)) {
            for (field, owed) in [(GOV, o.gov.is_some()), (EPP, o.epp.is_some())] {
                if !owed {
                    continue;
                }
                let path = o.dir.join(field);
                if fs::write(&path, format!("{APPLIED}\n")).is_ok() {
                    applied += 1;
                } else if fresh.iter().any(|(d, f)| d == &o.dir && *f == field)
                    // amd-pstate-epp refuses EPP writes under the performance governor (EBUSY)
                    // but then reports `performance` itself: still ours to restore then.
                    && read_trim(&path).as_deref() != Some(APPLIED)
                {
                    failed.push((o.dir.clone(), field));
                }
            }
        }
        if !failed.is_empty() {
            for (dir, field) in &failed {
                forget(&mut self.owed, dir, field);
            }
            self.owed.retain(|o| !o.is_empty());
            self.persist();
        }
        if applied == 0 && !dirs.is_empty() {
            eprintln!(
                "nfua-sched: warning: cpufreq performance governor write failed (check ReadWritePaths=/sys/devices/system/cpu/cpufreq)"
            );
        }
        self.dma_latency_fd = self.acquire_dma_latency_lock();
        self.active = true;
    }

    /// Leave esports: drop the C-state lock, then restore every owed field.
    pub fn restore(&mut self) -> RestoreStats {
        self.dma_latency_fd = None;
        self.active = false;
        self.restore_owed()
    }

    /// One restore pass over the journal: restore what is still ours, forget what someone else
    /// changed since, keep what failed or is offline.
    fn restore_owed(&mut self) -> RestoreStats {
        let mut st = RestoreStats::default();
        if self.owed.is_empty() {
            return st;
        }
        for o in self.owed.iter_mut() {
            if !o.dir.is_dir() {
                st.retained += 1;
                continue;
            }
            let mut gov_restored = false;
            if let Some(gov) = o.gov.clone() {
                match read_trim(&o.dir.join(GOV)) {
                    Some(cur) if cur == gov => o.gov = None,
                    Some(cur) if cur == APPLIED => {
                        if fs::write(o.dir.join(GOV), format!("{gov}\n")).is_ok() {
                            o.gov = None;
                            gov_restored = true;
                            st.restored += 1;
                        } else {
                            eprintln!("nfua-sched: warning: failed to restore governor '{gov}' for {} (retrying)", o.dir.display());
                        }
                    }
                    Some(_) => o.gov = None, // changed by someone else since
                    None => {}
                }
            }
            if let Some(epp) = o.epp.clone() {
                match read_trim(&o.dir.join(EPP)) {
                    Some(cur) if cur == epp => o.epp = None,
                    // Ours while it still reads `performance`, or right after the governor
                    // switch back (the driver may reset EPP to its own default then).
                    Some(cur) if cur == APPLIED || gov_restored => {
                        if fs::write(o.dir.join(EPP), format!("{epp}\n")).is_ok() {
                            o.epp = None;
                            st.restored += 1;
                        } else {
                            eprintln!("nfua-sched: warning: failed to restore EPP '{epp}' for {} (retrying)", o.dir.display());
                        }
                    }
                    Some(_) => o.epp = None,
                    None => {}
                }
            }
            if !o.is_empty() {
                st.retained += 1;
            }
        }
        self.owed.retain(|o| !o.is_empty());
        self.persist();
        st
    }
}

impl Drop for EsportsCpuFreqGuard {
    fn drop(&mut self) {
        if self.active || !self.owed.is_empty() {
            self.restore();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testfs::FakeRoot;
    use std::os::unix::fs::PermissionsExt;

    fn policies(root: &FakeRoot) {
        for (n, gov, epp) in [(0, "powersave", "balance_performance"), (8, "powersave", "balance_performance")] {
            root.write(&format!("sys/cpufreq/policy{n}/scaling_governor"), &format!("{gov}\n"));
            root.write(&format!("sys/cpufreq/policy{n}/energy_performance_preference"), &format!("{epp}\n"));
        }
    }

    fn guard(root: &FakeRoot) -> EsportsCpuFreqGuard {
        EsportsCpuFreqGuard::with_paths(root.sys().join("cpufreq"), Some(root.path("cpufreq-saved.tsv")), root.path("no-dma"))
    }

    fn read_only(root: &FakeRoot, rel: &str) {
        fs::set_permissions(root.path(rel), fs::Permissions::from_mode(0o444)).unwrap();
    }

    fn writable(root: &FakeRoot, rel: &str) {
        fs::set_permissions(root.path(rel), fs::Permissions::from_mode(0o644)).unwrap();
    }

    fn running_as_root() -> bool {
        // Root ignores 0444; the refusal cases only hold for a normal user.
        fs::metadata("/proc/self").map(|m| std::os::unix::fs::MetadataExt::uid(&m) == 0).unwrap_or(false)
    }

    #[test]
    fn journal_is_written_before_the_change_and_removed_after_restore() {
        let root = FakeRoot::new("cpufreq-enter");
        policies(&root);
        let mut g = guard(&root);
        g.sync_with(true);
        assert_eq!(root.read("sys/cpufreq/policy0/scaling_governor"), "performance\n");
        assert_eq!(root.read("sys/cpufreq/policy8/energy_performance_preference"), "performance\n");
        let j = root.read("cpufreq-saved.tsv");
        assert!(j.contains("/policy0\tpowersave\tbalance_performance\n"), "{j}");
        assert!(j.contains("/policy8\tpowersave\tbalance_performance\n"), "{j}");
        g.sync_with(false);
        assert_eq!(root.read("sys/cpufreq/policy0/scaling_governor"), "powersave\n");
        assert_eq!(root.read("sys/cpufreq/policy0/energy_performance_preference"), "balance_performance\n");
        assert!(!root.exists("cpufreq-saved.tsv"));
        assert_eq!(g.owed(), 0);
    }

    #[test]
    fn no_journal_means_no_change() {
        let root = FakeRoot::new("cpufreq-nojournal");
        policies(&root);
        let mut g = EsportsCpuFreqGuard::with_paths(
            root.sys().join("cpufreq"),
            Some(root.path("missing/cpufreq-saved.tsv")),
            root.path("no-dma"),
        );
        g.sync_with(true);
        assert_eq!(root.read("sys/cpufreq/policy0/scaling_governor"), "powersave\n");
        assert_eq!(g.owed(), 0);
    }

    #[test]
    fn crash_recovery_restores_from_the_journal_at_start() {
        let root = FakeRoot::new("cpufreq-crash");
        policies(&root);
        let mut g = guard(&root);
        g.sync_with(true);
        std::mem::forget(g); // crash: no destructor
        assert_eq!(root.read("sys/cpufreq/policy8/scaling_governor"), "performance\n");
        let next = guard(&root);
        assert_eq!(root.read("sys/cpufreq/policy8/scaling_governor"), "powersave\n");
        assert_eq!(root.read("sys/cpufreq/policy8/energy_performance_preference"), "balance_performance\n");
        assert_eq!(next.owed(), 0);
        assert!(!root.exists("cpufreq-saved.tsv"));
    }

    #[test]
    fn failed_or_offline_restores_stay_journaled_and_are_retried() {
        if running_as_root() {
            return;
        }
        let root = FakeRoot::new("cpufreq-retry");
        policies(&root);
        let mut g = guard(&root);
        g.sync_with(true);
        // policy0's governor refuses the restore; policy8 goes offline (folder gone).
        read_only(&root, "sys/cpufreq/policy0/scaling_governor");
        let saved8 = root.read("sys/cpufreq/policy8/scaling_governor");
        root.remove("sys/cpufreq/policy8");
        let st = g.restore();
        assert_eq!(st.retained, 2);
        let j = root.read("cpufreq-saved.tsv");
        assert!(j.contains("/policy0\tpowersave\t-\n"), "EPP restored, governor owed: {j}");
        assert!(j.contains("/policy8\tpowersave\tbalance_performance\n"), "{j}");

        // Re-entering esports keeps the recorded originals, never the live `performance`.
        writable(&root, "sys/cpufreq/policy0/scaling_governor");
        g.sync_with(true);
        assert_eq!(root.read("sys/cpufreq/policy0/energy_performance_preference"), "performance\n");
        g.sync_with(false);
        assert_eq!(root.read("sys/cpufreq/policy0/scaling_governor"), "powersave\n");
        assert_eq!(root.read("sys/cpufreq/policy0/energy_performance_preference"), "balance_performance\n");
        assert!(root.read("cpufreq-saved.tsv").contains("/policy8\t"));

        // The CPU comes back: the idle retry finishes the job and the journal goes away.
        root.write("sys/cpufreq/policy8/scaling_governor", &saved8);
        root.write("sys/cpufreq/policy8/energy_performance_preference", "performance\n");
        g.sync_with(false);
        assert_eq!(root.read("sys/cpufreq/policy8/scaling_governor"), "powersave\n");
        assert_eq!(root.read("sys/cpufreq/policy8/energy_performance_preference"), "balance_performance\n");
        assert!(!root.exists("cpufreq-saved.tsv"));
    }

    #[test]
    fn someone_elses_later_change_is_never_overwritten() {
        let root = FakeRoot::new("cpufreq-owner");
        policies(&root);
        let mut g = guard(&root);
        g.sync_with(true);
        root.write("sys/cpufreq/policy0/scaling_governor", "schedutil\n");
        root.write("sys/cpufreq/policy0/energy_performance_preference", "power\n");
        g.sync_with(false);
        assert_eq!(root.read("sys/cpufreq/policy0/scaling_governor"), "schedutil\n");
        assert_eq!(root.read("sys/cpufreq/policy0/energy_performance_preference"), "power\n");
        assert_eq!(root.read("sys/cpufreq/policy8/scaling_governor"), "powersave\n");
        assert!(!root.exists("cpufreq-saved.tsv"));
    }

    #[test]
    fn journal_lines_outside_the_cpufreq_root_are_ignored() {
        let root = FakeRoot::new("cpufreq-validate");
        policies(&root);
        root.write("sys/cpufreq/policy0/scaling_governor", "performance\n");
        let base = root.sys().join("cpufreq");
        root.write(
            "cpufreq-saved.tsv",
            &format!(
                "/etc\tpowersave\t-\n{0}/../../x\tpowersave\t-\n{0}/policy0\tpowersave\t-\n{0}/policyX\tpowersave\t-\n{0}/policy8\tbad value\t-\n",
                base.display()
            ),
        );
        let g = guard(&root);
        assert_eq!(root.read("sys/cpufreq/policy0/scaling_governor"), "powersave\n");
        assert_eq!(g.owed(), 0);
    }
}
