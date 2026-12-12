//! Hardware topology discovery: L3 core groups (CCDs), asymmetric large-cache CCDs,
//! hybrid performance / efficiency cores, single-group fallback and `sched_ext` status.
//!
//! Every reader takes a [`SysRoots`] so tests run against synthetic `sys` / `proc` trees.

use serde::Serialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::affinity::CpuSet;

/// Roots of the `sysfs` and `procfs` trees (real: `/sys` and `/proc`).
#[derive(Debug, Clone)]
pub struct SysRoots {
    pub sys: PathBuf,
    pub proc_: PathBuf,
}

impl Default for SysRoots {
    fn default() -> Self {
        SysRoots { sys: PathBuf::from("/sys"), proc_: PathBuf::from("/proc") }
    }
}

impl SysRoots {
    pub fn new(sys: impl Into<PathBuf>, proc_: impl Into<PathBuf>) -> Self {
        SysRoots { sys: sys.into(), proc_: proc_.into() }
    }
    fn cpu_dir(&self) -> PathBuf {
        self.sys.join("devices/system/cpu")
    }
}

/// How the game / background lanes were chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TopoKind {
    /// One L3 group only: priority-based dispatch (optional reserved cores).
    SingleCcd,
    /// Two or more equal L3 groups (e.g. 8+8 cores, 32 MB + 32 MB).
    MultiCcd,
    /// Unequal L3 groups: the large-cache group is the game lane.
    VCache,
    /// Performance + efficiency cores: performance cores are the game lane.
    Hybrid,
}

impl TopoKind {
    pub fn label(self) -> &'static str {
        match self {
            TopoKind::SingleCcd => "Single-CCD",
            TopoKind::MultiCcd => "Dual-CCD",
            TopoKind::VCache => "3D V-Cache",
            TopoKind::Hybrid => "Hybrid P+E",
        }
    }
}

/// One group of CPUs sharing an L3 cache (or one hybrid core class).
#[derive(Debug, Clone, Serialize)]
pub struct CoreGroup {
    pub id: usize,
    pub cpus: CpuSet,
    pub l3_kb: u64,
    pub capacity: Option<u32>,
    pub max_khz: Option<u64>,
}

/// `sched_ext` (extensible scheduler class) state.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SchedExt {
    pub available: bool,
    pub state: String,
    pub ops: Option<String>,
}

impl SchedExt {
    pub fn label(&self) -> String {
        if !self.available {
            return "unavailable".into();
        }
        match (self.state.as_str(), &self.ops) {
            ("enabled", Some(ops)) => format!("active ({ops})"),
            ("enabled", None) => "active".into(),
            ("disabled", _) => "ready".into(),
            (other, _) => other.to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Topology {
    pub cpu_model: String,
    pub vendor: String,
    pub online: CpuSet,
    pub groups: Vec<CoreGroup>,
    pub kind: TopoKind,
    pub game_cpus: CpuSet,
    pub bg_cpus: CpuSet,
    pub all_cpus: CpuSet,
    pub game_label: String,
    pub bg_label: String,
    pub sched_ext: SchedExt,
}

impl Topology {
    /// True when the background lane exists and does not overlap the game lane.
    pub fn has_split(&self) -> bool {
        !self.bg_cpus.is_empty() && self.game_cpus.intersect(&self.bg_cpus).is_empty()
    }

    /// Short badge, e.g. `Dual-CCD 8+8 · 32MB+32MB L3`.
    pub fn badge(&self) -> String {
        let counts: Vec<String> = self.groups.iter().map(|g| g.cpus.len().to_string()).collect();
        let l3: Vec<String> = self.groups.iter().map(|g| fmt_kb(g.l3_kb)).collect();
        match self.kind {
            TopoKind::Hybrid => format!(
                "Hybrid P+E {}P+{}E",
                self.game_cpus.len(),
                self.bg_cpus.len()
            ),
            TopoKind::SingleCcd => format!(
                "Single-CCD {} cores · {} L3",
                self.online.len(),
                l3.first().cloned().unwrap_or_else(|| "?".into())
            ),
            k => format!("{} {} · {} L3", k.label(), counts.join("+"), l3.join("+")),
        }
    }
}

pub fn fmt_kb(kb: u64) -> String {
    if kb == 0 {
        "?".into()
    } else if kb.is_multiple_of(1024) {
        format!("{}MB", kb / 1024)
    } else {
        format!("{kb}KB")
    }
}

fn read_trim(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

/// Parse a cache `size` value (`32768K`, `96M`, `1024`).
pub fn parse_size_kb(text: &str) -> u64 {
    let t = text.trim();
    let (num, mult) = match t.chars().last() {
        Some('K') | Some('k') => (&t[..t.len() - 1], 1),
        Some('M') | Some('m') => (&t[..t.len() - 1], 1024),
        Some('G') | Some('g') => (&t[..t.len() - 1], 1024 * 1024),
        _ => (t, 1),
    };
    num.trim().parse::<u64>().map(|n| n * mult).unwrap_or(0)
}

fn read_cpu_model(roots: &SysRoots) -> (String, String) {
    let text = fs::read_to_string(roots.proc_.join("cpuinfo")).unwrap_or_default();
    let mut model = String::new();
    let mut vendor = String::new();
    for line in text.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim();
            if model.is_empty() && (k == "model name" || k == "Model" || k == "Processor") {
                model = v.trim().to_string();
            } else if vendor.is_empty() && k == "vendor_id" {
                vendor = v.trim().to_string();
            }
        }
        if !model.is_empty() && !vendor.is_empty() {
            break;
        }
    }
    if model.is_empty() {
        model = "Unknown CPU".into();
    }
    (model, vendor)
}

fn read_sched_ext(roots: &SysRoots) -> SchedExt {
    let base = roots.sys.join("kernel/sched_ext");
    if !base.is_dir() {
        return SchedExt { available: false, state: "unavailable".into(), ops: None };
    }
    let state = read_trim(&base.join("state")).unwrap_or_else(|| "unknown".into());
    let ops = read_trim(&base.join("ops"))
        .or_else(|| read_trim(&base.join("root/ops")))
        .filter(|s| !s.is_empty());
    SchedExt { available: true, state, ops }
}

/// Hybrid split from `/sys/devices/cpu_core/cpus` + `/sys/devices/cpu_atom/cpus`.
fn hybrid_from_pmu(roots: &SysRoots, online: &CpuSet) -> Option<(CpuSet, CpuSet)> {
    let p = read_trim(&roots.sys.join("devices/cpu_core/cpus"))?;
    let e = read_trim(&roots.sys.join("devices/cpu_atom/cpus"))?;
    let p = CpuSet::parse_list(&p).intersect(online);
    let e = CpuSet::parse_list(&e).intersect(online);
    if p.is_empty() || e.is_empty() {
        return None;
    }
    Some((p, e))
}

/// Split CPUs by a per-CPU metric when the lowest is clearly below the highest
/// (`min * ratio <= max`). Returns (high, low).
fn split_by_metric(values: &BTreeMap<usize, u64>, ratio: f64) -> Option<(CpuSet, CpuSet)> {
    let max = *values.values().max()?;
    let min = *values.values().min()?;
    if max == 0 || (min as f64) * ratio > max as f64 {
        return None;
    }
    let cut = (max + min) / 2;
    let hi: CpuSet = values.iter().filter(|(_, v)| **v > cut).map(|(c, _)| *c).collect();
    let lo: CpuSet = values.iter().filter(|(_, v)| **v <= cut).map(|(c, _)| *c).collect();
    if hi.is_empty() || lo.is_empty() {
        None
    } else {
        Some((hi, lo))
    }
}

/// Discover the topology. `single_reserve` = cores kept for background work on
/// single-group CPUs (0 = priority-only dispatch).
pub fn discover(roots: &SysRoots, single_reserve: usize) -> Topology {
    let cpu_dir = roots.cpu_dir();
    let (cpu_model, vendor) = read_cpu_model(roots);
    let mut online = read_trim(&cpu_dir.join("online"))
        .map(|s| CpuSet::parse_list(&s))
        .unwrap_or_default();
    if online.is_empty() {
        let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
        online = (0..n).collect();
    }

    // L3 groups.
    let mut l3: BTreeMap<Vec<usize>, u64> = BTreeMap::new();
    let mut capacity: BTreeMap<usize, u64> = BTreeMap::new();
    let mut max_freq: BTreeMap<usize, u64> = BTreeMap::new();
    for cpu in online.iter() {
        let base = cpu_dir.join(format!("cpu{cpu}"));
        let idx3 = base.join("cache/index3");
        let shared = read_trim(&idx3.join("shared_cpu_list"))
            .map(|s| CpuSet::parse_list(&s).intersect(&online))
            .filter(|s| !s.is_empty());
        let size = read_trim(&idx3.join("size")).map(|s| parse_size_kb(&s)).unwrap_or(0);
        let key = shared.unwrap_or_else(|| online.clone());
        l3.entry(key.to_vec()).or_insert(size);
        if let Some(c) = read_trim(&base.join("cpu_capacity")).and_then(|s| s.parse().ok()) {
            capacity.insert(cpu, c);
        }
        if let Some(f) = read_trim(&base.join("cpufreq/cpuinfo_max_freq")).and_then(|s| s.parse().ok()) {
            max_freq.insert(cpu, f);
        }
    }
    let mut groups: Vec<CoreGroup> = l3
        .into_iter()
        .map(|(cpus, kb)| {
            let set: CpuSet = cpus.iter().copied().collect();
            let cap = set.iter().filter_map(|c| capacity.get(&c)).max().map(|v| *v as u32);
            let freq = set.iter().filter_map(|c| max_freq.get(&c)).max().copied();
            CoreGroup { id: 0, cpus: set, l3_kb: kb, capacity: cap, max_khz: freq }
        })
        .collect();
    groups.sort_by_key(|g| g.cpus.first().unwrap_or(usize::MAX));
    for (i, g) in groups.iter_mut().enumerate() {
        g.id = i;
    }

    // Hybrid detection: PMU device lists, then capacity, then (Intel only) max frequency.
    let is_intel = vendor.contains("Intel");
    let mut hybrid = hybrid_from_pmu(roots, &online);
    if hybrid.is_none() && capacity.len() == online.len() {
        hybrid = split_by_metric(&capacity, 1.2);
    }
    if hybrid.is_none() && is_intel && max_freq.len() == online.len() {
        hybrid = split_by_metric(&max_freq, 1.2);
    }

    let sched_ext = read_sched_ext(roots);
    let all_cpus = online.clone();

    if let Some((p, e)) = hybrid {
        if groups.len() <= 1 {
            let kb = groups.first().map(|g| g.l3_kb).unwrap_or(0);
            groups = vec![
                CoreGroup { id: 0, cpus: p.clone(), l3_kb: kb, capacity: None, max_khz: None },
                CoreGroup { id: 1, cpus: e.clone(), l3_kb: kb, capacity: None, max_khz: None },
            ];
            for g in groups.iter_mut() {
                g.capacity = g.cpus.iter().filter_map(|c| capacity.get(&c)).max().map(|v| *v as u32);
                g.max_khz = g.cpus.iter().filter_map(|c| max_freq.get(&c)).max().copied();
            }
        }
        return Topology {
            cpu_model,
            vendor,
            online,
            groups,
            kind: TopoKind::Hybrid,
            game_cpus: p,
            bg_cpus: e,
            all_cpus,
            game_label: "P-cores".into(),
            bg_label: "E-cores".into(),
            sched_ext,
        };
    }

    if groups.len() >= 2 {
        let max_kb = groups.iter().map(|g| g.l3_kb).max().unwrap_or(0);
        let min_kb = groups.iter().map(|g| g.l3_kb).min().unwrap_or(0);
        let asym = min_kb > 0 && (min_kb as f64) * 1.25 < max_kb as f64;
        let game_idx = if asym {
            groups.iter().position(|g| g.l3_kb == max_kb).unwrap_or(0)
        } else {
            0
        };
        let game_cpus = groups[game_idx].cpus.clone();
        let bg_cpus = all_cpus.difference(&game_cpus);
        let (kind, gl, bl) = if asym {
            (TopoKind::VCache, format!("CCD{game_idx} V-Cache"), "Frequency CCD".to_string())
        } else {
            (TopoKind::MultiCcd, format!("CCD{game_idx}"), if groups.len() == 2 {
                format!("CCD{}", 1 - game_idx.min(1))
            } else {
                "Other CCDs".into()
            })
        };
        return Topology {
            cpu_model,
            vendor,
            online,
            groups,
            kind,
            game_cpus,
            bg_cpus,
            all_cpus,
            game_label: gl,
            bg_label: bl,
            sched_ext,
        };
    }

    // Single group: optionally reserve the last N physical cores for background work.
    let (game_cpus, bg_cpus) = reserve_cores(roots, &online, single_reserve);
    Topology {
        cpu_model,
        vendor,
        online,
        groups,
        kind: TopoKind::SingleCcd,
        game_cpus,
        bg_label: if bg_cpus.is_empty() { "priority only".into() } else { "Reserved cores".into() },
        bg_cpus,
        all_cpus,
        game_label: "All cores".into(),
        sched_ext,
    }
}

/// Reserve the last `n` physical cores (with SMT siblings) when at least 6 cores exist.
fn reserve_cores(roots: &SysRoots, online: &CpuSet, n: usize) -> (CpuSet, CpuSet) {
    if n == 0 {
        return (online.clone(), CpuSet::new());
    }
    let n = n.min(2);
    let mut cores: Vec<CpuSet> = Vec::new();
    for cpu in online.iter() {
        if cores.iter().any(|c| c.contains(cpu)) {
            continue;
        }
        let sib = read_trim(&roots.cpu_dir().join(format!("cpu{cpu}/topology/thread_siblings_list")))
            .map(|s| CpuSet::parse_list(&s).intersect(online))
            .filter(|s| s.contains(cpu))
            .unwrap_or_else(|| [cpu].into_iter().collect());
        cores.push(sib);
    }
    if cores.len() < 6 {
        return (online.clone(), CpuSet::new());
    }
    let mut bg = CpuSet::new();
    for c in cores.iter().rev().take(n) {
        bg = bg.union(c);
    }
    (online.difference(&bg), bg)
}

#[cfg(test)]
pub mod testfs {
    //! Synthetic sysfs / procfs builders shared by the unit tests.
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    pub struct TempTree {
        pub root: PathBuf,
    }

    impl TempTree {
        pub fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "nfua-dispatcher-test-{}-{}-{}",
                std::process::id(),
                tag,
                SEQ.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            TempTree { root }
        }
        pub fn write(&self, rel: &str, text: &str) {
            let p = self.root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        }
        pub fn roots(&self) -> SysRoots {
            SysRoots::new(self.root.join("sys"), self.root.join("proc"))
        }
    }

    impl Drop for TempTree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    /// Build a CPU tree: `l3` = list of (cpu list, size) per L3 group.
    pub fn cpu_tree(tag: &str, model: &str, vendor: &str, ncpu: usize, l3: &[(&str, &str)]) -> TempTree {
        let t = TempTree::new(tag);
        t.write("sys/devices/system/cpu/online", &format!("0-{}\n", ncpu - 1));
        t.write(
            "proc/cpuinfo",
            &format!("processor\t: 0\nvendor_id\t: {vendor}\nmodel name\t: {model}\n"),
        );
        for (list, size) in l3 {
            for cpu in CpuSet::parse_list(list).iter() {
                t.write(&format!("sys/devices/system/cpu/cpu{cpu}/cache/index3/shared_cpu_list"), list);
                t.write(&format!("sys/devices/system/cpu/cpu{cpu}/cache/index3/size"), size);
            }
        }
        t
    }
}

#[cfg(test)]
mod tests {
    use super::testfs::*;
    use super::*;

    #[test]
    fn size_parsing() {
        assert_eq!(parse_size_kb("32768K"), 32768);
        assert_eq!(parse_size_kb("96M"), 98304);
        assert_eq!(parse_size_kb("512"), 512);
        assert_eq!(fmt_kb(32768), "32MB");
    }

    #[test]
    fn dual_ccd_symmetric() {
        let t = cpu_tree("dual", "Test 16-Core Processor", "AuthenticAMD", 16, &[("0-7", "32768K"), ("8-15", "32768K")]);
        t.write("sys/kernel/sched_ext/state", "disabled\n");
        let topo = discover(&t.roots(), 0);
        assert_eq!(topo.kind, TopoKind::MultiCcd);
        assert_eq!(topo.groups.len(), 2);
        assert_eq!(topo.game_cpus.to_list(), "0-7");
        assert_eq!(topo.bg_cpus.to_list(), "8-15");
        assert!(topo.has_split());
        assert_eq!(topo.badge(), "Dual-CCD 8+8 · 32MB+32MB L3");
        assert_eq!(topo.sched_ext.label(), "ready");
        assert_eq!(topo.cpu_model, "Test 16-Core Processor");
    }

    #[test]
    fn vcache_asymmetric_picks_large_l3() {
        // Large cache on the second CCD, SMT siblings interleaved.
        let t = cpu_tree(
            "x3d",
            "Test 16-Core X3D",
            "AuthenticAMD",
            32,
            &[("0-7,16-23", "32768K"), ("8-15,24-31", "98304K")],
        );
        t.write("sys/kernel/sched_ext/state", "enabled\n");
        t.write("sys/kernel/sched_ext/root/ops", "lavd\n");
        let topo = discover(&t.roots(), 0);
        assert_eq!(topo.kind, TopoKind::VCache);
        assert_eq!(topo.game_cpus.to_list(), "8-15,24-31");
        assert_eq!(topo.bg_cpus.to_list(), "0-7,16-23");
        assert!(topo.game_label.contains("V-Cache"));
        assert_eq!(topo.sched_ext.label(), "active (lavd)");
    }

    #[test]
    fn hybrid_by_capacity() {
        let t = cpu_tree("hyb", "Test Hybrid", "GenuineIntel", 12, &[("0-11", "30720K")]);
        for c in 0..12 {
            let cap = if c < 4 { "1024" } else { "512" };
            t.write(&format!("sys/devices/system/cpu/cpu{c}/cpu_capacity"), cap);
        }
        let topo = discover(&t.roots(), 0);
        assert_eq!(topo.kind, TopoKind::Hybrid);
        assert_eq!(topo.game_cpus.to_list(), "0-3");
        assert_eq!(topo.bg_cpus.to_list(), "4-11");
        assert!(topo.has_split());
        assert_eq!(topo.sched_ext.label(), "unavailable");
    }

    #[test]
    fn hybrid_by_pmu_lists() {
        let t = cpu_tree("pmu", "Test Hybrid", "GenuineIntel", 8, &[("0-7", "12M")]);
        t.write("sys/devices/cpu_core/cpus", "0-3\n");
        t.write("sys/devices/cpu_atom/cpus", "4-7\n");
        let topo = discover(&t.roots(), 0);
        assert_eq!(topo.kind, TopoKind::Hybrid);
        assert_eq!(topo.game_cpus.to_list(), "0-3");
    }

    #[test]
    fn amd_frequency_spread_is_not_hybrid() {
        let t = cpu_tree("freq", "Test 8-Core", "AuthenticAMD", 8, &[("0-7", "96M")]);
        for c in 0..8 {
            let f = if c < 2 { "5500000" } else { "4000000" };
            t.write(&format!("sys/devices/system/cpu/cpu{c}/cpufreq/cpuinfo_max_freq"), f);
        }
        let topo = discover(&t.roots(), 0);
        assert_eq!(topo.kind, TopoKind::SingleCcd);
    }

    #[test]
    fn single_ccd_fallback() {
        let t = cpu_tree("single", "Test 8-Core X3D", "AuthenticAMD", 8, &[("0-7", "98304K")]);
        let topo = discover(&t.roots(), 0);
        assert_eq!(topo.kind, TopoKind::SingleCcd);
        assert_eq!(topo.game_cpus.to_list(), "0-7");
        assert!(topo.bg_cpus.is_empty());
        assert!(!topo.has_split());
        // Reserve two cores for background work.
        let topo = discover(&t.roots(), 2);
        assert_eq!(topo.game_cpus.to_list(), "0-5");
        assert_eq!(topo.bg_cpus.to_list(), "6-7");
        // Too few cores: no reservation.
        let small = cpu_tree("small", "Test 4-Core", "AuthenticAMD", 4, &[("0-3", "8M")]);
        assert!(discover(&small.roots(), 2).bg_cpus.is_empty());
    }

    #[test]
    fn missing_cache_info_is_single() {
        let t = TempTree::new("bare");
        t.write("sys/devices/system/cpu/online", "0-5");
        let topo = discover(&t.roots(), 0);
        assert_eq!(topo.kind, TopoKind::SingleCcd);
        assert_eq!(topo.online.len(), 6);
        assert_eq!(topo.cpu_model, "Unknown CPU");
    }
}
