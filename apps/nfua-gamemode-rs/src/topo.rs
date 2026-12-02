//! CPU topology detection and game/background core split (1:1 port of `topo.py`).
//!
//! Works strictly on physical cores (`topology/core_cpus_list` / `thread_siblings_list`):
//! both SMT threads of a physical core always land on the same side.
//! Honors `$NFUA_GAMEMODE_SYS` (fake `/sys` tree in tests) and `$NFUA_GAMEMODE_CPUINFO`.

use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use crate::sys;

pub const MODES: &[&str] = &["auto", "manual", "off"];

fn sys_root() -> PathBuf {
    env::var_os("NFUA_GAMEMODE_SYS")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/sys"))
}

fn read_trim(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

/// `"0-3,8,10-11"` -> `{0, 1, 2, 3, 8, 10, 11}`.
pub fn parse_list(text: &str) -> BTreeSet<usize> {
    let mut out = BTreeSet::new();
    for raw in text.replace('\n', ",").split(',') {
        let part = raw.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((a, b)) = part.split_once('-') {
            if let (Ok(lo), Ok(hi)) = (a.parse::<usize>(), b.parse::<usize>()) {
                if lo <= hi {
                    for c in lo..=hi {
                        out.insert(c);
                    }
                }
            }
        } else if let Ok(c) = part.parse::<usize>() {
            out.insert(c);
        }
    }
    out
}

/// `{0, 1, 2, 3, 8}` -> `"0–3, 8"` (en-dash; `"–"` when empty).
pub fn span(cpus: &BTreeSet<usize>) -> String {
    let s: Vec<usize> = cpus.iter().copied().collect();
    if s.is_empty() {
        return "–".to_string();
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i < s.len() {
        let mut j = i;
        while j + 1 < s.len() && s[j + 1] == s[j] + 1 {
            j += 1;
        }
        if i == j {
            out.push(s[i].to_string());
        } else {
            out.push(format!("{}–{}", s[i], s[j]));
        }
        i = j + 1;
    }
    out.join(", ")
}

fn size_kb(text: &str) -> u64 {
    let t = text.trim().to_ascii_uppercase();
    let (num, mult) = if let Some(s) = t.strip_suffix('K') {
        (s, 1u64)
    } else if let Some(s) = t.strip_suffix('M') {
        (s, 1024u64)
    } else {
        (t.as_str(), 1u64)
    };
    num.parse::<u64>().unwrap_or(0) * mult
}

fn cores_text(n: usize, word: &str) -> String {
    if n == 1 {
        format!("{n} {word}")
    } else {
        format!("{n} {word}s")
    }
}

#[derive(Debug, Clone)]
pub struct Layout {
    pub cpus: BTreeSet<usize>,
    pub cores: Vec<BTreeSet<usize>>,
    pub groups: Vec<(BTreeSet<usize>, u64)>,
    pub p: BTreeSet<usize>,
    pub e: BTreeSet<usize>,
    pub hybrid_how: String,
    pub x3d_mode: String,
    pub model: String,
}

impl Layout {
    pub fn read(ncpu: Option<usize>) -> Self {
        let root = sys_root();
        let base = root.join("devices").join("system").join("cpu");
        let parsed = read_trim(&base.join("online"))
            .map(|s| parse_list(&s))
            .unwrap_or_default();
        let cpus = if !parsed.is_empty() {
            parsed
        } else {
            let n = ncpu.unwrap_or_else(sys::num_cpus).max(1);
            (0..n).collect()
        };

        let mut cores = Vec::new();
        let mut seen = BTreeSet::new();
        for &c in &cpus {
            if seen.contains(&c) {
                continue;
            }
            let top = base.join(format!("cpu{c}")).join("topology");
            let mut sib = BTreeSet::new();
            for name in ["core_cpus_list", "thread_siblings_list"] {
                if let Some(t) = read_trim(&top.join(name)) {
                    let s: BTreeSet<usize> = parse_list(&t).intersection(&cpus).copied().collect();
                    if !s.is_empty() {
                        sib = s;
                        break;
                    }
                }
            }
            sib.insert(c);
            for &x in &sib {
                seen.insert(x);
            }
            cores.push(sib);
        }

        let mut lay = Self {
            cpus,
            cores,
            groups: Vec::new(),
            p: BTreeSet::new(),
            e: BTreeSet::new(),
            hybrid_how: String::new(),
            x3d_mode: String::new(),
            model: String::new(),
        };
        lay.groups = lay.read_cache_groups(&base);
        let (p, e, how) = lay.read_hybrid(&root, &base);
        lay.p = p;
        lay.e = e;
        lay.hybrid_how = how;
        lay.x3d_mode = read_x3d_mode(&root);
        lay.model = read_model();
        lay
    }

    pub fn core_of(&self, cpu: usize) -> BTreeSet<usize> {
        self.cores
            .iter()
            .find(|c| c.contains(&cpu))
            .cloned()
            .unwrap_or_else(|| {
                let mut s = BTreeSet::new();
                s.insert(cpu);
                s
            })
    }

    /// Widen `cpus` to whole physical cores (intersected with online CPUs).
    pub fn whole(&self, cpus: &BTreeSet<usize>) -> BTreeSet<usize> {
        let mut out = BTreeSet::new();
        for &c in cpus {
            for &x in &self.core_of(c) {
                if self.cpus.contains(&x) {
                    out.insert(x);
                }
            }
        }
        out
    }

    /// Physical cores wholly contained in `cpus`.
    pub fn phys_of(&self, cpus: &BTreeSet<usize>) -> Vec<BTreeSet<usize>> {
        self.cores
            .iter()
            .filter(|c| c.is_subset(cpus))
            .cloned()
            .collect()
    }

    fn read_cache_groups(&self, base: &Path) -> Vec<(BTreeSet<usize>, u64)> {
        let mut groups: Vec<(BTreeSet<usize>, u64)> = Vec::new();
        for &c in &self.cpus {
            let cdir = base.join(format!("cpu{c}")).join("cache");
            let mut idx: Vec<String> = fs::read_dir(&cdir)
                .ok()
                .map(|rd| {
                    rd.flatten()
                        .filter_map(|e| e.file_name().into_string().ok())
                        .filter(|n| n.starts_with("index"))
                        .collect()
                })
                .unwrap_or_default();
            idx.sort();
            for n in idx {
                let idir = cdir.join(&n);
                if read_trim(&idir.join("level")).as_deref() == Some("3") {
                    let shared = read_trim(&idir.join("shared_cpu_list")).unwrap_or_default();
                    let g: BTreeSet<usize> =
                        parse_list(&shared).intersection(&self.cpus).copied().collect();
                    if !g.is_empty() && !groups.iter().any(|(eg, _)| eg == &g) {
                        let sz = read_trim(&idir.join("size"))
                            .map(|s| size_kb(&s))
                            .unwrap_or(0);
                        groups.push((g, sz));
                    }
                    break;
                }
            }
        }
        let mut covered = BTreeSet::new();
        for (g, _) in &groups {
            covered.extend(g.iter().copied());
        }
        if covered == self.cpus {
            groups
        } else {
            Vec::new()
        }
    }

    fn read_hybrid(&self, root: &Path, base: &Path) -> (BTreeSet<usize>, BTreeSet<usize>, String) {
        let core_dir = root.join("devices").join("cpu_core");
        let atom_dir = root.join("devices").join("cpu_atom");
        let pc: BTreeSet<usize> = read_trim(&core_dir.join("cpus"))
            .map(|s| parse_list(&s).intersection(&self.cpus).copied().collect())
            .unwrap_or_default();
        let ec: BTreeSet<usize> = read_trim(&atom_dir.join("cpus"))
            .map(|s| parse_list(&s).intersection(&self.cpus).copied().collect())
            .unwrap_or_default();
        if !pc.is_empty() && !ec.is_empty() {
            let wp = self.whole(&pc);
            let rest: BTreeSet<usize> = self.cpus.difference(&wp).copied().collect();
            return (wp, rest, "core types".to_string());
        }
        let has_core_types = core_dir.is_dir() && atom_dir.is_dir();
        let mut checks: Vec<(&str, &str, f64)> = vec![("cpu_capacity", "core capacity", 1.2)];
        if has_core_types {
            checks.push(("cpufreq/cpuinfo_max_freq", "maximum frequency", 1.15));
        }
        for (rel, how, gap) in checks {
            let mut vals: BTreeMap<usize, u64> = BTreeMap::new();
            for &c in &self.cpus {
                if let Some(v) = read_trim(&base.join(format!("cpu{c}")).join(rel))
                    .and_then(|s| s.parse::<u64>().ok())
                {
                    vals.insert(c, v);
                }
            }
            if vals.len() != self.cpus.len() || vals.is_empty() {
                continue;
            }
            let hi = *vals.values().max().unwrap_or(&0);
            let lo = *vals.values().min().unwrap_or(&0);
            if lo == 0 || (hi as f64) < (lo as f64) * gap || hi == lo {
                continue;
            }
            let cut = (hi as f64 + lo as f64) / 2.0;
            let raw_p: BTreeSet<usize> = vals
                .iter()
                .filter(|(_, &v)| (v as f64) >= cut)
                .map(|(&c, _)| c)
                .collect();
            let p = self.whole(&raw_p);
            let e: BTreeSet<usize> = self.cpus.difference(&p).copied().collect();
            if !p.is_empty() && !e.is_empty() {
                return (p, e, how.to_string());
            }
        }
        (BTreeSet::new(), BTreeSet::new(), String::new())
    }

    pub fn machine_key(&self) -> String {
        let m = if self.model.is_empty() {
            "cpu"
        } else {
            self.model.as_str()
        };
        let sp = span(&self.cpus).replace('–', "-").replace(' ', "");
        format!("{m}|{sp}")
    }
}

fn read_x3d_mode(root: &Path) -> String {
    let dir = root
        .join("bus")
        .join("platform")
        .join("drivers")
        .join("amd_x3d_vcache");
    let Ok(entries) = fs::read_dir(&dir) else {
        return String::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path().join("amd_x3d_mode"))
        .collect();
    paths.sort();
    for p in paths {
        if let Some(v) = read_trim(&p) {
            if !v.is_empty() {
                return v;
            }
        }
    }
    String::new()
}

fn read_model() -> String {
    let path = env::var_os("NFUA_GAMEMODE_CPUINFO")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/proc/cpuinfo"));
    if let Ok(text) = fs::read_to_string(&path) {
        for line in text.lines() {
            if line.starts_with("model name") {
                if let Some((_, rhs)) = line.split_once(':') {
                    return rhs.trim().to_string();
                }
            }
        }
    }
    String::new()
}

#[derive(Debug, Clone)]
pub struct Topology {
    pub cpus: BTreeSet<usize>,
    pub game: BTreeSet<usize>,
    pub rest: BTreeSet<usize>,
    pub low: BTreeSet<usize>,
    pub split: bool,
    pub kind: String,
    pub reason: String,
    pub _layout: Layout,
}

impl Topology {
    pub fn as_json(&self) -> Value {
        json!({
            "cpus": self.cpus.iter().copied().collect::<Vec<_>>(),
            "game": self.game.iter().copied().collect::<Vec<_>>(),
            "rest": self.rest.iter().copied().collect::<Vec<_>>(),
            "low": self.low.iter().copied().collect::<Vec<_>>(),
            "split": self.split,
            "kind": self.kind,
            "reason": self.reason,
        })
    }
}

fn low_cpus(lay: &Layout, rest: &BTreeSet<usize>) -> BTreeSet<usize> {
    let cores: Vec<&BTreeSet<usize>> = lay.cores.iter().filter(|c| c.is_subset(rest)).collect();
    let pick = if cores.len() > 2 {
        &cores[cores.len() - 2..]
    } else {
        &cores[..]
    };
    let mut out = BTreeSet::new();
    for c in pick {
        out.extend(c.iter().copied());
    }
    if out.is_empty() {
        rest.clone()
    } else {
        out
    }
}

pub fn auto(lay: &Layout) -> Topology {
    let cpus = lay.cpus.clone();
    let ncores = lay.cores.len();
    let smt = lay.cores.iter().any(|c| c.len() > 1);

    if !lay.p.is_empty() && !lay.e.is_empty() {
        let p = lay.phys_of(&lay.p);
        let e = lay.phys_of(&lay.e);
        if p.len() >= 6 {
            return Topology {
                low: low_cpus(lay, &lay.e),
                cpus,
                game: lay.p.clone(),
                rest: lay.e.clone(),
                split: true,
                kind: "hybrid".into(),
                reason: format!(
                    "Hybrid CPU ({}): game on {}, background on {}",
                    lay.hybrid_how,
                    cores_text(p.len(), "P-core"),
                    cores_text(e.len(), "E-core"),
                ),
                _layout: lay.clone(),
            };
        }
        if ncores > 4 && e.len() >= 3 {
            let need_e = 6usize.saturating_sub(p.len()).max(1);
            let bg_count = (e.len() - 1).min(e.len().saturating_sub(need_e).min(4).max(2));
            let mut rest = BTreeSet::new();
            for c in &e[e.len() - bg_count..] {
                rest.extend(c.iter().copied());
            }
            let game: BTreeSet<usize> = cpus.difference(&rest).copied().collect();
            let game_e = e.len() - bg_count;
            return Topology {
                low: low_cpus(lay, &rest),
                cpus,
                game,
                rest,
                split: true,
                kind: "hybrid".into(),
                reason: format!(
                    "Hybrid CPU ({}): game on {} + {}, background on {}",
                    lay.hybrid_how,
                    cores_text(p.len(), "P-core"),
                    cores_text(game_e, "E-core"),
                    cores_text(bg_count, "E-core"),
                ),
                _layout: lay.clone(),
            };
        }
        if ncores > 4 && e.len() >= 2 {
            return Topology {
                low: low_cpus(lay, &lay.e),
                cpus,
                game: lay.p.clone(),
                rest: lay.e.clone(),
                split: true,
                kind: "hybrid".into(),
                reason: format!(
                    "Hybrid CPU ({}): game on {}, background on {}",
                    lay.hybrid_how,
                    cores_text(p.len(), "P-core"),
                    cores_text(e.len(), "E-core"),
                ),
                _layout: lay.clone(),
            };
        }
    }

    if lay.groups.len() >= 2 {
        let sizes: BTreeSet<u64> = lay.groups.iter().map(|(_, s)| *s).collect();
        if sizes.len() > 1 {
            // Largest L3, tie-break by lowest first CPU
            let best = lay
                .groups
                .iter()
                .max_by(|(g1, s1), (g2, s2)| {
                    s1.cmp(s2).then_with(|| {
                        let m1 = g1.iter().next().copied().unwrap_or(usize::MAX);
                        let m2 = g2.iter().next().copied().unwrap_or(usize::MAX);
                        m2.cmp(&m1)
                    })
                })
                .map(|(g, _)| g.clone())
                .unwrap_or_default();
            let game = lay.whole(&best);
            if lay.phys_of(&game).len() >= 6 {
                let rest: BTreeSet<usize> = cpus.difference(&game).copied().collect();
                let mode = if lay.x3d_mode.is_empty() {
                    String::new()
                } else {
                    format!(
                        "; the V-cache driver prefers {} (changing that needs root)",
                        lay.x3d_mode
                    )
                };
                let max_mb = *sizes.iter().next_back().unwrap_or(&0) / 1024;
                return Topology {
                    low: low_cpus(lay, &rest),
                    reason: format!(
                        "AMD X3D: game on the V-cache die ({}, {} MB L3), background on the other die{}",
                        cores_text(lay.phys_of(&game).len(), "core"),
                        max_mb,
                        mode,
                    ),
                    cpus,
                    game,
                    rest,
                    split: true,
                    kind: "x3d".into(),
                    _layout: lay.clone(),
                };
            }
        } else {
            let game = lay.whole(&lay.groups[0].0);
            if lay.phys_of(&game).len() >= 6 {
                let rest: BTreeSet<usize> = cpus.difference(&game).copied().collect();
                return Topology {
                    low: low_cpus(lay, &rest),
                    reason: format!(
                        "{} cache groups: game on the first ({}), background on the others ({})",
                        lay.groups.len(),
                        cores_text(lay.phys_of(&game).len(), "core"),
                        cores_text(lay.phys_of(&rest).len(), "core"),
                    ),
                    cpus,
                    game,
                    rest,
                    split: true,
                    kind: "ccds".into(),
                    _layout: lay.clone(),
                };
            }
        }
    }

    if ncores > 4 {
        let bg_count = 2.max((ncores + 3) / 4);
        let mut rest = BTreeSet::new();
        for c in &lay.cores[ncores - bg_count..] {
            rest.extend(c.iter().copied());
        }
        let game: BTreeSet<usize> = cpus.difference(&rest).copied().collect();
        let head = if lay.groups.len() <= 1 {
            "One cache group".to_string()
        } else {
            format!("{} small cache groups", lay.groups.len())
        };
        let smt_note = if smt { ", both threads each" } else { "" };
        return Topology {
            low: low_cpus(lay, &rest),
            reason: format!(
                "{head}: game on {}, background on the last {} ({}){}",
                cores_text(ncores - bg_count, "core"),
                cores_text(bg_count, "core"),
                span(&rest),
                smt_note,
            ),
            cpus,
            game,
            rest,
            split: true,
            kind: "single".into(),
            _layout: lay.clone(),
        };
    }

    Topology {
        low: low_cpus(lay, &cpus),
        cpus: cpus.clone(),
        game: cpus.clone(),
        rest: cpus,
        split: false,
        kind: "small".into(),
        reason: format!(
            "{}{}: too few to split (Manual can still do it)",
            cores_text(ncores, "core"),
            if smt { " with SMT" } else { "" },
        ),
        _layout: lay.clone(),
    }
}

pub fn manual_game(settings: &Value, lay: &Layout) -> BTreeSet<usize> {
    let key = lay.machine_key();
    let Some(arr) = settings
        .get("manual_game")
        .and_then(|v| v.get(&key))
        .and_then(Value::as_array)
    else {
        return BTreeSet::new();
    };
    let raw: BTreeSet<usize> = arr
        .iter()
        .filter_map(Value::as_u64)
        .map(|n| n as usize)
        .filter(|c| lay.cpus.contains(c))
        .collect();
    lay.whole(&raw)
}

pub fn choose(settings: &Value, ncpu: Option<usize>, layout: Option<Layout>) -> Topology {
    let lay = layout.unwrap_or_else(|| Layout::read(ncpu));
    let mode = settings
        .get("cpu_mode")
        .and_then(Value::as_str)
        .unwrap_or("auto");
    let a = auto(&lay);
    if mode == "off" {
        return Topology {
            cpus: lay.cpus.clone(),
            game: lay.cpus.clone(),
            rest: lay.cpus.clone(),
            low: a.low,
            split: false,
            kind: "off".into(),
            reason: "Off: the game shares all CPUs".into(),
            _layout: lay,
        };
    }
    if mode == "manual" {
        let game = manual_game(settings, &lay);
        let rest: BTreeSet<usize> = lay.cpus.difference(&game).copied().collect();
        if !game.is_empty() && !rest.is_empty() {
            let n_game_cores = lay.cores.iter().filter(|c| c.is_subset(&game)).count();
            return Topology {
                low: low_cpus(&lay, &rest),
                reason: format!(
                    "Manual: game on {} ({}), background on {}",
                    cores_text(n_game_cores, "core"),
                    span(&game),
                    span(&rest),
                ),
                cpus: lay.cpus.clone(),
                game,
                rest,
                split: true,
                kind: "manual".into(),
                _layout: lay,
            };
        }
        if !game.is_empty() {
            return Topology {
                cpus: lay.cpus.clone(),
                game: lay.cpus.clone(),
                rest: lay.cpus.clone(),
                low: a.low,
                split: false,
                kind: "manual".into(),
                reason: "Manual: every core is ticked, so nothing is left for the background and the game shares all CPUs (untick at least one core)".into(),
                _layout: lay,
            };
        }
        return Topology {
            cpus: lay.cpus.clone(),
            game: lay.cpus.clone(),
            rest: lay.cpus.clone(),
            low: a.low,
            split: false,
            kind: "manual".into(),
            reason: "Manual: no game cores chosen yet (tick them in the CPU map)".into(),
            _layout: lay,
        };
    }
    a
}
