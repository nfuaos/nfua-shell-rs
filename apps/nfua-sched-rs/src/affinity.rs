//! CPU affinity primitives shared by the daemon self-placement and the esports CCD fence.
//!
//! All decisions work on plain `BTreeSet<u32>` CPU sets so they can be unit-tested; the only
//! code that touches the kernel is [`SyscallAffinity`], which tests replace with a mock.

use std::collections::BTreeSet;
use std::io;
use std::os::raw::{c_int, c_ulong};

use crate::topo;

/// Number of CPUs a `cpu_set_t`-compatible buffer covers (glibc `CPU_SETSIZE`).
pub const CPU_SET_BITS: usize = 1024;
const CPU_SET_WORDS: usize = CPU_SET_BITS / 64;

extern "C" {
    fn sched_setaffinity(pid: c_int, cpusetsize: usize, mask: *const c_ulong) -> c_int;
}

/// Format a CPU set as a kernel cpulist (`0-3,8,10-15`).
pub fn format_cpulist(cpus: &BTreeSet<u32>) -> String {
    let mut out = String::new();
    let mut iter = cpus.iter().copied().peekable();
    while let Some(start) = iter.next() {
        let mut end = start;
        while iter.peek() == Some(&(end + 1)) {
            end += 1;
            iter.next();
        }
        if !out.is_empty() {
            out.push(',');
        }
        if end == start {
            out.push_str(&start.to_string());
        } else {
            out.push_str(&format!("{start}-{end}"));
        }
    }
    out
}

/// Parse a cpulist, ignoring anything at or beyond [`CPU_SET_BITS`] (bounded work on hostile
/// or corrupted input such as `0-4294967295`).
pub fn parse_cpus_bounded(text: &str) -> BTreeSet<u32> {
    let mut out = BTreeSet::new();
    for part in text.trim().split(',') {
        let p = part.trim();
        let (lo, hi) = match p.split_once('-') {
            Some((a, b)) => (a.trim().parse::<u32>(), b.trim().parse::<u32>()),
            None => (p.parse::<u32>(), p.parse::<u32>()),
        };
        let (Ok(lo), Ok(hi)) = (lo, hi) else {
            continue;
        };
        let hi = hi.min(CPU_SET_BITS as u32 - 1);
        if lo <= hi {
            out.extend(lo..=hi);
        }
    }
    out
}

/// Split the online CPUs into `(game_ccd, other_ccds)` from the detected LLC topology.
/// The game CCD is LLC 0 (the V-Cache die on asymmetric X3D parts, CCD0 otherwise).
/// Returns `None` on single-LLC machines, where a CCD fence would be meaningless.
pub fn ccd_split(topo: &topo::SystemTopo) -> Option<(BTreeSet<u32>, BTreeSet<u32>)> {
    if topo.llc_count < 2 {
        return None;
    }
    let mut game = BTreeSet::new();
    let mut other = BTreeSet::new();
    for c in &topo.cpus {
        if (c.cpu as usize) >= CPU_SET_BITS {
            continue;
        }
        if c.llc_id == 0 {
            game.insert(c.cpu);
        } else {
            other.insert(c.cpu);
        }
    }
    if game.is_empty() || other.is_empty() {
        None
    } else {
        Some((game, other))
    }
}

/// Kernel affinity setter. Production uses [`SyscallAffinity`]; tests use a recording mock so
/// no real foreign task is ever touched.
pub trait AffinitySetter {
    /// Set the allowed CPUs of one thread (`tid`, `0` = calling thread).
    fn set_affinity(&mut self, tid: u32, cpus: &BTreeSet<u32>) -> io::Result<()>;
}

/// Real `sched_setaffinity(2)` backend.
pub struct SyscallAffinity;

impl AffinitySetter for SyscallAffinity {
    fn set_affinity(&mut self, tid: u32, cpus: &BTreeSet<u32>) -> io::Result<()> {
        let mut words = [0 as c_ulong; CPU_SET_WORDS];
        let mut any = false;
        for &cpu in cpus {
            let idx = cpu as usize;
            if idx < CPU_SET_BITS {
                words[idx / 64] |= 1 << (idx % 64);
                any = true;
            }
        }
        if !any {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        let pid = c_int::try_from(tid).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: `words` is a valid, fully initialised cpu_set_t-sized buffer for the call.
        let rc = unsafe { sched_setaffinity(pid, std::mem::size_of_val(&words), words.as_ptr()) };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(test)]
pub mod mock {
    use super::*;
    use std::collections::{BTreeMap, HashSet};

    /// Records every call; TIDs in `fail` fail with ESRCH, TIDs in `fail_with` with that errno.
    #[derive(Default)]
    pub struct MockAffinity {
        pub calls: Vec<(u32, BTreeSet<u32>)>,
        pub current: BTreeMap<u32, BTreeSet<u32>>,
        pub fail: HashSet<u32>,
        pub fail_with: BTreeMap<u32, i32>,
    }

    impl AffinitySetter for MockAffinity {
        fn set_affinity(&mut self, tid: u32, cpus: &BTreeSet<u32>) -> io::Result<()> {
            self.calls.push((tid, cpus.clone()));
            if self.fail.contains(&tid) {
                return Err(io::Error::from_raw_os_error(3)); // ESRCH
            }
            if let Some(&errno) = self.fail_with.get(&tid) {
                return Err(io::Error::from_raw_os_error(errno));
            }
            self.current.insert(tid, cpus.clone());
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(v: &[u32]) -> BTreeSet<u32> {
        v.iter().copied().collect()
    }

    #[test]
    fn cpulist_formatting_compacts_ranges() {
        assert_eq!(format_cpulist(&set(&[])), "");
        assert_eq!(format_cpulist(&set(&[3])), "3");
        assert_eq!(format_cpulist(&set(&[8, 9, 10, 11, 12, 13, 14, 15])), "8-15");
        assert_eq!(format_cpulist(&set(&[0, 1, 2, 4, 8, 9])), "0-2,4,8-9");
        let round = topo::parse_cpulist(&format_cpulist(&set(&[0, 2, 3, 4, 7, 9, 10])));
        assert_eq!(round, set(&[0, 2, 3, 4, 7, 9, 10]));
        assert_eq!(parse_cpus_bounded(" 8-15\n"), (8..16).collect());
        assert_eq!(parse_cpus_bounded("0-4294967295").len(), CPU_SET_BITS);
        assert_eq!(parse_cpus_bounded("5-2,x,3"), set(&[3]));
        assert!(parse_cpus_bounded("").is_empty());
    }

    #[test]
    fn ccd_split_follows_llc_topology_and_skips_single_llc() {
        let mut raw = topo::RawTopoInputs::default();
        for c in 0..16 {
            raw.online.insert(c);
            raw.freqs.insert(c, 4_000_000);
            raw.thread_siblings.insert(c, set(&[c]));
        }
        raw.llc_groups = vec![(0..8).collect(), (8..16).collect()];
        let t = topo::classify_topology(&raw, None);
        let (game, other) = ccd_split(&t).expect("dual CCD");
        assert_eq!(game, (0..8).collect());
        assert_eq!(other, (8..16).collect());

        let mut raw1 = topo::RawTopoInputs::default();
        for c in 0..8 {
            raw1.online.insert(c);
            raw1.freqs.insert(c, 4_000_000);
            raw1.thread_siblings.insert(c, set(&[c]));
        }
        raw1.llc_groups = vec![(0..8).collect()];
        let t1 = topo::classify_topology(&raw1, None);
        assert!(ccd_split(&t1).is_none());
    }
}
