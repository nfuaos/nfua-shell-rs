//! The Rust side of `bpf/nfua_fw_abi.h`. Constants are generated from the header by build.rs;
//! the structs are mirrored by hand and pinned by size and offset checks at compile time on both
//! sides (`_Static_assert` in the header, `const` asserts here, against the same `FW_SIZEOF_*`).

#![allow(dead_code)]

use serde::{Deserialize, Serialize};
use std::mem::{offset_of, size_of};

include!(concat!(env!("OUT_DIR"), "/abi_consts.rs"));

/// The compiled App Guard object, CO-RE relocated when loaded.
pub static OBJECT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/nfua_fw.bpf.o"));

/// Executable identity: superblock device (kernel encoding), inode, inode generation.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FwIdent {
    pub dev: u64,
    pub ino: u64,
    pub gen: u32,
    #[serde(skip)]
    pub _pad: u32,
}

impl FwIdent {
    pub fn new(dev: u64, ino: u64, gen: u32) -> Self {
        Self { dev, ino, gen, _pad: 0 }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FwApp {
    pub app_id: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FwRule {
    pub family: u8,
    pub proto: u8,
    pub action: u8,
    pub prefix: u8,
    pub port_lo: u16,
    pub port_hi: u16,
    pub addr: [u8; 16],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FwRules {
    pub n: u32,
    pub _pad: u32,
    pub r: [FwRule; FW_MAX_RULES],
}

impl FwRules {
    pub fn from_slice(rules: &[FwRule]) -> Option<Self> {
        if rules.len() > FW_MAX_RULES {
            return None;
        }
        let mut out = FwRules { n: rules.len() as u32, _pad: 0, r: [FwRule::default(); FW_MAX_RULES] };
        out.r[..rules.len()].copy_from_slice(rules);
        Some(out)
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FwCfg {
    pub mode: u32,
    pub flags: u32,
    pub generation: u64,
}

/// The published `fw_live` word: `generation << 1 | half` (0 = nothing published).
pub fn live_word(generation: u64, half: u32) -> u64 {
    (generation << 1) | u64::from(half & FW_LIVE_HALF)
}

/// `(generation, half)` of a published word.
pub fn split_word(word: u64) -> (u64, u32) {
    (word >> 1, (word & u64::from(FW_LIVE_HALF)) as u32)
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FwSk {
    pub tgid: u32,
    pub uid: u32,
    pub app_id: u32,
    pub verdict: u8,
    pub aflags: u8,
    pub iflags: u8,
    pub xflags: u8,
    pub dev: u64,
    pub ino: u64,
    pub start_ns: u64,
    pub igen: u32,
    pub iapp: u32,
    pub word: u64,
    pub xapp: u32,
    pub exec_id: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FwStamp {
    pub dev: u64,
    pub ino: u64,
    pub gen: u32,
    pub inh_gen: u32,
    pub inh_dev: u64,
    pub inh_ino: u64,
    pub exec_id: u64,
    pub pend_dev: u64,
    pub pend_ino: u64,
    pub pend_gen: u32,
    pub pinh_gen: u32,
    pub pinh_dev: u64,
    pub pinh_ino: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FwEvent {
    pub ts: u64,
    pub tgid: u32,
    pub uid: u32,
    pub app_id: u32,
    pub family: u8,
    pub proto: u8,
    pub hook: u8,
    pub reason: u8,
    pub dport: u16,
    pub _pad: u16,
    pub daddr: [u8; 16],
    pub _pad2: u32,
    pub dev: u64,
    pub ino: u64,
    pub comm: [u8; 16],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FwHit {
    pub count: u64,
    pub last_ns: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FwIterRec {
    pub fd: u32,
    pub gen: u32,
    pub dev: u64,
    pub ino: u64,
    pub magic: u64,
}

const _: () = {
    assert!(size_of::<FwIdent>() == FW_SIZEOF_IDENT);
    assert!(size_of::<FwApp>() == FW_SIZEOF_APP);
    assert!(size_of::<FwRule>() == FW_SIZEOF_RULE);
    assert!(size_of::<FwRules>() == FW_SIZEOF_RULES);
    assert!(size_of::<FwCfg>() == FW_SIZEOF_CFG);
    assert!(size_of::<FwSk>() == FW_SIZEOF_SK);
    assert!(size_of::<FwStamp>() == FW_SIZEOF_STAMP);
    assert!(size_of::<FwEvent>() == FW_SIZEOF_EVENT);
    assert!(size_of::<FwHit>() == FW_SIZEOF_HIT);
    assert!(size_of::<FwIterRec>() == FW_SIZEOF_ITER_REC);
    assert!(offset_of!(FwEvent, dev) == 48);
    assert!(offset_of!(FwSk, dev) == 16);
    assert!(offset_of!(FwSk, word) == 48);
    assert!(offset_of!(FwRule, addr) == 8);
};

/// Plain-data marker: `#[repr(C)]`, every bit pattern valid, padding spelled out.
///
/// # Safety
/// Implement only for the ABI structs above.
pub unsafe trait Pod: Copy + 'static {}
unsafe impl Pod for FwIdent {}
unsafe impl Pod for FwApp {}
unsafe impl Pod for FwRule {}
unsafe impl Pod for FwRules {}
unsafe impl Pod for FwCfg {}
unsafe impl Pod for FwSk {}
unsafe impl Pod for FwStamp {}
unsafe impl Pod for FwEvent {}
unsafe impl Pod for FwHit {}
unsafe impl Pod for FwIterRec {}
unsafe impl Pod for u32 {}
unsafe impl Pod for u64 {}

pub fn bytes<T: Pod>(v: &T) -> &[u8] {
    // SAFETY: `T: Pod` has no uninitialised padding and any byte view of it is valid.
    unsafe { std::slice::from_raw_parts(v as *const T as *const u8, size_of::<T>()) }
}

/// Read a `T` from the start of `b` (unaligned); `None` when `b` is too short.
pub fn read<T: Pod>(b: &[u8]) -> Option<T> {
    if b.len() < size_of::<T>() {
        return None;
    }
    // SAFETY: length checked; `T: Pod` accepts every bit pattern.
    Some(unsafe { std::ptr::read_unaligned(b.as_ptr() as *const T) })
}

/// Kernel `dev_t` (`MAJOR << 20 | MINOR`) from a userspace `st_dev`.
pub fn kdev(major: u32, minor: u32) -> u64 {
    (u64::from(major) << 20) | u64::from(minor & 0xfffff)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_come_from_the_header() {
        assert_eq!(FWA_BLOCK_ALL, 0x01);
        assert_eq!(FWA_INHERIT, 0x40);
        assert_eq!(FW_MAX_RULES, 64);
        assert_eq!(FW_ITER_MAGIC, 0x4e46_5541_4944_4e54);
        assert_eq!(FWH_SENDMSG, 3);
        assert_eq!(FWM_DENY, 1);
    }

    #[test]
    fn object_is_a_bpf_elf() {
        assert_eq!(&OBJECT[..4], b"\x7fELF");
        // EM_BPF = 247
        assert_eq!(u16::from_le_bytes([OBJECT[18], OBJECT[19]]), 247);
        for sec in [
            "cgroup/sock_create", "cgroup/connect4", "cgroup/connect6", "cgroup/sendmsg4", "cgroup/sendmsg6",
            "lsm/bprm_check_security", "lsm/bprm_committed_creds", "tp_btf/sched_process_fork", "iter/task_file",
        ] {
            assert!(OBJECT.windows(sec.len()).any(|w| w == sec.as_bytes()), "missing section {sec}");
        }
        for map in [
            "fw_live", "fw_cfg", "fw_sync", "fw_sync_inner", "fw_apps_a", "fw_apps_b", "fw_rules_a", "fw_rules_b", "fw_sk",
            "fw_stamp", "fw_events",
        ] {
            assert!(OBJECT.windows(map.len()).any(|w| w == map.as_bytes()), "missing map {map}");
        }
    }

    #[test]
    fn round_trip_bytes() {
        let e = FwEvent { ts: 9, tgid: 4, dport: 443, comm: *b"firefox\0\0\0\0\0\0\0\0\0", ..Default::default() };
        let b = bytes(&e).to_vec();
        assert_eq!(b.len(), FW_SIZEOF_EVENT);
        assert_eq!(read::<FwEvent>(&b), Some(e));
        assert_eq!(read::<FwEvent>(&b[..10]), None);
        let rs = FwRules::from_slice(&[FwRule { action: 2, ..Default::default() }]).unwrap();
        assert_eq!(rs.n, 1);
        assert!(FwRules::from_slice(&vec![FwRule::default(); 65]).is_none());
    }

    #[test]
    fn live_word_round_trip() {
        assert_eq!(live_word(0, 0), 0);
        assert_eq!(live_word(7, 1), 15);
        assert_eq!(split_word(live_word(7, 1)), (7, 1));
        assert_eq!(split_word(live_word(1 << 62, 0)), (1 << 62, 0));
        // Every generation is told apart in full: no wrap at 16 bits.
        assert_ne!(live_word(1, 0), live_word(1 + 65_536, 0));
    }

    #[test]
    fn kernel_dev_encoding() {
        assert_eq!(kdev(259, 2), (259 << 20) | 2);
        assert_eq!(kdev(0, 42), 42);
    }
}
